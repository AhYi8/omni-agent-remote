//! Adaptive UDP pacing parameter calculation (Stage 1 + fix1).
//!
//! Pure, bounded, platform-independent calculation so unit tests run on Linux.
//! Prevents IDR bursts from overflowing NAT/Wi-Fi queues on weak links while
//! opening up burst allowance on low-RTT, high-BWE LAN connections.
//! Never paces slower than `target_bitrate_kbps * PACER_BWE_HEADROOM` so a
//! conservative/initial BWE estimate cannot starve the encoder.

/// Conservative floor rate (2 Mbps = 250 B/ms) to avoid starving stream/audio.
pub(crate) const MIN_RATE_BYTES_PER_MS: usize = 1_250; // 10 Mbps floor (hotfix: 2 Mbps starved IDR)
/// Ceiling rate (80 Mbps = 10_000 B/ms) for fast LAN IDR draining.
pub(crate) const MAX_RATE_BYTES_PER_MS: usize = 10_000;
/// Default rate (40 Mbps = 5_000 B/ms) when BWE is unavailable.
pub(crate) const DEFAULT_RATE_BYTES_PER_MS: usize = 5_000;

/// Tight burst floor (8 KB) for lossy/weak links.
pub(crate) const MIN_BURST_BYTES: usize = 8 * 1024;
/// Burst ceiling (48 KB) for clean low-RTT high-BWE LAN links.
pub(crate) const MAX_BURST_BYTES: usize = 48 * 1024;
/// Default burst (28 KB) preserving existing behavior when BWE is unavailable.
pub(crate) const DEFAULT_BURST_BYTES: usize = 28 * 1024;
/// Burst cap when RTT is elevated (> 120 ms).
pub(crate) const HIGH_RTT_BURST_CAP_BYTES: usize = 20 * 1024;

/// Drain headroom multiplier over BWE and target bitrate (1.25x keeps P-frames at ~0ms wait).
pub(crate) const PACER_BWE_HEADROOM: f64 = 1.25;

/// UDP packets at or below this size (STUN, RTCP, DTLS keepalive, DC input/control,
/// Opus audio frames) use the high-priority lane so IDR bursts cannot starve them.
pub(crate) const PRIORITY_PACKET_MAX_BYTES: usize = 300;

/// Maximum high-priority packets drained per tick so continuous small packets
/// cannot starve video indefinitely.
pub(crate) const MAX_PRIORITY_BURST_PER_DRAIN: usize = 8;

/// Returns true when a UDP datagram should take the priority lane in TxPacer.
///
/// Uses RFC 7983 / RFC 5761 protocol demux instead of length-only matching:
/// - STUN (`b0 <= 3`) -> priority (ICE keepalive/binding)
/// - Small DTLS/SCTP (`b0 in 20..=63 && len <= 300`) -> priority (input/audio/ping)
/// - RTCP (`b0 in 128..=191 && b1 in 192..=223`) -> priority (SR/RR/NACK/TWCC/PLI)
/// - RTP media (`b0 in 128..=191`, other `b1`) -> NEVER priority!
///
/// Length-only matching (`len <= 300`) previously promoted small H.264 RTP packets
/// (SPS/PPS STAP-A, trailing FU-A marker packets, and small static-desktop P-frames)
/// into the priority lane ahead of an in-flight IDR burst, causing massive RTP
/// sequence reordering, spurious NACKs, and dropped/stalled frames.
#[inline]
pub(crate) fn is_priority_packet(pkt: &[u8]) -> bool {
    let Some(&b0) = pkt.first() else {
        return false;
    };
    if b0 <= 3 {
        // STUN (RFC 7983): binding requests/responses are small (< 300B).
        return pkt.len() <= PRIORITY_PACKET_MAX_BYTES;
    }
    if (20..=63).contains(&b0) {
        // DTLS / SCTP DataChannel: prioritize small control/input/audio packets
        // while keeping large bulk file/image chunks in the normal queue.
        return pkt.len() <= PRIORITY_PACKET_MAX_BYTES;
    }
    if (128..=191).contains(&b0) {
        // RFC 5761 RTP/RTCP demux: RTCP packet types 192..=223 (SR=200..XR=207).
        // Never promote video RTP packets out of FIFO order regardless of size.
        return pkt.get(1).is_some_and(|&b1| (192..=223).contains(&b1));
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdaptivePacerParams {
    pub bytes_per_ms: usize,
    pub max_burst_bytes: usize,
}

impl Default for AdaptivePacerParams {
    fn default() -> Self {
        Self {
            bytes_per_ms: DEFAULT_RATE_BYTES_PER_MS,
            max_burst_bytes: DEFAULT_BURST_BYTES,
        }
    }
}

/// Compute WebRTC RTP `playout-delay` header extension bounds in 10ms units
/// (`(min_10ms, max_10ms)` -> e.g. `(0, 0)` = interactive zero-delay render,
/// `(0, 4)` = 0..40ms cap, `(0, 8)` = 0..80ms cap).
///
/// Chrome's `RTCRtpReceiver.jitterBufferTarget = 0` is only a minimum floor;
/// sparse desktop frames + periodic IDRs still cause `VCMJitterEstimator` to
/// inflate to 100-600ms unless `playout-delay` provides an explicit upper cap.
/// Still waits for NACK/RTX retransmission of missing packets before assembly.
#[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
pub(crate) fn compute_playout_delay_10ms(
    rtt_ms: Option<u32>,
    loss_pct: Option<f32>,
) -> (u64, u64) {
    let rtt = rtt_ms.unwrap_or(0);
    let loss = loss_pct
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    if rtt <= 80 && loss < 2.0 {
        (0, 0)
    } else if rtt <= 150 && loss < 5.0 {
        (0, 4) // 40 ms cap
    } else {
        (0, 8) // 80 ms cap
    }
}

impl AdaptivePacerParams {
    pub(crate) fn compute(
        bwe_bps: Option<u64>,
        target_bitrate_kbps: Option<u32>,
        rtt_ms: Option<u32>,
        loss_pct: Option<f32>,
    ) -> Self {
        let mut bytes_per_ms = match bwe_bps {
            Some(bps) if bps >= 100_000 => {
                let target_b_per_ms = ((bps as f64) * PACER_BWE_HEADROOM / 8.0 / 1000.0).round() as usize;
                target_b_per_ms.clamp(MIN_RATE_BYTES_PER_MS, MAX_RATE_BYTES_PER_MS)
            }
            _ => DEFAULT_RATE_BYTES_PER_MS,
        };

        let mut max_burst = match bwe_bps {
            Some(bps) if bps >= 20_000_000 => MAX_BURST_BYTES,
            Some(bps) if bps >= 8_000_000 => DEFAULT_BURST_BYTES,
            Some(bps) if bps >= 100_000 => 16 * 1024,
            _ => DEFAULT_BURST_BYTES,
        };

        if let Some(rtt) = rtt_ms {
            if rtt > 120 {
                max_burst = max_burst.min(HIGH_RTT_BURST_CAP_BYTES);
            } else if rtt > 20 && max_burst > DEFAULT_BURST_BYTES {
                // Only unlock the 48 KB LAN burst when RTT is truly low (<= 20 ms).
                max_burst = DEFAULT_BURST_BYTES;
            }
        }

        if let Some(loss) = loss_pct {
            if loss >= 5.0 {
                max_burst = (max_burst / 2).max(MIN_BURST_BYTES);
                bytes_per_ms = ((bytes_per_ms as f64) * 0.85).round() as usize;
                bytes_per_ms = bytes_per_ms.max(MIN_RATE_BYTES_PER_MS);
            } else if loss >= 2.0 {
                max_burst = ((max_burst as f64) * 0.75).round() as usize;
                max_burst = max_burst.max(MIN_BURST_BYTES);
            }
        }

        // Anti-starvation floor: never pace below target_bitrate * 1.25 even if BWE underestimates.
        let target_floor = match target_bitrate_kbps {
            Some(kbps) if kbps > 0 => {
                ((kbps as f64) * 1000.0 * PACER_BWE_HEADROOM / 8.0 / 1000.0).round() as usize
            }
            _ => 0,
        };
        let effective_floor = MIN_RATE_BYTES_PER_MS.max(target_floor).min(MAX_RATE_BYTES_PER_MS);

        Self {
            bytes_per_ms: bytes_per_ms.clamp(effective_floor, MAX_RATE_BYTES_PER_MS),
            max_burst_bytes: max_burst.clamp(MIN_BURST_BYTES, MAX_BURST_BYTES),
        }
    }

    #[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub(crate) fn bps(&self) -> u64 {
        (self.bytes_per_ms as u64) * 8 * 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_no_bwe() {
        let p = AdaptivePacerParams::compute(None, None, None, None);
        assert_eq!(p.bytes_per_ms, DEFAULT_RATE_BYTES_PER_MS);
        assert_eq!(p.max_burst_bytes, DEFAULT_BURST_BYTES);
    }

    #[test]
    fn clean_link_without_bwe_preserves_full_rate_and_burst() {
        // Real dell->lenovo scenario: 28ms RTT, 0% loss, NullPacer/TxPacer mode (bwe=None).
        let p = AdaptivePacerParams::compute(None, Some(10_000), Some(28), Some(0.0));
        assert_eq!(p.bytes_per_ms, DEFAULT_RATE_BYTES_PER_MS);
        assert_eq!(p.max_burst_bytes, DEFAULT_BURST_BYTES);
    }

    #[test]
    fn playout_delay_tiers_bound_chrome_jitter_buffer() {
        assert_eq!(compute_playout_delay_10ms(None, None), (0, 0));
        assert_eq!(compute_playout_delay_10ms(Some(28), Some(0.0)), (0, 0));
        assert_eq!(compute_playout_delay_10ms(Some(80), Some(1.9)), (0, 0));
        assert_eq!(compute_playout_delay_10ms(Some(110), Some(0.0)), (0, 4));
        assert_eq!(compute_playout_delay_10ms(Some(28), Some(2.5)), (0, 4));
        assert_eq!(compute_playout_delay_10ms(Some(200), Some(0.0)), (0, 8));
        assert_eq!(compute_playout_delay_10ms(Some(28), Some(6.0)), (0, 8));
    }

    #[test]
    fn lan_high_bwe_low_rtt_opens_burst_and_rate() {
        let p = AdaptivePacerParams::compute(Some(40_000_000), Some(12_000), Some(8), Some(0.0));
        assert_eq!(p.max_burst_bytes, MAX_BURST_BYTES);
        assert!(p.bytes_per_ms > DEFAULT_RATE_BYTES_PER_MS);
        assert!(p.bytes_per_ms <= MAX_RATE_BYTES_PER_MS);
    }

    #[test]
    fn weak_link_and_loss_tighten_burst_without_going_below_floor() {
        let p = AdaptivePacerParams::compute(Some(1_000_000), None, Some(150), Some(6.0));
        assert_eq!(p.max_burst_bytes, MIN_BURST_BYTES);
        assert_eq!(p.bytes_per_ms, MIN_RATE_BYTES_PER_MS);
    }

    #[test]
    fn huge_bwe_clamps_to_ceiling() {
        let p = AdaptivePacerParams::compute(Some(500_000_000), Some(24_000), Some(5), Some(0.0));
        assert_eq!(p.bytes_per_ms, MAX_RATE_BYTES_PER_MS);
        assert_eq!(p.max_burst_bytes, MAX_BURST_BYTES);
    }

    #[test]
    fn moderate_loss_shrinks_burst_proportionally() {
        let clean = AdaptivePacerParams::compute(Some(12_000_000), None, Some(30), Some(0.0));
        let lossy = AdaptivePacerParams::compute(Some(12_000_000), None, Some(30), Some(3.0));
        assert!(lossy.max_burst_bytes < clean.max_burst_bytes);
        assert!(lossy.max_burst_bytes >= MIN_BURST_BYTES);
    }

    #[test]
    fn priority_packet_uses_rfc7983_demux_and_never_reorders_small_video_rtp() {
        // STUN binding (b0 = 0x00)
        assert!(is_priority_packet(&[0x00, 0x01, 0x00, 0x00]));
        // Small DTLS/SCTP DataChannel input/ping/audio (b0 = 23 application_data)
        let mut dtls_small = vec![0u8; 120];
        dtls_small[0] = 23;
        assert!(is_priority_packet(&dtls_small));
        // Large DTLS/SCTP bulk upload chunk stays in normal queue
        let mut dtls_bulk = vec![0u8; 1100];
        dtls_bulk[0] = 23;
        assert!(!is_priority_packet(&dtls_bulk));
        // RTCP SR (200), RR (201), RTPFB/NACK/TWCC (205), PSFB/PLI (206)
        for pt in [200u8, 201, 205, 206] {
            let mut rtcp = vec![0u8; 64];
            rtcp[0] = 0x80;
            rtcp[1] = pt;
            assert!(is_priority_packet(&rtcp), "RTCP pt={pt} must be priority");
        }
        // Small H.264 video RTP (PT=114, PT=118 with/without marker bit):
        // trailing FU-A slice or small static P-frame <= 300B must NEVER jump ahead!
        for b1 in [114u8, 114 | 0x80, 118, 118 | 0x80] {
            let mut small_rtp = vec![0u8; 180];
            small_rtp[0] = 0x80;
            small_rtp[1] = b1;
            assert!(!is_priority_packet(&small_rtp), "small video RTP b1={b1} must stay FIFO");
        }
        // Large video RTP FU-A
        let mut large_rtp = vec![0u8; 1200];
        large_rtp[0] = 0x80;
        large_rtp[1] = 118;
        assert!(!is_priority_packet(&large_rtp));
    }

    #[test]
    fn bwe_underestimate_never_paces_below_target_times_headroom() {
        // BWE stuck at initial 4 Mbps while target encoding is 7.6 Mbps.
        let p = AdaptivePacerParams::compute(Some(4_000_000), Some(7_600), Some(36), Some(0.0));
        // Floor = 7600 * 1.25 / 8 = 1187.5 -> 1188 B/ms (~9.5 Mbps)
        assert!(p.bytes_per_ms >= 1188, "got {} B/ms", p.bytes_per_ms);
    }
}
