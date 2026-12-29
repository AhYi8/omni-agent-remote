//! Optional direct WebRTC P2P channel (video + DataChannel input) using str0m.
//!
//! Signaling reuses the existing gateway WSS + stdin/stdout JSON channel:
//!   Command::WebRtcOffer { sdp } -> {"event":"webrtc_answer","sdp":"..."}
//!
//! Any failure (NAT, STUN timeout, SDP error) is non-fatal: the existing
//! RTSP/MediaMTX relay path keeps running uninterrupted.

mod bulk;
mod dc;
mod stun;

pub use dc::P2pControl;
#[allow(unused_imports)]
pub use stun::{build_stun_binding_request, parse_stun_binding_response};

use std::collections::VecDeque;
use std::io::{ErrorKind, Read};

use base64::Engine;
use bulk::Packet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::channel::{ChannelId, Reliability};
use str0m::crypto::from_feature_flags;
use str0m::format::{Codec, PayloadParams};
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::rtsp::H264StreamState;
use crate::video_queue::{note_failed_send, take_keyframe_request, QueueWindow, LOG_INTERVAL};
use crate::permission::{filter_input_events, Mode, Permission};
use crate::InputEvent;
use dc::{parse_dc_message, DcAction};
use stun::{discover_stun_srflx, enumerate_local_ipv4s, select_local_ipv4};

enum P2pCmd {
    Offer {
        sdp: String,
        reply: mpsc::SyncSender<anyhow::Result<String>>,
    },
    SetBweTarget {
        min_kbps: u64,
        desired_kbps: u64,
    },
}

enum FileJob {
    List(String, bool),
    Down { dir: String, name: String, split: bool },
    UpStart { id: u32, name: String, size: u64, sha256: Option<String>, split: bool },
    UpText { id: u32, data: String },
    UpBytes { id: u32, data: Vec<u8> },
    UpEnd { id: u32, split: bool },
    UpCancel { id: u32 },
    CancelAll,
}

/// File IO runs on its own thread: on macOS, reading ~/Desktop or
/// ~/Downloads can block indefinitely behind a TCC permission prompt.
/// Doing that on the P2P thread froze video + DataChannel (black screen,
/// then ICE disconnect). Responses go back as bulk/control Packets.
fn spawn_file_worker(out: mpsc::SyncSender<Packet>) -> mpsc::SyncSender<FileJob> {
    spawn_file_worker_with(
        out,
        crate::file_transfer::UPLOAD_IDLE_TIMEOUT,
        None,
    )
    .0
}

fn spawn_file_worker_with(
    out: mpsc::SyncSender<Packet>,
    idle_timeout: Duration,
    upload_dir_override: Option<PathBuf>,
) -> (mpsc::SyncSender<FileJob>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::sync_channel::<FileJob>(64);
    let handle = std::thread::Builder::new()
        .name("p2p-file-io".into())
        .spawn(move || {
            let expired = if let Some(dir) = upload_dir_override.as_deref() {
                crate::file_transfer::cleanup_expired_uploads(
                    dir,
                    SystemTime::now(),
                    crate::file_transfer::STALE_PARTIAL_AGE,
                )
            } else {
                crate::file_transfer::cleanup_expired_uploads_default()
            };
            if expired > 0 {
                eprintln!("文件上传清理：启动时回收了 {expired} 个过期临时文件");
            }
            let mut active_upload: Option<(crate::file_transfer::ActiveUpload, bool)> = None;
            let mut out_file_id = 0u32;
            let send = |value: serde_json::Value, split| {
                out.send(Packet::text(value.to_string(), split))
            };
            loop {
                let job = if let Some((up, split)) = active_upload.as_ref() {
                    let idle = up.idle_for();
                    if idle >= idle_timeout {
                        let (up, split) = active_upload.take().unwrap();
                        let id = up.id;
                        drop(up);
                        if send(serde_json::json!({
                            "type": "file_up_err", "id": id,
                            "error": "上传超时，已清理未完成文件",
                        }), split).is_err() { return; }
                        continue;
                    }
                    let wait = idle_timeout.saturating_sub(idle);
                    match rx.recv_timeout(wait) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let (up, split) = active_upload.take().unwrap();
                            let id = up.id;
                            drop(up);
                            if send(serde_json::json!({
                                "type": "file_up_err", "id": id,
                                "error": "上传超时，已清理未完成文件",
                            }), split).is_err() { return; }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(job) => job,
                        Err(_) => break,
                    }
                };
                match job {
                    FileJob::List(dir, split) => {
                        let msg = match crate::file_transfer::list_dir_entries_checked(&dir) {
                            Ok(files) => serde_json::json!({"type":"file_list_res","dir":dir,"files":files}),
                            Err(e) => serde_json::json!({"type":"notice","code":"file_list_err","message":e}),
                        };
                        if send(msg, split).is_err() { return; }
                    }
                    FileJob::Down { dir, name, split } => {
                        out_file_id = out_file_id.wrapping_add(1).max(1);
                        let id = out_file_id;
                        let result = (|| -> Result<(), String> {
                            let (fname, size, file) = crate::file_transfer::open_download(&dir, &name)?;
                            let mut file = file.take(size);
                            let disconnected = |_| "连接已断开".to_owned();
                            send(serde_json::json!({"type":"file_down_start","id":id,"name":fname,"size":size}), split)
                                .map_err(disconnected)?;
                            let mut buf = [0u8; crate::file_transfer::CHUNK_RAW_BYTES];
                            let mut received = 0;
                            loop {
                                let cap = if split { bulk::CHUNK } else { buf.len() };
                                let n = file.read(&mut buf[..cap]).map_err(|e| e.to_string())?;
                                if n == 0 { break; }
                                received += n as u64;
                                if split {
                                    out.send(Packet::chunk(bulk::DOWN, id, &buf[..n])).map_err(disconnected)?;
                                } else {
                                    let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                                    send(serde_json::json!({"type":"file_down_chunk","id":id,"data":data}), false)
                                        .map_err(disconnected)?;
                                }
                            }
                            if received != size { return Err("文件在传输期间发生变化".into()); }
                            send(serde_json::json!({"type":"file_down_end","id":id}), split).map_err(disconnected)
                        })();
                        if let Err(error) = result {
                            if send(serde_json::json!({"type":"notice","code":"file_down_err",
                                "message":format!("文件下载失败: {error}")}), split).is_err() { return; }
                        }
                    }
                    FileJob::UpStart { id, name, size, sha256, split } => {
                        // New upload aborts any unfinished one on this
                        // connection and cleans its .part file.
                        active_upload = None;
                        let started = if let Some(dir) = upload_dir_override.as_deref() {
                            crate::file_transfer::ActiveUpload::start_in(
                                dir, id, &name, size, sha256.as_deref(),
                            )
                        } else {
                            crate::file_transfer::ActiveUpload::start(
                                id, &name, size, sha256.as_deref(),
                            )
                        };
                        match started {
                            Ok(up) => active_upload = Some((up, split)),
                            Err(error) => {
                                if send(serde_json::json!({"type":"file_up_err","id":id,"error":error}), split).is_err() { return; }
                            }
                        }
                    }
                    job @ (FileJob::UpText { .. } | FileJob::UpBytes { .. }) => {
                        if let Some((up, split)) = active_upload.as_mut() {
                            let mode = *split;
                            let id = up.id;
                            let result = match job {
                                FileJob::UpText { id: fid, data } if fid == id && !mode => up.write_b64(&data),
                                FileJob::UpBytes { id: fid, data } if fid == id && mode => up.write_bytes(&data),
                                _ => continue,
                            };
                            if let Err(error) = result {
                                active_upload = None;
                                if send(serde_json::json!({"type":"file_up_err","id":id,"error":error}), mode).is_err() { return; }
                            }
                        }
                    }
                    FileJob::UpEnd { id, split } => {
                        if !active_upload.as_ref().is_some_and(|(up, mode)| up.id == id && *mode == split) { continue; }
                        let (up, _) = active_upload.take().unwrap();
                        // finish() verifies size + optional SHA-256, then
                        // atomically publishes without overwriting.
                        let msg = match up.finish() {
                            Ok((name, path, size)) => serde_json::json!({"type":"file_up_done","id":id,"name":name,"path":path,"size":size}),
                            Err(error) => serde_json::json!({"type":"file_up_err","id":id,"error":error}),
                        };
                        if send(msg, split).is_err() { return; }
                    }
                    FileJob::UpCancel { id } => {
                        if active_upload.as_ref().is_some_and(|(up, _)| up.id == id) {
                            active_upload = None;
                        }
                    }
                    FileJob::CancelAll => {
                        active_upload = None;
                    }
                }
            }
        })
        .expect("spawn p2p file io thread");
    (tx, handle)
}

type ImageRx = Option<(u32, usize, Vec<u8>)>;
fn append_image(image: &mut ImageRx, id: u32, data: &[u8]) {
    if let Some((active, total, bytes)) = image.as_mut() {
        if *active == id {
            if bytes.len() + data.len() > *total {
                *image = None;
            } else {
                bytes.extend_from_slice(data);
            }
        }
    }
}

struct P2pFrame {
    data: Vec<u8>,
    pts_90k: u64,
    captured_at: Instant,
    queued_at: Option<Instant>,
}

/// Instant loopback UDP wakeup for `run_loop` so new video frames / DC messages
/// do not sit waiting for `socket.recv_from()` timeout (previously 8–22 ms).
struct WakeSignal {
    armed: AtomicBool,
    pending_work: AtomicU64,
    target: std::sync::Mutex<Option<(UdpSocket, SocketAddr)>>,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            pending_work: AtomicU64::new(0),
            target: std::sync::Mutex::new(None),
        }
    }

    fn set_target(&self, pair: Option<(UdpSocket, SocketAddr)>) {
        if let Ok(mut g) = self.target.lock() {
            *g = pair;
        }
    }

    fn notify(&self) {
        self.pending_work.fetch_add(1, Ordering::Release);
        if self.armed.swap(false, Ordering::AcqRel) {
            if let Ok(g) = self.target.lock() {
                if let Some((sock, dst)) = g.as_ref() {
                    let _ = sock.send_to(&[0u8], dst);
                }
            }
        }
    }

    fn seq(&self) -> u64 {
        self.pending_work.load(Ordering::Acquire)
    }

    fn arm_if_unchanged(&self, seen_seq: u64) -> bool {
        self.armed.store(true, Ordering::Release);
        if self.pending_work.load(Ordering::Acquire) != seen_seq {
            self.armed.store(false, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct P2pHandle {
    cmd_tx: mpsc::Sender<P2pCmd>,
    frame_tx: mpsc::SyncSender<P2pFrame>,
    dc_out_tx: mpsc::SyncSender<String>,
    wake: Arc<WakeSignal>,
    connected: Arc<AtomicBool>,
    keyframe_req: Arc<AtomicBool>,
    urgent_kf_req: Arc<AtomicBool>,
    dc_opened: Arc<AtomicBool>,
    full_drops: Arc<AtomicU64>,
    timing_stats: Arc<std::sync::Mutex<crate::frame_metrics::P2pTimingStats>>,
    bwe_stats: Arc<std::sync::Mutex<Option<BweSnapshot>>>,
    pacer_stats: Arc<std::sync::Mutex<Option<PacerSnapshot>>>,
    net_fb: Arc<std::sync::Mutex<Option<NetFeedback>>>,
}

/// Snapshot of active P2P pacer & playout-delay state (always populated on P2P,
/// even when str0m's LeakyBucketPacer/BWE is off).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacerSnapshot {
    pub mode: &'static str,
    pub pacer_bps: u64,
    pub pacer_burst_bytes: usize,
    pub playout_max_ms: u32,
}

impl PacerSnapshot {
    pub fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "mode": self.mode,
            "pacer_bps": self.pacer_bps,
            "pacer_burst_bytes": self.pacer_burst_bytes,
            "playout_max_ms": self.playout_max_ms,
        })
    }
}

/// Snapshot of sender-side str0m BWE / TWCC estimate and current TxPacer limits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BweSnapshot {
    pub estimated_bps: u64,
    pub source: &'static str,
    pub can_probe: bool,
    pub pacer_bps: u64,
    pub pacer_burst_bytes: usize,
}

impl BweSnapshot {
    pub fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "estimated_bps": self.estimated_bps,
            "source": self.source,
            "can_probe": self.can_probe,
            "pacer_bps": self.pacer_bps,
            "pacer_burst_bytes": self.pacer_burst_bytes,
        })
    }
}

/// Opt-in A/B switch for str0m's built-in GoogCC BWE (`LeakyBucketPacer`).
///
/// Default is OFF (`NullPacer` + single-layer `TxPacer`): in str0m 0.26,
/// `enable_bwe` is hard-coupled to `LeakyBucketPacer` (40ms debt stalls,
/// 1.1x pacing cap, 1-packet-per-timeout gate, forced RTX padding), which
/// stalled 110–180 KB desktop IDRs by 150–400ms and drove Chrome's jitter
/// buffer to 600–1000ms. Setting `OMNI_P2P_BWE=1` enables str0m BWE with
/// `TxPacer` bypassed (single pacer, zero forced padding) for A/B testing.
fn p2p_bwe_enabled() -> bool {
    std::env::var("OMNI_P2P_BWE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "on"))
}

const BWE_MIN_KBPS: u64 = 0;
const BWE_DEFAULT_DESIRED_KBPS: u64 = 12_000;

/// Latest viewer-reported network feedback over P2P DataChannel (`net_feedback`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetFeedback {
    pub rtt_ms: Option<u32>,
    pub loss_pct: Option<f32>,
    pub at: Instant,
}

impl P2pHandle {
    pub fn spawn(
        input_tx: mpsc::Sender<Vec<InputEvent>>,
        ctrl_tx: mpsc::Sender<P2pControl>,
        permission: Permission,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<P2pCmd>();
        // Bounded queue: if P2P falls behind, drop frames instead of stalling capture.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<P2pFrame>(8);
        let (dc_out_tx, dc_out_rx) = mpsc::sync_channel::<String>(32);
        let connected = Arc::new(AtomicBool::new(false));
        let keyframe_req = Arc::new(AtomicBool::new(false));
        let urgent_kf_req = Arc::new(AtomicBool::new(false));
        let dc_opened = Arc::new(AtomicBool::new(false));
        let full_drops = Arc::new(AtomicU64::new(0));
        let thread_drops = Arc::clone(&full_drops);
        let wake = Arc::new(WakeSignal::new());
        let thread_wake = Arc::clone(&wake);
        let timing_stats = Arc::new(std::sync::Mutex::new(crate::frame_metrics::P2pTimingStats::default()));
        let thread_timing_stats = Arc::clone(&timing_stats);
        let bwe_stats = Arc::new(std::sync::Mutex::new(None));
        let thread_bwe_stats = Arc::clone(&bwe_stats);
        let pacer_stats = Arc::new(std::sync::Mutex::new(None));
        let thread_pacer_stats = Arc::clone(&pacer_stats);
        let net_fb = Arc::new(std::sync::Mutex::new(None));
        let thread_net_fb = Arc::clone(&net_fb);
        let conn_flag = Arc::clone(&connected);
        let kf_flag = Arc::clone(&keyframe_req);
        let urgent_kf_flag = Arc::clone(&urgent_kf_req);
        let dco_flag = Arc::clone(&dc_opened);
        std::thread::Builder::new()
            .name("p2p-webrtc".into())
            .spawn(move || {
                from_feature_flags().install_process_default();
                run_loop(
                    cmd_rx, frame_rx, dc_out_rx, thread_wake, input_tx, ctrl_tx, conn_flag, kf_flag,
                    urgent_kf_flag, dco_flag, thread_drops, thread_timing_stats, thread_bwe_stats,
                    thread_pacer_stats, thread_net_fb, permission,
                );
            })
            .expect("spawn p2p thread");
        Self {
            cmd_tx,
            frame_tx,
            dc_out_tx,
            wake,
            connected,
            keyframe_req,
            urgent_kf_req,
            dc_opened,
            full_drops,
            timing_stats,
            bwe_stats,
            pacer_stats,
            net_fb,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn take_keyframe_request(&self, ready: bool) -> bool {
        take_keyframe_request(&self.keyframe_req, ready)
    }

    /// True once immediately after a peer connects so the sender can bypass
    /// PLI cooldown and emit an instant SPS+PPS+IDR frame.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn take_urgent_keyframe(&self) -> bool {
        if self.urgent_kf_req.swap(false, Ordering::Relaxed) {
            self.keyframe_req.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn take_dc_opened(&self) -> bool {
        self.dc_opened.swap(false, Ordering::Relaxed)
    }

    pub fn send_dc_json(&self, json: String) {
        if self.dc_out_tx.try_send(json).is_ok() {
            self.wake.notify();
        }
    }

    /// Latest aggregated P2P sender timing stats (queue wait, tx interval, tx pace, pts drift).
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn p2p_timing_stats(&self) -> crate::frame_metrics::P2pTimingStats {
        self.timing_stats.lock().ok().map(|g| *g).unwrap_or_default()
    }

    /// Latest str0m BWE/TWCC estimate and active TxPacer limits (updated periodically).
    pub fn bwe_snapshot(&self) -> Option<BweSnapshot> {
        self.bwe_stats.lock().ok().and_then(|g| *g)
    }

    /// Latest active pacer & playout-delay snapshot (available even with str0m BWE off).
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn pacer_snapshot(&self) -> Option<PacerSnapshot> {
        self.pacer_stats.lock().ok().and_then(|g| *g)
    }

    /// Latest fresh (< 10 s) viewer-reported RTT/loss from DataChannel `net_feedback`.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn net_feedback(&self) -> Option<NetFeedback> {
        self.net_fb
            .lock()
            .ok()
            .and_then(|g| *g)
            .filter(|fb| fb.at.elapsed() < Duration::from_secs(10))
    }

    /// Update str0m BWE min/desired target bitrate so probing tracks the active tier/preset.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn set_bwe_target(&self, min_kbps: u64, desired_kbps: u64) {
        let desired_k = desired_kbps.max(600);
        let min_k = min_kbps.min(desired_k);
        if self
            .cmd_tx
            .send(P2pCmd::SetBweTarget {
                min_kbps: min_k,
                desired_kbps: desired_k,
            })
            .is_ok()
        {
            self.wake.notify();
        }
    }

    pub fn accept_offer(&self, sdp: String) -> anyhow::Result<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(P2pCmd::Offer { sdp, reply: tx })
            .map_err(|_| anyhow::anyhow!("p2p thread exited"))?;
        self.wake.notify();
        rx.recv_timeout(Duration::from_secs(8))
            .map_err(|_| anyhow::anyhow!("p2p answer timed out"))?
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn send_frame(&self, data: &[u8], pts_90k: u64) {
        self.send_frame_at(data, pts_90k, Instant::now());
    }

    pub fn send_frame_at(&self, data: &[u8], pts_90k: u64, captured_at: Instant) {
        let bytes = data.to_vec();
        let connected = self.is_connected();
        let result = self.frame_tx.try_send(P2pFrame {
            data: bytes,
            pts_90k,
            captured_at,
            queued_at: connected.then(Instant::now),
        });
        if result.is_ok() {
            if connected {
                self.wake.notify();
            }
        } else if let Err(e) = result {
            note_failed_send(e, connected, &self.full_drops, &self.keyframe_req);
        }
    }
}

fn emit(v: serde_json::Value) {
    println!("{v}");
}

/// Non-blocking token-bucket UDP burst pacer.
///
/// AMF/hardware IDR keyframes are 145–245 KB (~130–225 RTP packets). Blasting
/// the entire keyframe synchronously in <0.5 ms overflows Windows' default
/// 64 KB UDP receive buffer and Wi-Fi/NAT queues (~12% packet loss right on the
/// IDR). Capping bursts at 28 KB and draining at ~40 Mbps (5000 B/ms) adds
/// 0 ms latency to normal P-frames, STUN, RTCP, and DataChannel input while
/// delivering large IDRs cleanly in strict FIFO order.
struct TxPacer {
    high_queue: VecDeque<(Vec<u8>, SocketAddr)>,
    queue: VecDeque<(Vec<u8>, SocketAddr, Instant)>,
    tokens: usize,
    last_refill: Instant,
    bytes_per_ms: usize,
    max_burst_bytes: usize,
}

impl TxPacer {
    #[cfg(test)]
    const MAX_BURST_BYTES: usize = crate::p2p_pace::DEFAULT_BURST_BYTES;
    const MAX_QUEUED_PACKETS: usize = 1024;

    fn new(now: Instant) -> Self {
        let defaults = crate::p2p_pace::AdaptivePacerParams::default();
        Self {
            high_queue: VecDeque::new(),
            queue: VecDeque::new(),
            tokens: defaults.max_burst_bytes,
            last_refill: now,
            bytes_per_ms: defaults.bytes_per_ms,
            max_burst_bytes: defaults.max_burst_bytes,
        }
    }

    fn update_params(&mut self, params: crate::p2p_pace::AdaptivePacerParams) {
        self.bytes_per_ms = params.bytes_per_ms;
        self.max_burst_bytes = params.max_burst_bytes;
        if self.tokens > self.max_burst_bytes {
            self.tokens = self.max_burst_bytes;
        }
    }

    fn current_params(&self) -> crate::p2p_pace::AdaptivePacerParams {
        crate::p2p_pace::AdaptivePacerParams {
            bytes_per_ms: self.bytes_per_ms,
            max_burst_bytes: self.max_burst_bytes,
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt_us = now.saturating_duration_since(self.last_refill).as_micros();
        if dt_us == 0 {
            return;
        }
        let add = ((dt_us * self.bytes_per_ms as u128) / 1000) as usize;
        if add > 0 {
            self.tokens = (self.tokens + add).min(self.max_burst_bytes);
            self.last_refill = now;
        }
    }

    fn push(&mut self, data: Vec<u8>, dest: SocketAddr, now: Instant) {
        if crate::p2p_pace::is_priority_packet(&data) {
            if self.high_queue.len() >= Self::MAX_QUEUED_PACKETS / 2 {
                self.high_queue.pop_front();
            }
            self.high_queue.push_back((data, dest));
        } else {
            if self.queue.len() >= Self::MAX_QUEUED_PACKETS {
                self.queue.pop_front();
            }
            self.queue.push_back((data, dest, now));
        }
    }

    fn drain_with<F: FnMut(&[u8], SocketAddr, Option<Duration>)>(
        &mut self,
        now: Instant,
        mut send_fn: F,
    ) {
        self.refill(now);
        // Bounded priority lane: drain small control/audio/RTCP/input packets
        // ahead of video bursts so low BWE cannot starve them.
        let mut prio_sent = 0usize;
        while prio_sent < crate::p2p_pace::MAX_PRIORITY_BURST_PER_DRAIN {
            let Some((pkt, dest)) = self.high_queue.pop_front() else {
                break;
            };
            self.tokens = self.tokens.saturating_sub(pkt.len().max(1));
            send_fn(&pkt, dest, None);
            prio_sent += 1;
        }
        while let Some((pkt, _, _)) = self.queue.front() {
            let cost = pkt.len().max(1);
            if self.tokens < cost && self.tokens < self.max_burst_bytes {
                break;
            }
            let (pkt, dest, enqueued_at) = self.queue.pop_front().unwrap();
            self.tokens = self.tokens.saturating_sub(cost);
            send_fn(&pkt, dest, Some(now.saturating_duration_since(enqueued_at)));
        }
    }

    fn drain(
        &mut self,
        now: Instant,
        socket: &UdpSocket,
        pace_ring: &mut crate::frame_metrics::DurationRing,
    ) {
        self.drain_with(now, |pkt, dest, wait| {
            let _ = socket.send_to(pkt, dest);
            if let Some(d) = wait {
                pace_ring.record(d);
            }
        });
    }

    fn has_pending(&self) -> bool {
        !self.high_queue.is_empty() || !self.queue.is_empty()
    }

    fn next_delay(&self, now: Instant) -> Option<Duration> {
        if !self.high_queue.is_empty() {
            return Some(Duration::ZERO);
        }
        let (pkt, _, _) = self.queue.front()?;
        let need = pkt.len().saturating_sub(self.tokens);
        if need == 0 {
            return Some(Duration::ZERO);
        }
        let elapsed_us = now.saturating_duration_since(self.last_refill).as_micros() as u64;
        let target_us = ((need as u64) * 1000).div_ceil(self.bytes_per_ms.max(1) as u64);
        Some(Duration::from_micros(target_us.saturating_sub(elapsed_us).max(100)))
    }
}

/// Configure str0m with `packetization-mode=1` H.264 profiles in preference
/// order: High (matching Windows hwcodec `FF_PROFILE_H264_HIGH` and macOS
/// VideoToolbox) first, with Constrained High, Main, Constrained Baseline,
/// and Baseline fallbacks — all with RTX enabled.
///
/// `packetization-mode=0` is excluded because str0m's `H264Packetizer` emits
/// STAP-A and FU-A packets which require `packetization-mode=1` per RFC 6184.
fn configure_h264_codecs(mut cfg: RtcConfig) -> RtcConfig {
    let cc = cfg.codec_config();
    cc.clear();
    cc.add_h264(114.into(), Some(115.into()), true, 0x64001f); // High
    cc.add_h264(116.into(), Some(117.into()), true, 0x640c1f); // Constrained High
    cc.add_h264(123.into(), Some(119.into()), true, 0x4d001f); // Main
    cc.add_h264(108.into(), Some(109.into()), true, 0x42e01f); // Constrained Baseline
    cc.add_h264(127.into(), Some(121.into()), true, 0x42001f); // Baseline
    cfg
}

/// Select the best negotiated H.264 payload type for the active encoder's
/// `profile_idc` (defaulting to `0x64` High when SPS has not yet been seen).
fn select_h264_pt<'a>(
    params: impl Iterator<Item = &'a PayloadParams>,
    target_profile_idc: Option<u8>,
) -> Option<(Pt, Option<u32>, Option<u8>, Option<Pt>)> {
    let desired = target_profile_idc.unwrap_or(0x64);
    params
        .filter(|p| p.spec().codec == Codec::H264)
        .max_by_key(|p| {
            let fmt = p.spec().format;
            let pm = fmt.packetization_mode.unwrap_or(0);
            let plid = fmt.profile_level_id.unwrap_or(0x42001f);
            let pidc = ((plid >> 16) & 0xff) as u8;
            let iop = ((plid >> 8) & 0xff) as u8;
            let level = (plid & 0xff) as usize;
            let mut score: usize = 0;
            if pm == 1 {
                score += 100_000;
            }
            if pidc == desired {
                score += 10_000;
            }
            score += match pidc {
                0x64 => 4_000,                  // High / Constrained High
                0x4d => 3_000,                  // Main
                0x42 if (iop & 0x40) != 0 => 2_000, // Constrained Baseline
                0x42 => 1_000,                  // Baseline
                _ => 500,
            };
            if p.resend().is_some() {
                score += 200;
            }
            // Prefer standard High (iop==0x00) slightly over Constrained High when equal.
            if pidc == 0x64 && iop == 0x00 {
                score += 100;
            }
            score + level
        })
        .map(|p| {
            (
                p.pt(),
                p.spec().format.profile_level_id,
                p.spec().format.packetization_mode,
                p.resend(),
            )
        })
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    wake_from: Option<SocketAddr>,
    bwe_enabled: bool,
    video_mid: Option<Mid>,
    h264_pt: Option<Pt>,
    h264_profile_idc: Option<u8>,
    awaiting_keyframe: bool,
    last_pts_90k: Option<u64>,
    last_tx_at: Option<Instant>,
    tx_pacer: TxPacer,
    target_bitrate_kbps: Option<u32>,
    last_write_err_log: Instant,
    write_err_suppressed: u64,
    dc_id: Option<ChannelId>,
    motion_id: Option<ChannelId>,
    bulk_id: Option<ChannelId>,
    split: bool,
    split_supported: bool,
    last_motion: Option<u32>,
    image: ImageRx,
    legacy_image: ImageRx,
    image_out: VecDeque<Packet>,
    download: mpsc::SyncSender<FileJob>,
    upload: mpsc::SyncSender<FileJob>,
    file_out: mpsc::Receiver<Packet>,
    file_pending: Option<Packet>,
    connected: bool,
}

/// Outbound DataChannel messages a watch viewer may receive.
/// Stats/monitors/notices/audio/cursor/privacy state are viewing
/// information; clipboard and file payloads are host data.
fn dc_out_allowed_in_watch(msg: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(msg) else {
        return false;
    };
    !matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some(
            "clipboard"
                | "clip_img_start"
                | "clip_img_chunk"
                | "clip_img_end"
                | "file_list_res"
                | "file_down_start"
                | "file_down_chunk"
                | "file_down_end"
                | "file_up_done"
                | "file_up_err"
        )
    )
}

fn send_bulk_packet(
    rtc: &mut Rtc, control: Option<ChannelId>, bulk: Option<ChannelId>, packet: &Packet,
) -> bool {
    let id = if packet.split { bulk } else { control };
    let Some(mut channel) = id.and_then(|id| rtc.channel(id)) else {
        // Drop responses for a closed channel; never reroute a partial transfer.
        return true;
    };
    if channel.buffered_amount().saturating_add(packet.bytes.len()) > bulk::HIGH_WATER {
        return false;
    }
    match channel.write(packet.binary, &packet.bytes) {
        Ok(accepted) => accepted,
        Err(e) => {
            eprintln!("p2p: transfer channel write failed: {e}");
            true
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    cmd_rx: mpsc::Receiver<P2pCmd>,
    frame_rx: mpsc::Receiver<P2pFrame>,
    dc_out_rx: mpsc::Receiver<String>,
    wake: Arc<WakeSignal>,
    input_tx: mpsc::Sender<Vec<InputEvent>>,
    ctrl_tx: mpsc::Sender<P2pControl>,
    conn_flag: Arc<AtomicBool>,
    kf_flag: Arc<AtomicBool>,
    urgent_kf_flag: Arc<AtomicBool>,
    dco_flag: Arc<AtomicBool>,
    full_drops: Arc<AtomicU64>,
    timing_stats: Arc<std::sync::Mutex<crate::frame_metrics::P2pTimingStats>>,
    bwe_stats: Arc<std::sync::Mutex<Option<BweSnapshot>>>,
    pacer_stats: Arc<std::sync::Mutex<Option<PacerSnapshot>>>,
    net_fb: Arc<std::sync::Mutex<Option<NetFeedback>>>,
    permission: Permission,
) {
    let mut session: Option<Session> = None;
    let mut last_bwe_target: (u64, u64) = (BWE_MIN_KBPS, BWE_DEFAULT_DESIRED_KBPS);
    let mut h264_state = H264StreamState::default();
    let mut last_denied_log = Instant::now() - Duration::from_secs(10);
    let mut buf = vec![0u8; 2048];
    let mut last_cursor_poll = Instant::now();
    let mut last_cursor_shape: &'static str = "";
    let mut last_clip_poll = Instant::now();
    let mut last_clip_seq: u32 = crate::clipboard::sequence_number();
    let mut last_clip_text: String = String::new();
    let mut last_clip_img_hash: u64 = 0;
    let mut out_img_id: u32 = 1;
    let mut queue_window = QueueWindow::default();
    let mut queue_wait_ring = crate::frame_metrics::DurationRing::new(
        crate::frame_metrics::DEFAULT_WINDOW_CAPACITY,
        crate::frame_metrics::DEFAULT_SAMPLE_STRIDE,
    );
    let mut tx_interval_ring = crate::frame_metrics::DurationRing::new(
        crate::frame_metrics::DEFAULT_WINDOW_CAPACITY,
        crate::frame_metrics::DEFAULT_SAMPLE_STRIDE,
    );
    let mut tx_pace_ring = crate::frame_metrics::DurationRing::new(
        crate::frame_metrics::DEFAULT_WINDOW_CAPACITY,
        crate::frame_metrics::DEFAULT_SAMPLE_STRIDE,
    );
    let mut pts_drift_ring = crate::frame_metrics::DurationRing::new(
        crate::frame_metrics::DEFAULT_WINDOW_CAPACITY,
        crate::frame_metrics::DEFAULT_SAMPLE_STRIDE,
    );
    let mut queue_stats_pub_at = Instant::now();
    let mut queue_log_at = Instant::now();

    loop {
        let work_seq = wake.seq();
        // Handle pending offers.
        match cmd_rx.try_recv() {
            Ok(P2pCmd::Offer { sdp, reply }) => {
                // Replace any previous peer cleanly.
                if let Some(old) = session.as_ref() {
                    let _ = old.upload.try_send(FileJob::CancelAll);
                }
                wake.set_target(None);
                session = None;
                last_cursor_shape = "";
                last_clip_img_hash = 0;
                conn_flag.store(false, Ordering::Relaxed);
                if let Ok(mut g) = bwe_stats.lock() { *g = None; }
                if let Ok(mut g) = pacer_stats.lock() { *g = None; }
                if let Ok(mut g) = net_fb.lock() { *g = None; }
                let (min_k, des_k) = last_bwe_target;
                match create_session(&sdp, des_k, &wake) {
                    Ok((mut sess, answer)) => {
                        if sess.bwe_enabled {
                            sess.rtc.bwe().set_bitrate(Bitrate::kbps(min_k), Bitrate::kbps(des_k));
                        }
                        sess.target_bitrate_kbps = Some(des_k as u32);
                        let p = sess.tx_pacer.current_params();
                        if let Ok(mut g) = pacer_stats.lock() {
                            *g = Some(PacerSnapshot {
                                mode: if sess.bwe_enabled { "str0m_bwe" } else { "tx_pacer" },
                                pacer_bps: p.bps(),
                                pacer_burst_bytes: p.max_burst_bytes,
                                playout_max_ms: 0,
                            });
                        }
                        session = Some(sess);
                        emit(serde_json::json!({
                            "event": "p2p",
                            "state": "answering",
                        }));
                        let _ = reply.send(Ok(answer));
                    }
                    Err(e) => {
                        eprintln!("p2p: accept_offer failed: {e:#}");
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Ok(P2pCmd::SetBweTarget { min_kbps, desired_kbps }) => {
                let des_k = desired_kbps.max(600);
                let min_k = min_kbps.min(des_k);
                last_bwe_target = (min_k, des_k);
                if let Some(sess) = session.as_mut() {
                    if sess.bwe_enabled {
                        sess.rtc.bwe().set_bitrate(Bitrate::kbps(min_k), Bitrate::kbps(des_k));
                    }
                    sess.target_bitrate_kbps = Some(des_k as u32);
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => return,
        }

        // Drain encoded frames (always sniff SPS/PPS even when no peer is
        // connected so encoder frame #0's parameter sets are never lost).
        let mut latest_frames = Vec::new();
        let mut observed_batch = 0;
        let observe = session.as_ref().is_some_and(|s| s.connected);
        while let Ok(f) = frame_rx.try_recv() {
            if observe {
                if let Some(queued_at) = f.queued_at {
                    let wait = queued_at.elapsed();
                    queue_window.record_wait(wait);
                    queue_wait_ring.record(wait);
                    observed_batch += 1;
                }
                latest_frames.push(f);
            } else {
                h264_state.observe(&f.data);
            }
        }
        // std::mpsc does not expose occupancy. A drain batch can include
        // concurrent arrivals; log it as a batch, not a queue length.
        queue_window.record_load(observed_batch);
        if queue_stats_pub_at.elapsed() >= Duration::from_secs(2) {
            queue_stats_pub_at = Instant::now();
            if let Ok(mut g) = timing_stats.lock() {
                *g = crate::frame_metrics::P2pTimingStats {
                    queue_wait_ms: queue_wait_ring.stats(),
                    tx_interval_ms: tx_interval_ring.stats(),
                    tx_pace_ms: tx_pace_ring.stats(),
                    pts_drift_ms: pts_drift_ring.stats(),
                };
            }
        }
        if queue_log_at.elapsed() >= LOG_INTERVAL {
            queue_log_at = Instant::now();
            let drops = full_drops.swap(0, Ordering::Relaxed);
            queue_window.record_drops(drops);
            if let Some(line) = std::mem::take(&mut queue_window).summary("p2p", "drain_batch_peak", 8) {
                eprintln!("{line}");
            }
        }
        // Drain outbound control JSON messages.
        let mut dc_msgs = Vec::new();
        while let Ok(m) = dc_out_rx.try_recv() {
            dc_msgs.push(m);
        }

        let Some(sess) = session.as_mut() else {
            // No active P2P session; sleep briefly to avoid spinning.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };

        // Write pending video frames into str0m if negotiated & connected.
        if sess.connected {
            if let Some(mid) = sess.video_mid {
                for f in latest_frames {
                    let (prepared, is_idr) = h264_state.prepare_frame(&f.data);
                    let pidc = h264_state.profile_idc();
                    if pidc.is_some() && pidc != sess.h264_profile_idc {
                        if let Some(w) = sess.rtc.writer(mid) {
                            if let Some((pt, plid, pm, rtx)) =
                                select_h264_pt(w.payload_params(), pidc)
                            {
                                sess.h264_pt = Some(pt);
                                sess.h264_profile_idc = pidc;
                                eprintln!(
                                    "p2p: matched video pt={pt:?} for sps profile=0x{:02x} plid={plid:06x?} pm={pm:?} rtx={rtx:?}",
                                    pidc.unwrap_or(0)
                                );
                            }
                        }
                    }
                    if sess.awaiting_keyframe {
                        if !is_idr {
                            continue;
                        }
                        sess.awaiting_keyframe = false;
                    }
                    let Some(pt) = sess.h264_pt else { continue };
                    let payload = prepared.unwrap_or(f.data);
                    let now = Instant::now();
                    let pts_90k = match sess.last_pts_90k {
                        Some(prev) if f.pts_90k <= prev => prev.saturating_add(90),
                        _ => f.pts_90k,
                    };
                    if let (Some(prev_pts), Some(prev_at)) = (sess.last_pts_90k, sess.last_tx_at) {
                        let wall_dt = now.saturating_duration_since(prev_at);
                        tx_interval_ring.record(wall_dt);
                        let pts_dt_us = (pts_90k.saturating_sub(prev_pts) * 1000) / 90;
                        let wall_dt_us = wall_dt.as_micros().min(u64::MAX as u128) as u64;
                        pts_drift_ring.record(Duration::from_micros(pts_dt_us.abs_diff(wall_dt_us)));
                    }
                    sess.last_pts_90k = Some(pts_90k);
                    sess.last_tx_at = Some(now);
                    let wallclock = f.captured_at.min(now);
                    let fb = net_fb
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .filter(|x| x.at.elapsed() < Duration::from_secs(10));
                    let (pd_min_10ms, pd_max_10ms) = crate::p2p_pace::compute_playout_delay_10ms(
                        fb.and_then(|x| x.rtt_ms),
                        fb.and_then(|x| x.loss_pct),
                    );
                    if let Some(w) = sess.rtc.writer(mid) {
                        if let Err(e) = w
                            .playout_delay(
                                MediaTime::from_hundredths(pd_min_10ms),
                                MediaTime::from_hundredths(pd_max_10ms),
                            )
                            .write(pt, wallclock, MediaTime::from_90khz(pts_90k), payload)
                        {
                            if sess.last_write_err_log.elapsed() >= Duration::from_secs(5) {
                                let sup = sess.write_err_suppressed;
                                sess.write_err_suppressed = 0;
                                sess.last_write_err_log = Instant::now();
                                eprintln!("p2p: video write failed: {e} (suppressed={sup})");
                            } else {
                                sess.write_err_suppressed += 1;
                            }
                        }
                    }
                }
            }
            // Push remote OS cursor shape over DataChannel only when it changes.
            if let Some(id) = sess.dc_id {
                for msg in dc_msgs {
                    // Watch viewers must not receive host clipboard or
                    // file payloads, including ones queued before a
                    // mid-session switch to watch.
                    if !permission.allows_control()
                        && !dc_out_allowed_in_watch(&msg)
                    {
                        continue;
                    }
                    if let Some(mut ch) = sess.rtc.channel(id) {
                        let _ = ch.write(false, msg.as_bytes());
                    }
                }
                if last_cursor_poll.elapsed() >= Duration::from_millis(40) {
                    last_cursor_poll = Instant::now();
                    let shape = crate::cursor::current_cursor_shape();
                    if shape != last_cursor_shape {
                        last_cursor_shape = shape;
                        if let Some(mut ch) = sess.rtc.channel(id) {
                            let msg = serde_json::json!({"type":"cursor","shape":shape}).to_string();
                            let _ = ch.write(false, msg.as_bytes());
                        }
                    }
                }
                // Sync host Unicode text or image clipboard changes to browser (~400ms poll, 1 syscall when idle).
                if last_clip_poll.elapsed() >= Duration::from_millis(400) {
                    last_clip_poll = Instant::now();
                    if !permission.allows_control() {
                        // Keep the baseline current so switching back
                        // to control does not replay watch-era copies.
                        last_clip_seq = crate::clipboard::sequence_number();
                    }
                    let seq = crate::clipboard::sequence_number();
                    if seq != last_clip_seq {
                        last_clip_seq = seq;
                        if let Some(text) = crate::clipboard::get_text() {
                            if text != last_clip_text {
                                last_clip_text = text.clone();
                                if let Some(mut ch) = sess.rtc.channel(id) {
                                    let msg = serde_json::json!({"type":"clipboard","text":text}).to_string();
                                    let _ = ch.write(false, msg.as_bytes());
                                }
                            }
                        } else if let Some(bmp) = crate::clipboard::get_image_bmp() {
                            let hval = crate::sample_frame_hash(&bmp);
                            if hval != last_clip_img_hash {
                                last_clip_img_hash = hval;
                                let img_id = out_img_id;
                                out_img_id = out_img_id.wrapping_add(1).max(1);
                                if sess.split {
                                    if bmp.len() <= bulk::IMAGE_LIMIT && sess.image_out.is_empty() {
                                        sess.image_out.push_back(Packet::text(serde_json::json!({
                                            "type":"clip_img_start","id":img_id,"total":bmp.len()
                                        }).to_string(), true));
                                        sess.image_out.extend(bmp.chunks(bulk::CHUNK)
                                            .map(|part| Packet::chunk(bulk::IMAGE, img_id, part)));
                                        sess.image_out.push_back(Packet::text(serde_json::json!({
                                            "type":"clip_img_end","id":img_id
                                        }).to_string(), true));
                                    } else if !sess.image_out.is_empty() {
                                        // Reconsider the latest clipboard after the current image drains.
                                        last_clip_seq = last_clip_seq.wrapping_sub(1);
                                        last_clip_img_hash = 0;
                                    }
                                } else if let Some(mut ch) = sess.rtc.channel(id) {
                                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bmp);
                                    let start = serde_json::json!({"type":"clip_img_start","id":img_id,"total":b64.len()}).to_string();
                                    let _ = ch.write(false, start.as_bytes());
                                    for chunk in b64.as_bytes().chunks(24 * 1024) {
                                        let msg = serde_json::json!({"type":"clip_img_chunk","id":img_id,
                                            "data":std::str::from_utf8(chunk).unwrap_or("")}).to_string();
                                        let _ = ch.write(false, msg.as_bytes());
                                    }
                                    let end = serde_json::json!({"type":"clip_img_end","id":img_id}).to_string();
                                    let _ = ch.write(false, end.as_bytes());
                                }
                            }
                        }
                    }
                }
            }
        }

        if sess.connected {
            for _ in 0..8 {
                let mut progressed = false;
                if sess.file_pending.is_none() { sess.file_pending = sess.file_out.try_recv().ok(); }
                if !permission.allows_control() {
                    // Queued before a switch to watch: host file/image
                    // payloads must not reach a watch viewer.
                    sess.file_pending = None;
                    sess.image_out.clear();
                    while sess.file_out.try_recv().is_ok() {}
                }
                if let Some(packet) = sess.file_pending.as_ref() {
                    if send_bulk_packet(&mut sess.rtc, sess.dc_id, sess.bulk_id, packet) {
                        sess.file_pending = None;
                        progressed = true;
                    }
                }
                if let Some(packet) = sess.image_out.front() {
                    if send_bulk_packet(&mut sess.rtc, sess.dc_id, sess.bulk_id, packet) {
                        sess.image_out.pop_front();
                        progressed = true;
                    }
                }
                if !progressed { break; }
            }
        }

        // Poll str0m outputs until Timeout.
        let mut drop_session = false;
        let deadline = loop {
            if drop_session { break Instant::now(); }
            match sess.rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(tx)) => {
                    if sess.bwe_enabled {
                        // When str0m BWE/LeakyBucketPacer is explicitly enabled
                        // via OMNI_P2P_BWE=1, send directly so TxPacer never
                        // double-paces or poisons TWCC local_send_time.
                        let _ = sess.socket.send_to(&tx.contents, tx.destination);
                    } else {
                        let now = Instant::now();
                        sess.tx_pacer.push(tx.contents.to_vec(), tx.destination, now);
                        sess.tx_pacer.drain(now, &sess.socket, &mut tx_pace_ring);
                    }
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(state) => {
                        let name = match state {
                            IceConnectionState::New => "new",
                            IceConnectionState::Checking => "checking",
                            IceConnectionState::Connected => {
                                if !sess.connected {
                                    sess.connected = true;
                                    sess.awaiting_keyframe = true;
                                    conn_flag.store(true, Ordering::Relaxed);
                                    kf_flag.store(true, Ordering::Relaxed);
                                    urgent_kf_flag.store(true, Ordering::Relaxed);
                                }
                                "connected"
                            }
                            IceConnectionState::Completed => {
                                if !sess.connected {
                                    sess.connected = true;
                                    sess.awaiting_keyframe = true;
                                    conn_flag.store(true, Ordering::Relaxed);
                                    kf_flag.store(true, Ordering::Relaxed);
                                    urgent_kf_flag.store(true, Ordering::Relaxed);
                                }
                                "completed"
                            }
                            IceConnectionState::Disconnected => {
                                sess.connected = false;
                                conn_flag.store(false, Ordering::Relaxed);
                                let _ = sess.upload.try_send(FileJob::CancelAll);
                                wake.set_target(None);
                                if let Ok(mut g) = bwe_stats.lock() { *g = None; }
                                if let Ok(mut g) = pacer_stats.lock() { *g = None; }
                                if let Ok(mut g) = net_fb.lock() { *g = None; }
                                drop_session = true;
                                "disconnected"
                            }
                        };
                        emit(serde_json::json!({
                            "event": "p2p",
                            "state": name,
                        }));
                    }
                    Event::EgressBitrateEstimate(kind) => {
                        let (estimated_bps, source, can_probe) = match kind {
                            BweKind::Twcc { estimate, can_probe } => (estimate.as_u64(), "twcc", can_probe),
                            BweKind::Remb { estimate, .. } => (estimate.as_u64(), "remb", false),
                            _ => (0, "unknown", false),
                        };
                        if estimated_bps > 0 {
                            let fb = net_fb
                                .lock()
                                .ok()
                                .and_then(|g| *g)
                                .filter(|f| f.at.elapsed() < Duration::from_secs(10));
                            let paced = crate::p2p_pace::AdaptivePacerParams::compute(
                                Some(estimated_bps),
                                sess.target_bitrate_kbps,
                                fb.and_then(|f| f.rtt_ms),
                                fb.and_then(|f| f.loss_pct),
                            );
                            sess.tx_pacer.update_params(paced);
                            if let Ok(mut g) = bwe_stats.lock() {
                                *g = Some(BweSnapshot {
                                    estimated_bps,
                                    source,
                                    can_probe,
                                    pacer_bps: paced.bps(),
                                    pacer_burst_bytes: paced.max_burst_bytes,
                                });
                            }
                        }
                    }
                    Event::KeyframeRequest(_) => {
                        kf_flag.store(true, Ordering::Relaxed);
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            let target_pidc = h264_state.profile_idc();
                            let picked = sess.rtc.writer(m.mid).and_then(|w| {
                                select_h264_pt(w.payload_params(), target_pidc)
                            });
                            sess.video_mid = Some(m.mid);
                            sess.h264_pt = picked.map(|(pt, _, _, _)| pt);
                            sess.h264_profile_idc = target_pidc;
                            eprintln!(
                                "p2p: video mid={:?} h264_pt={:?} plid={:06x?} pm={:?} rtx={:?}",
                                m.mid,
                                picked.map(|x| x.0),
                                picked.and_then(|x| x.1),
                                picked.and_then(|x| x.2),
                                picked.and_then(|x| x.3),
                            );
                        }
                    }
                    Event::ChannelOpen(id, label) => {
                        let Some(config) = sess.rtc.channel(id).and_then(|ch| ch.config().cloned()) else {
                            continue;
                        };
                        let reliable = config.ordered && config.reliability == Reliability::Reliable;
                        let loss_tolerant = !config.ordered
                            && config.reliability == (Reliability::MaxRetransmits { retransmits: 0 });
                        match label.as_str() {
                            "input" if reliable && sess.dc_id.is_none() => {
                                sess.dc_id = Some(id);
                                dco_flag.store(true, Ordering::Relaxed);
                                if let Some(mut ch) = sess.rtc.channel(id) {
                                    if sess.split_supported {
                                        let _ = ch.write(false, br#"{"type":"dc_caps","version":1}"#);
                                    }
                                    // Optional file capabilities; old
                                    // browsers ignore unknown messages.
                                    let caps = serde_json::json!({
                                        "type": "file_caps",
                                        "version": 1,
                                        "cancel": true,
                                        "sha256": true,
                                    }).to_string();
                                    let _ = ch.write(false, caps.as_bytes());
                                }
                            }
                            "motion-v1" if loss_tolerant && sess.motion_id.is_none() => sess.motion_id = Some(id),
                            "bulk-v1" if reliable && sess.bulk_id.is_none() => sess.bulk_id = Some(id),
                            _ => {}
                        }
                        eprintln!("p2p: datachannel open id={id:?} label={label}");
                    }
                    Event::ChannelClose(id) => {
                        if Some(id) == sess.dc_id {
                            let _ = sess.upload.try_send(FileJob::CancelAll);
                            drop_session = true;
                        } else if Some(id) == sess.motion_id || Some(id) == sess.bulk_id {
                            if Some(id) == sess.motion_id { sess.motion_id = None; }
                            if Some(id) == sess.bulk_id {
                                sess.bulk_id = None;
                                sess.image_out.clear();
                                sess.image = None;
                                let _ = sess.upload.try_send(FileJob::CancelAll);
                            }
                            sess.split = false;
                        }
                    }
                    Event::ChannelData(cd) => {
                        let control = Some(cd.id) == sess.dc_id;
                        let split = sess.split && Some(cd.id) == sess.bulk_id;
                        let motion = sess.split && Some(cd.id) == sess.motion_id;
                        if cd.binary {
                            // Bulk payloads are host-mutating (file upload /
                            // clipboard image): watch viewers may not send.
                            if split && permission.allows_control() {
                                match bulk::decode(&cd.data) {
                                    Some((bulk::UP, id, data)) => {
                                        if sess.upload.try_send(FileJob::UpBytes { id, data: data.to_vec() }).is_err() {
                                            eprintln!("p2p: upload worker saturated; closing peer without acknowledging partial file");
                                            drop_session = true;
                                        }
                                    }
                                    Some((bulk::IMAGE, id, data)) => append_image(&mut sess.image, id, data),
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        if !(control || split || motion) { continue; }
                        // Motion never enters the reliable control dispatch. Bulk accepts only
                        // transfer frames; no arbitrary key/action/config from auxiliary channels.
                        let action = parse_dc_message(&cd.data);
                        if motion {
                            if permission.allows_control() {
                            if let DcAction::Motion(seq, event) = action {
                                if matches!(event.kind.as_str(), "move" | "wheel") &&
                                   bulk::advance(&mut sess.last_motion, seq) {
                                    let _ = input_tx.send(vec![event]);
                                }
                            }
                            }
                            continue;
                        }
                        if split && !matches!(
                            &action,
                            DcAction::ClipImgStart { .. } | DcAction::ClipImgEnd { .. } |
                            DcAction::FileList(_) | DcAction::FileUpStart { .. } |
                            DcAction::FileUpEnd { .. } | DcAction::FileUpCancel { .. } |
                            DcAction::FileDownReq { .. }
                        ) {
                            continue;
                        }
                        // Server-side watch enforcement (task 7): a tampered
                        // frontend cannot bypass it on any channel. Input
                        // safety releases still pass, filtered; every other
                        // mutating message is dropped here.
                        if !permission.allows_control() && !action.allowed_in_watch() {
                            match action {
                                DcAction::Input(events)
                                | DcAction::OrderedInput(events, _) => {
                                    let releases =
                                        filter_input_events(events, Mode::Watch);
                                    if !releases.is_empty() {
                                        let _ = input_tx.send(releases);
                                    }
                                }
                                other => {
                                    if last_denied_log.elapsed()
                                        >= Duration::from_secs(5)
                                    {
                                        last_denied_log = Instant::now();
                                        eprintln!(
                                            "p2p: denied {} in watch mode",
                                            other.kind_name());
                                    }
                                }
                            }
                            continue;
                        }
                        match action {
                            DcAction::Ready(1) if control && sess.split_supported
                                && sess.motion_id.is_some() && sess.bulk_id.is_some() => {
                                if let Some(mut ch) = sess.rtc.channel(cd.id) {
                                    if matches!(ch.write(false, br#"{"type":"dc_ready","version":1}"#), Ok(true)) {
                                        sess.split = true;
                                        eprintln!("p2p: DataChannel split v1 active");
                                    }
                                }
                            }
                            DcAction::OrderedInput(events, seq) if control => {
                                if sess.split { bulk::advance(&mut sess.last_motion, seq); }
                                let events =
                                    filter_input_events(events, permission.mode());
                                if !events.is_empty() {
                                    let _ = input_tx.send(events);
                                }
                            }
                            DcAction::Input(events) => {
                                let events =
                                    filter_input_events(events, permission.mode());
                                if !events.is_empty() {
                                    let _ = input_tx.send(events);
                                }
                            }
                            DcAction::Ping(t) => {
                                if let Some(id) = sess.dc_id.or(Some(cd.id)) {
                                    if let Some(mut ch) = sess.rtc.channel(id) {
                                        let pong = serde_json::json!({"type":"pong","t":t}).to_string();
                                        let _ = ch.write(false, pong.as_bytes());
                                    }
                                }
                            }
                            DcAction::NetFeedback { rtt_ms, loss_pct } => {
                                if rtt_ms.is_some() || loss_pct.is_some() {
                                    if let Ok(mut g) = net_fb.lock() {
                                        *g = Some(NetFeedback {
                                            rtt_ms,
                                            loss_pct,
                                            at: Instant::now(),
                                        });
                                    }
                                    if !sess.bwe_enabled {
                                        let paced = crate::p2p_pace::AdaptivePacerParams::compute(
                                            None,
                                            sess.target_bitrate_kbps,
                                            rtt_ms,
                                            loss_pct,
                                        );
                                        sess.tx_pacer.update_params(paced);
                                        let (_, pd_max_10ms) =
                                            crate::p2p_pace::compute_playout_delay_10ms(rtt_ms, loss_pct);
                                        if let Ok(mut g) = pacer_stats.lock() {
                                            *g = Some(PacerSnapshot {
                                                mode: "tx_pacer",
                                                pacer_bps: paced.bps(),
                                                pacer_burst_bytes: paced.max_burst_bytes,
                                                playout_max_ms: (pd_max_10ms * 10) as u32,
                                            });
                                        }
                                    }
                                }
                            }
                            DcAction::ForceIdr => {
                                kf_flag.store(true, Ordering::Relaxed);
                            }
                            DcAction::Config {
                                bitrate_kbps,
                                fps,
                                auto_qos,
                                max_width,
                                power_save,
                            } => {
                                let _ = ctrl_tx.send(P2pControl::Config {
                                    bitrate_kbps,
                                    fps,
                                    auto_qos,
                                    max_width,
                                    power_save,
                                });
                            }
                            DcAction::Privacy(enabled) => {
                                let _ = ctrl_tx.send(P2pControl::Privacy { enabled });
                            }
                            DcAction::Audio(enabled) => {
                                let _ = ctrl_tx.send(P2pControl::Audio { enabled });
                            }
                            DcAction::Clipboard(text) => {
                                if crate::clipboard::set_text(&text) {
                                    last_clip_seq = crate::clipboard::sequence_number();
                                    last_clip_text = text;
                                }
                            }
                            DcAction::ClipImgStart { id, total } => {
                                let limit = if split { bulk::IMAGE_LIMIT } else { 12 * 1024 * 1024 };
                                let target = if split { &mut sess.image } else { &mut sess.legacy_image };
                                *target = (total > 0 && total <= limit)
                                    .then(|| (id, total, Vec::with_capacity(total.min(4 * 1024 * 1024))));
                            }
                            DcAction::ClipImgChunk { id, data } => append_image(&mut sess.legacy_image, id, data.as_bytes()),
                            DcAction::ClipImgEnd { id } => {
                                let target = if split { &mut sess.image } else { &mut sess.legacy_image };
                                if target.as_ref().is_some_and(|(active, _, _)| *active == id) {
                                    let (_, total, payload) = target.take().unwrap();
                                    if payload.len() != total { continue; }
                                    let bytes = if split { Ok(payload) } else {
                                        base64::engine::general_purpose::STANDARD.decode(&payload)
                                    };
                                    if let Ok(bytes) = bytes {
                                        if crate::clipboard::set_image_dib(&bytes) {
                                            last_clip_seq = crate::clipboard::sequence_number();
                                            last_clip_img_hash = crate::sample_frame_hash(&bytes);
                                        }
                                    }
                                }
                            }
                            DcAction::Monitor(index) => {
                                let _ = ctrl_tx.send(P2pControl::Monitor { index });
                            }
                            DcAction::Action(name) => {
                                let _ = ctrl_tx.send(P2pControl::Action { name });
                            }
                            DcAction::ModifierMap { meta, alt, control } => {
                                let _ = ctrl_tx.send(P2pControl::ModifierMap { meta, alt, control });
                            }
                            // File IO is dispatched to a worker thread: on macOS
                            // it can block behind a TCC prompt and must never
                            // stall video/DataChannel on this thread.
                            DcAction::FileList(dir) => {
                                if sess.download.try_send(FileJob::List(dir, split)).is_err() {
                                    eprintln!("p2p: file request queue full");
                                }
                            }
                            DcAction::FileUpStart { id, name, size, sha256 } => {
                                drop_session |= sess.upload.try_send(FileJob::UpStart { id, name, size, sha256, split }).is_err();
                            }
                            DcAction::FileUpChunk { id, data } => {
                                drop_session |= sess.upload.try_send(FileJob::UpText { id, data }).is_err();
                            }
                            DcAction::FileUpEnd { id } => {
                                drop_session |= sess.upload.try_send(FileJob::UpEnd { id, split }).is_err();
                            }
                            DcAction::FileUpCancel { id } => {
                                let _ = sess.upload.try_send(FileJob::UpCancel { id });
                            }
                            DcAction::FileDownReq { dir, name } => {
                                if sess.download.try_send(FileJob::Down { dir, name, split }).is_err() {
                                    eprintln!("p2p: file request queue full");
                                }
                            }
                            _ => {}
                        }
                    },
                    _ => {}
                },
                Err(e) => {
                    eprintln!("p2p: poll_output error: {e}");
                    let _ = sess.upload.try_send(FileJob::CancelAll);
                    drop_session = true;
                    break Instant::now();
                }
            }
        };

        if drop_session {
            conn_flag.store(false, Ordering::Relaxed);
            wake.set_target(None);
            session = None;
            continue;
        }

        let now = Instant::now();
        if !sess.bwe_enabled {
            sess.tx_pacer.drain(now, &sess.socket, &mut tx_pace_ring);
        }
        let mut wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(15));
        if !sess.bwe_enabled {
            if let Some(pace_wait) = sess.tx_pacer.next_delay(now) {
                wait = wait.min(pace_wait);
            }
        }
        if wait.is_zero() {
            let _ = sess.rtc.handle_input(Input::Timeout(now));
            continue;
        }
        // Never pass sub-millisecond timeouts into `SO_RCVTIMEO`: on Windows
        // Winsock rounds sub-ms to 1ms (15.6ms without 1ms timer, 1-2ms with),
        // turning 200us pacing refills into severe packet-spread latency.
        if wait < Duration::from_millis(1) {
            let until = now + wait;
            let mut got_net = false;
            let _ = sess.socket.set_nonblocking(true);
            while Instant::now() < until {
                match sess.socket.recv_from(&mut buf) {
                    Ok((n, source)) => {
                        if n == 1 && sess.wake_from == Some(source) {
                            break;
                        }
                        got_net = true;
                        if let Ok(contents) = (&buf[..n]).try_into() {
                            let _ = sess.rtc.handle_input(Input::Receive(
                                Instant::now(),
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination: sess.local_addr,
                                    contents,
                                },
                            ));
                        }
                        break;
                    }
                    Err(_) => {
                        if wake.seq() != work_seq {
                            break;
                        }
                        std::hint::spin_loop();
                    }
                }
            }
            let _ = sess.socket.set_nonblocking(false);
            let t_after = Instant::now();
            if !sess.bwe_enabled && sess.tx_pacer.has_pending() {
                sess.tx_pacer.drain(t_after, &sess.socket, &mut tx_pace_ring);
            }
            if !got_net {
                let _ = sess.rtc.handle_input(Input::Timeout(t_after));
            }
            continue;
        }

        if !wake.arm_if_unchanged(work_seq) {
            // New frame or DC message arrived while polling; handle immediately.
            let _ = sess.rtc.handle_input(Input::Timeout(Instant::now()));
            continue;
        }
        let _ = sess.socket.set_read_timeout(Some(wait));
        let mut received_any = false;
        let mut woken = false;
        let mut fatal = false;
        // Drain RTC output between receive bursts. A full DTLS receive queue
        // otherwise disconnects the peer during a fast bulk upload.
        for _ in 0..8 {
            match sess.socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    if n == 1 && sess.wake_from == Some(source) {
                        woken = true;
                        break;
                    }
                    received_any = true;
                    if let Ok(contents) = (&buf[..n]).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: sess.local_addr,
                                contents,
                            },
                        );
                        if let Err(e) = sess.rtc.handle_input(input) {
                            eprintln!("p2p: handle_input error: {e}");
                            fatal = true;
                            break;
                        }
                    }
                    // Drain any additional queued packets without blocking.
                    let _ = sess.socket.set_nonblocking(true);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                Err(_) => break,
            }
        }
        wake.disarm();
        if received_any {
            let _ = sess.socket.set_nonblocking(false);
        }
        if !sess.bwe_enabled && sess.tx_pacer.has_pending() {
            sess.tx_pacer.drain(Instant::now(), &sess.socket, &mut tx_pace_ring);
        }
        if fatal {
            conn_flag.store(false, Ordering::Relaxed);
            wake.set_target(None);
            let _ = sess.upload.try_send(FileJob::CancelAll);
            session = None;
            continue;
        }
        if !received_any && !woken {
            if let Err(e) = sess.rtc.handle_input(Input::Timeout(Instant::now())) {
                eprintln!("p2p: handle_input error: {e}");
                conn_flag.store(false, Ordering::Relaxed);
                wake.set_target(None);
                let _ = sess.upload.try_send(FileJob::CancelAll);
                session = None;
            }
        }
    }
}

fn create_session(
    offer_sdp: &str,
    desired_kbps: u64,
    wake: &WakeSignal,
) -> anyhow::Result<(Session, String)> {
    let offer = SdpOffer::from_sdp_string(offer_sdp)
        .map_err(|e| anyhow::anyhow!("bad SDP offer: {e}"))?;

    let socket = UdpSocket::bind("0.0.0.0:0")?;
    let port = socket.local_addr()?.port();
    let local_ips = enumerate_local_ipv4s();
    let primary_ip = select_local_ipv4()
        .or_else(|| local_ips.first().copied())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let local_addr = SocketAddr::new(primary_ip, port);

    let wake_from = match UdpSocket::bind("127.0.0.1:0") {
        Ok(ws) => {
            let _ = ws.set_nonblocking(true);
            let from = ws.local_addr().ok();
            let dst = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            wake.set_target(Some((ws, dst)));
            from
        }
        Err(_) => None,
    };

    let bwe_enabled = p2p_bwe_enabled();
    let mut cfg = configure_h264_codecs(RtcConfig::new())
        .set_extension(5, Extension::PlayoutDelay);
    if bwe_enabled {
        cfg = cfg.enable_bwe(Some(Bitrate::kbps(desired_kbps.max(4_000))));
    }
    let mut rtc = cfg.build(Instant::now());
    if bwe_enabled {
        rtc.bwe().set_bitrate(
            Bitrate::kbps(BWE_MIN_KBPS),
            Bitrate::kbps(desired_kbps.max(600)),
        );
    }
    eprintln!(
        "p2p: pacer_mode={} desired_kbps={desired_kbps} playout_delay_ext=on",
        if bwe_enabled { "str0m_bwe" } else { "tx_pacer" }
    );

    // Advertise primary + any additional LAN/VPN/Tailscale IPv4 host candidates.
    let mut added_ips = Vec::new();
    for ip in std::iter::once(primary_ip).chain(local_ips.into_iter()) {
        if added_ips.contains(&ip) {
            continue;
        }
        added_ips.push(ip);
        let addr = SocketAddr::new(ip, port);
        if let Ok(host) = Candidate::host(addr, "udp") {
            rtc.add_local_candidate(host);
        }
    }
    eprintln!("p2p: host candidates={added_ips:?} port={port}");
    if let Some(srflx) = discover_stun_srflx(&socket) {
        eprintln!("p2p: stun srflx={srflx} base={local_addr}");
        if let Ok(cand) = Candidate::server_reflexive(srflx, local_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
    } else {
        eprintln!("p2p: stun discovery failed; using host candidates only");
    }

    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| anyhow::anyhow!("accept_offer failed: {e}"))?;

    let (file_tx, file_out) = mpsc::sync_channel(8);
    let download = spawn_file_worker(file_tx.clone());
    let upload = spawn_file_worker(file_tx);
    Ok((
        Session {
            rtc,
            socket,
            local_addr,
            wake_from,
            bwe_enabled,
            video_mid: None,
            h264_pt: None,
            h264_profile_idc: None,
            awaiting_keyframe: true,
            last_pts_90k: None,
            last_tx_at: None,
            tx_pacer: TxPacer::new(Instant::now()),
            last_write_err_log: Instant::now() - Duration::from_secs(10),
            write_err_suppressed: 0,
            target_bitrate_kbps: Some(desired_kbps.max(600) as u32),
            dc_id: None,
            motion_id: None,
            bulk_id: None,
            split: false,
            split_supported: bulk::peer_supports_frames(offer_sdp),
            last_motion: None,
            image: None,
            legacy_image: None,
            image_out: VecDeque::new(),
            download,
            upload,
            file_out,
            file_pending: None,
            connected: false,
        },
        answer.to_sdp_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omni_p2p_file_test_{tag}_{}_{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn partial_count(dir: &PathBuf) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
                    .count()
            })
            .unwrap_or(0)
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    fn recv_json(
        rx: &mpsc::Receiver<Packet>,
        timeout: Duration,
    ) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match rx.recv_timeout(remaining) {
                Ok(pkt) => return Some(serde_json::from_slice(&pkt.bytes).unwrap()),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    #[test]
    fn file_worker_cancel_and_disconnect_clean_partials() {
        let dir = test_dir("cancel");
        let (out_tx, out_rx) = mpsc::sync_channel(32);
        let (tx, handle) =
            spawn_file_worker_with(out_tx, Duration::from_secs(5), Some(dir.clone()));
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"ab");

        tx.send(FileJob::UpStart {
            id: 1,
            name: "cancel.bin".into(),
            size: 4,
            sha256: None,
            split: false,
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpText {
            id: 1,
            data: b64.clone(),
        })
        .unwrap();
        tx.send(FileJob::UpCancel { id: 1 }).unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 0));
        assert!(!dir.join("cancel.bin").exists());

        // 模拟 ICE/DataChannel 断开：CancelAll 清理尚未完成的上传，不留下临时或最终文件。
        tx.send(FileJob::UpStart {
            id: 2,
            name: "disconnect.bin".into(),
            size: 4,
            sha256: None,
            split: false,
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpText {
            id: 2,
            data: b64,
        })
        .unwrap();
        tx.send(FileJob::CancelAll).unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 0));
        assert!(!dir.join("disconnect.bin").exists());

        drop(tx);
        handle.join().unwrap();
        let mut saw_done = false;
        while let Ok(pkt) = out_rx.try_recv() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&pkt.bytes) {
                saw_done |= v["type"] == "file_up_done";
            }
        }
        assert!(!saw_done);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_worker_timeout_cleans_partial_and_reports_error() {
        let dir = test_dir("timeout");
        let (out_tx, out_rx) = mpsc::sync_channel(32);
        let (tx, handle) =
            spawn_file_worker_with(out_tx, Duration::from_millis(120), Some(dir.clone()));
        tx.send(FileJob::UpStart {
            id: 7,
            name: "stalled.bin".into(),
            size: 4,
            sha256: None,
            split: false,
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        let msg = recv_json(&out_rx, Duration::from_secs(2)).expect("应收到超时回执");
        assert_eq!(msg["type"], "file_up_err");
        assert_eq!(msg["id"], 7);
        assert!(msg["error"].as_str().unwrap_or("").contains("超时"));
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 0));
        assert!(!dir.join("stalled.bin").exists());

        drop(tx);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_worker_startup_reclaims_expired_partial() {
        let dir = test_dir("startup_cleanup");
        let expired = dir.join(".omni-upload-expired.part");
        let file = std::fs::File::create(&expired).unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        file.set_modified(old_time).unwrap();
        drop(file);

        let (out_tx, _out_rx) = mpsc::sync_channel(8);
        let (tx, handle) =
            spawn_file_worker_with(out_tx, Duration::from_secs(1), Some(dir.clone()));
        assert!(wait_until(Duration::from_secs(2), || !expired.exists()));
        drop(tx);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_worker_chunk_failure_cleans_partial_and_reports_error() {
        let dir = test_dir("chunk_error");
        let (out_tx, out_rx) = mpsc::sync_channel(32);
        let (tx, handle) =
            spawn_file_worker_with(out_tx, Duration::from_secs(5), Some(dir.clone()));
        tx.send(FileJob::UpStart {
            id: 11,
            name: "broken.bin".into(),
            size: 4,
            sha256: None,
            split: false,
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpText {
            id: 11,
            data: "%%% not-base64 %%%".into(),
        })
        .unwrap();

        let msg = recv_json(&out_rx, Duration::from_secs(2)).expect("应收到分片失败回执");
        assert_eq!(msg["type"], "file_up_err");
        assert_eq!(msg["id"], 11);
        assert!(msg["error"]
            .as_str()
            .unwrap_or("")
            .contains("base64 解码失败"));
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 0));
        assert!(!dir.join("broken.bin").exists());

        drop(tx);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_worker_sender_disconnect_cleans_active_partial() {
        let dir = test_dir("sender_disconnect");
        let (out_tx, _out_rx) = mpsc::sync_channel(32);
        let (tx, handle) =
            spawn_file_worker_with(out_tx, Duration::from_secs(5), Some(dir.clone()));
        tx.send(FileJob::UpStart {
            id: 12,
            name: "dropped.bin".into(),
            size: 4,
            sha256: None,
            split: false,
        })
        .unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(b"ab");
        tx.send(FileJob::UpText {
            id: 12,
            data: payload,
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));

        // 模拟 P2P/worker 通道断开：接收端析构必须清理尚未完成的临时文件。
        drop(tx);
        handle.join().unwrap();
        assert_eq!(partial_count(&dir), 0);
        assert!(!dir.join("dropped.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_h264_pt_prefers_high_pm1_over_baseline_and_pm0() {
        use str0m::format::{CodecSpec, FormatParams};
        use str0m::media::Frequency;

        let mk = |pt: u8, rtx: Option<u8>, pm: u8, plid: u32| {
            PayloadParams::new(
                pt.into(),
                rtx.map(Into::into),
                CodecSpec {
                    codec: Codec::H264,
                    clock_rate: Frequency::NINETY_KHZ,
                    channels: None,
                    format: FormatParams {
                        level_asymmetry_allowed: Some(true),
                        packetization_mode: Some(pm),
                        profile_level_id: Some(plid),
                        ..Default::default()
                    },
                },
            )
        };
        // Exact codec list offered by Chrome (from 2026-12-24 dell SDP).
        let chrome_params = vec![
            mk(102, Some(103), 1, 0x42001f), // Baseline pm=1 (old bug picked this!)
            mk(104, Some(107), 0, 0x42001f), // Baseline pm=0
            mk(108, Some(109), 1, 0x42e01f), // Constrained Baseline pm=1
            mk(114, Some(115), 0, 0x42e01f), // Constrained Baseline pm=0
            mk(116, Some(117), 1, 0x4d001f), // Main pm=1
            mk(39, Some(40), 0, 0x4d001f),   // Main pm=0
            mk(118, Some(119), 1, 0x64001f), // High pm=1 (must be picked!)
        ];

        // Default / High SPS (0x64): must pick Pt(118) High pm=1 with RTX 119.
        let picked = select_h264_pt(chrome_params.iter(), None).unwrap();
        assert_eq!(picked.0, Pt::from(118));
        assert_eq!(picked.1, Some(0x64001f));
        assert_eq!(picked.2, Some(1));
        assert_eq!(picked.3, Some(Pt::from(119)));

        // Explicit Main SPS (0x4d): picks Pt(116) Main pm=1, never Pt(39) pm=0.
        let picked_main = select_h264_pt(chrome_params.iter(), Some(0x4d)).unwrap();
        assert_eq!(picked_main.0, Pt::from(116));
        assert_eq!(picked_main.2, Some(1));

        // When peer only offers Baseline + Main (no High), falls back to Main pm=1.
        let no_high = &chrome_params[..6];
        let picked_fallback = select_h264_pt(no_high.iter(), Some(0x64)).unwrap();
        assert_eq!(picked_fallback.0, Pt::from(116));
    }

    #[test]
    fn tx_pacer_caps_idr_burst_and_preserves_order() {
        let t0 = Instant::now();
        let mut pacer = TxPacer::new(t0);
        let dest: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // 150 RTP video packets * 1150 bytes = ~172 KB (typical AMF IDR).
        for seq in 0u16..150 {
            let mut pkt = vec![0u8; 1150];
            pkt[0] = 0x80; // RTP v2 (RFC 7983)
            pkt[1] = 118;  // H.264 video PT
            pkt[2..4].copy_from_slice(&seq.to_be_bytes());
            pacer.push(pkt, dest, t0);
        }

        let mut sent_seqs = Vec::new();
        let mut first_burst_bytes = 0usize;
        let mut pace_waits = Vec::new();
        pacer.drain_with(t0, |pkt, _, wait| {
            first_burst_bytes += pkt.len();
            sent_seqs.push(u16::from_be_bytes([pkt[2], pkt[3]]));
            if let Some(w) = wait {
                pace_waits.push(w);
            }
        });
        assert!(
            first_burst_bytes <= TxPacer::MAX_BURST_BYTES,
            "first burst {first_burst_bytes} must stay <= {}",
            TxPacer::MAX_BURST_BYTES
        );
        assert!(pacer.has_pending(), "172 KB IDR should pace across multiple intervals");
        // Verify next_delay uses sub-ms granularity (< 1ms at 40 Mbps = 5000 B/ms)
        // instead of forcing a >= 1ms Winsock SO_RCVTIMEO sleep.
        let delay = pacer.next_delay(t0).expect("pending packet delay");
        assert!(
            delay < Duration::from_millis(1),
            "next_delay at 40 Mbps must be sub-ms, got {delay:?}"
        );

        // Advance time in 4ms ticks until drained; verify strict FIFO ordering.
        let mut now = t0;
        for _ in 0..40 {
            now += Duration::from_millis(4);
            pacer.drain_with(now, |pkt, _, wait| {
                sent_seqs.push(u16::from_be_bytes([pkt[2], pkt[3]]));
                if let Some(w) = wait {
                    pace_waits.push(w);
                }
            });
            if !pacer.has_pending() {
                break;
            }
        }
        assert!(!pacer.has_pending());
        assert_eq!(sent_seqs, (0u16..150).collect::<Vec<_>>());
        assert_eq!(pace_waits.len(), 150);
    }

    #[test]
    fn wake_signal_unblocks_udp_recv_immediately() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_port = rx_sock.local_addr().unwrap().port();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx_sock.set_nonblocking(true).unwrap();
        let wake_from = tx_sock.local_addr().unwrap();

        let wake = Arc::new(WakeSignal::new());
        wake.set_target(Some((
            tx_sock,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rx_port),
        )));
        let seq = wake.seq();
        assert!(wake.arm_if_unchanged(seq));

        let wake_c = Arc::clone(&wake);
        let notifier = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            wake_c.notify();
        });

        rx_sock
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 16];
        let t0 = Instant::now();
        let (n, src) = rx_sock.recv_from(&mut buf).expect("should wake via loopback");
        let elapsed = t0.elapsed();
        wake.disarm();
        let _ = notifier.join();

        assert_eq!(n, 1);
        assert_eq!(src, wake_from);
        assert!(
            elapsed < Duration::from_millis(200),
            "wake took too long: {elapsed:?}"
        );
    }

    #[test]
    fn str0m_playout_delay_extension_negotiates_and_delivers_frames() {
        use str0m::media::Direction;

        from_feature_flags().install_process_default();
        let mut now = Instant::now();
        let a_addr: SocketAddr = "127.0.0.1:41101".parse().unwrap();
        let b_addr: SocketAddr = "127.0.0.1:41102".parse().unwrap();

        // Chrome-like receiver offering playout-delay on extmap 5.
        let mut rx_cfg = RtcConfig::new()
            .clear_codecs()
            .set_extension(5, Extension::PlayoutDelay);
        rx_cfg
            .codec_config()
            .add_h264(118.into(), Some(119.into()), true, 0x64001f);
        let mut rx = rx_cfg.build(now);
        rx.add_local_candidate(Candidate::host(b_addr, "udp").unwrap());
        let mut ch = rx.sdp_api();
        let _ = ch.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = ch.apply().unwrap();

        // Sender uses our exact production RtcConfig (NullPacer default + PlayoutDelay ext 5).
        let mut tx = configure_h264_codecs(RtcConfig::new())
            .set_extension(5, Extension::PlayoutDelay)
            .build(now);
        tx.add_local_candidate(Candidate::host(a_addr, "udp").unwrap());
        let answer = tx.sdp_api().accept_offer(offer).unwrap();
        let answer_sdp = answer.to_sdp_string();
        assert!(
            answer_sdp.contains("playout-delay"),
            "answer SDP must reciprocate playout-delay extension"
        );
        rx.sdp_api().accept_answer(pending, answer).unwrap();

        let mut tx_mid = None;
        let mut tx_pt = None;
        let mut tx_connected = false;
        let mut rx_count = 0usize;

        for _ in 0..80 {
            for (src_is_tx, src_addr, dst_addr) in [(true, a_addr, b_addr), (false, b_addr, a_addr)] {
                let mut outgoing = Vec::new();
                loop {
                    let out = if src_is_tx { tx.poll_output() } else { rx.poll_output() }.unwrap();
                    match out {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => outgoing.push(t.contents),
                        Output::Event(ev) => {
                            if src_is_tx {
                                match ev {
                                    Event::IceConnectionStateChange(
                                        IceConnectionState::Connected | IceConnectionState::Completed,
                                    ) => tx_connected = true,
                                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                                        tx_mid = Some(m.mid);
                                        tx_pt = tx
                                            .writer(m.mid)
                                            .and_then(|w| select_h264_pt(w.payload_params(), Some(0x64)))
                                            .map(|x| x.0);
                                    }
                                    _ => {}
                                }
                            } else if let Event::MediaData(_) = ev {
                                rx_count += 1;
                            }
                        }
                    }
                }
                for bytes in outgoing {
                    let recv = Input::Receive(
                        now,
                        Receive {
                            proto: Protocol::Udp,
                            source: src_addr,
                            destination: dst_addr,
                            contents: (&bytes[..]).try_into().unwrap(),
                        },
                    );
                    if src_is_tx {
                        let _ = rx.handle_input(recv);
                    } else {
                        let _ = tx.handle_input(recv);
                    }
                }
            }
            if tx_connected && tx_mid.is_some() && tx_pt.is_some() {
                break;
            }
            now += Duration::from_millis(10);
            let _ = tx.handle_input(Input::Timeout(now));
            let _ = rx.handle_input(Input::Timeout(now));
        }
        assert!(tx_connected);

        let idr = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1f,
            0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
        ];
        tx.writer(tx_mid.unwrap())
            .unwrap()
            .playout_delay(MediaTime::from_hundredths(0), MediaTime::from_hundredths(0))
            .write(tx_pt.unwrap(), now, MediaTime::from_90khz(3000), idr)
            .unwrap();

        for _ in 0..8 {
            now += Duration::from_millis(5);
            let _ = tx.handle_input(Input::Timeout(now));
            let mut pkts = Vec::new();
            while let Ok(out) = tx.poll_output() {
                match out {
                    Output::Timeout(_) => break,
                    Output::Transmit(t) => pkts.push(t.contents),
                    Output::Event(_) => {}
                }
            }
            for bytes in pkts {
                let _ = rx.handle_input(Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: a_addr,
                        destination: b_addr,
                        contents: (&bytes[..]).try_into().unwrap(),
                    },
                ));
            }
            let _ = rx.handle_input(Input::Timeout(now));
            while let Ok(out) = rx.poll_output() {
                match out {
                    Output::Timeout(_) => break,
                    Output::Transmit(_) => {}
                    Output::Event(Event::MediaData(_)) => rx_count += 1,
                    Output::Event(_) => {}
                }
            }
        }
        assert_eq!(rx_count, 1, "frame with playout_delay(0,0) must arrive cleanly");
    }

    /// Drive two in-memory str0m Rtc endpoints (sender <-> receiver) until
    /// connected and exchange video frames, verifying Chrome-style H.264 SDP
    /// negotiation (High `64001f` pm=1), late-join SPS/PPS injection, and
    /// clean depacketization at the receiver.
    #[test]
    fn str0m_p2p_loopback_late_join_injects_sps_pps_and_selects_high_pt() {
        use str0m::media::Direction;

        from_feature_flags().install_process_default();
        let mut now = Instant::now();
        let a_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let b_addr: SocketAddr = "127.0.0.1:41002".parse().unwrap();

        // Receiver simulates Chrome's multi-profile H.264 offer (Baseline 102,
        // Constrained Baseline 108, Main 116, High 118, plus pm=0 variants).
        let mut rx_cfg = RtcConfig::new().clear_codecs();
        {
            let cc = rx_cfg.codec_config();
            cc.add_h264(102.into(), Some(103.into()), true, 0x42001f);
            cc.add_h264(104.into(), Some(107.into()), false, 0x42001f);
            cc.add_h264(108.into(), Some(109.into()), true, 0x42e01f);
            cc.add_h264(116.into(), Some(117.into()), true, 0x4d001f);
            cc.add_h264(118.into(), Some(119.into()), true, 0x64001f);
        }
        let mut rx = rx_cfg.build(now);
        rx.add_local_candidate(Candidate::host(b_addr, "udp").unwrap());
        let mut change = rx.sdp_api();
        let _rx_mid = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().unwrap();

        // Sender uses our exact production codec config.
        let mut tx = configure_h264_codecs(RtcConfig::new()).build(now);
        tx.add_local_candidate(Candidate::host(a_addr, "udp").unwrap());
        let answer = tx.sdp_api().accept_offer(offer).unwrap();
        rx.sdp_api().accept_answer(pending, answer).unwrap();

        let mut tx_mid = None;
        let mut tx_pt = None;
        let mut tx_connected = false;
        let mut rx_frames: Vec<(bool, Vec<u8>)> = Vec::new();
        let mut h264_state = H264StreamState::default();

        // Encoder frame #0 happened BEFORE P2P connected (discarded on wire,
        // but sniffed by H264StreamState!).
        let pre_connect_frame0 = [
            0, 0, 0, 1, 0x09, 0x10,
            0, 0, 0, 1, 0x67, 0x64, 0x04, 0x32, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2,
            0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
        ];
        h264_state.observe(&pre_connect_frame0);
        assert_eq!(h264_state.profile_idc(), Some(0x64));

        // Handshake ICE + DTLS in-memory.
        for _ in 0..80 {
            for (src_is_tx, src_addr, dst_addr) in [(true, a_addr, b_addr), (false, b_addr, a_addr)] {
                let mut outgoing = Vec::new();
                loop {
                    let out = if src_is_tx { tx.poll_output() } else { rx.poll_output() }.unwrap();
                    match out {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => outgoing.push(t.contents),
                        Output::Event(ev) => {
                            if src_is_tx {
                                match ev {
                                    Event::IceConnectionStateChange(
                                        IceConnectionState::Connected | IceConnectionState::Completed,
                                    ) => tx_connected = true,
                                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                                        tx_mid = Some(m.mid);
                                        let picked = tx.writer(m.mid).and_then(|w| {
                                            select_h264_pt(w.payload_params(), h264_state.profile_idc())
                                        });
                                        tx_pt = picked.map(|x| x.0);
                                    }
                                    _ => {}
                                }
                            } else if let Event::MediaData(md) = ev {
                                let is_kf = crate::rtsp::split_nals(&md.data)
                                    .iter()
                                    .any(|n| !n.is_empty() && (n[0] & 0x1f) == 5);
                                rx_frames.push((is_kf, md.data.to_vec()));
                            }
                        }
                    }
                }
                for bytes in outgoing {
                    let recv = Input::Receive(
                        now,
                        Receive {
                            proto: Protocol::Udp,
                            source: src_addr,
                            destination: dst_addr,
                            contents: (&bytes[..]).try_into().unwrap(),
                        },
                    );
                    if src_is_tx {
                        let _ = rx.handle_input(recv);
                    } else {
                        let _ = tx.handle_input(recv);
                    }
                }
            }
            if tx_connected && tx_mid.is_some() && tx_pt.is_some() {
                break;
            }
            now += Duration::from_millis(10);
            let _ = tx.handle_input(Input::Timeout(now));
            let _ = rx.handle_input(Input::Timeout(now));
        }

        assert!(tx_connected, "in-memory str0m loopback should connect");
        assert_eq!(
            tx_pt,
            Some(Pt::from(118)),
            "must negotiate Chrome High profile Pt(118) 64001f pm=1"
        );

        // Send: (1) orphan P-frame (must be gated), (2) bare AMF IDR [9, 5]
        // (must get cached SPS+PPS injected), (3) subsequent P-frame.
        let orphan_p = vec![0, 0, 0, 1, 0x09, 0x30, 0, 0, 0, 1, 0x41, 0x9a, 0x01];
        let mut bare_amf_idr = vec![0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x65, 0x88, 0x84];
        bare_amf_idr.extend(std::iter::repeat_n(0xab, 4000)); // > MTU to exercise FU-A + STAP-A
        let follow_p = vec![0, 0, 0, 1, 0x09, 0x30, 0, 0, 0, 1, 0x41, 0x9b, 0x02, 0x03];

        let mut awaiting_keyframe = true;
        let mid = tx_mid.unwrap();
        let pt = tx_pt.unwrap();
        for (idx, frame) in [orphan_p, bare_amf_idr, follow_p].into_iter().enumerate() {
            let (prepared, is_idr) = h264_state.prepare_frame(&frame);
            if awaiting_keyframe {
                if !is_idr {
                    continue;
                }
                awaiting_keyframe = false;
            }
            let wire = prepared.unwrap_or(frame);
            tx.writer(mid)
                .unwrap()
                .write(pt, now, MediaTime::from_90khz((idx as u64 + 1) * 3000), wire)
                .unwrap();
            for _ in 0..8 {
                now += Duration::from_millis(5);
                let _ = tx.handle_input(Input::Timeout(now));
                let mut pkts = Vec::new();
                while let Ok(out) = tx.poll_output() {
                    match out {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => pkts.push(t.contents),
                        Output::Event(_) => {}
                    }
                }
                for bytes in pkts {
                    let _ = rx.handle_input(Input::Receive(
                        now,
                        Receive {
                            proto: Protocol::Udp,
                            source: a_addr,
                            destination: b_addr,
                            contents: (&bytes[..]).try_into().unwrap(),
                        },
                    ));
                }
                let _ = rx.handle_input(Input::Timeout(now));
                while let Ok(out) = rx.poll_output() {
                    match out {
                        Output::Timeout(_) => break,
                        Output::Transmit(_) => {}
                        Output::Event(Event::MediaData(md)) => {
                            let is_kf = crate::rtsp::split_nals(&md.data)
                                .iter()
                                .any(|n| !n.is_empty() && (n[0] & 0x1f) == 5);
                            rx_frames.push((is_kf, md.data.to_vec()));
                        }
                        Output::Event(_) => {}
                    }
                }
            }
        }

        // Receiver must have received the IDR (with SPS+PPS) + follow-up P-frame,
        // and NOT the orphan P-frame.
        assert_eq!(rx_frames.len(), 2, "expected IDR + P-frame at receiver");
        assert!(rx_frames[0].0, "first received frame must be a keyframe");
        let first_nals: Vec<u8> = crate::rtsp::split_nals(&rx_frames[0].1)
            .into_iter()
            .filter(|n| !n.is_empty())
            .map(|n| n[0] & 0x1f)
            .collect();
        assert_eq!(
            first_nals,
            vec![7, 8, 5],
            "receiver depacketized IDR must contain inline SPS(7)+PPS(8)+IDR(5)"
        );
        assert!(!rx_frames[1].0, "second received frame must be P-frame");
    }

    /// Real hardware self-verification test (Windows lenovo only, `--ignored`):
    /// Captures live desktop via WGC, encodes via `hwram:h264_amf` 1920x1200,
    /// discards frame #0 (simulating late P2P connect), performs full str0m
    /// DTLS/SRTP WebRTC loopback with Chrome's SDP offer, exercises BOTH
    /// immediate-connect rebuilt IDR AND periodic frame #90 bare IDR injection,
    /// and writes the receiver-depacketized H.264 stream to `OMNI_LOOPBACK_H264`
    /// for independent `ffmpeg` decode + pixel verification.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn live_wgc_amf_str0m_loopback_decodable() {
        use crate::capture::make_hwram_encoder;
        use crate::scale::bgra_to_nv12_scaled;
        use crate::wgc::WgcCapturer;
        use scrap::codec::base_bitrate;
        use std::io::Write;
        use str0m::media::Direction;

        from_feature_flags().install_process_default();
        let cache = std::fs::read_to_string(r"C:\ProgramData\McpGatewayAgent\hwcodec-cache.json")
            .expect("read hwcodec-cache.json");
        scrap::hwcodec::HwCodecConfig::set(cache.trim().to_string());

        let mut wc = WgcCapturer::new_primary().expect("WgcCapturer::new_primary");
        let mut grabbed = None;
        for _ in 0..30 {
            if let Ok(Some((bgra, sw, sh, stride))) = wc.grab(Duration::from_millis(100)) {
                grabbed = Some((bgra.to_vec(), sw, sh, stride));
                break;
            }
        }
        let (mut bgra, sw, sh, stride) = grabbed.expect("WGC frame");
        let (enc_w, enc_h) = (1920usize, 1200usize);
        let base = base_bitrate(enc_w as u32, enc_h as u32).max(1);
        let ratio = 2500.0 / base as f32;
        let (mut enc, enc_name) = make_hwram_encoder(enc_w, enc_h, ratio).expect("hwram encoder");
        let yf = enc.yuvfmt();
        let ys = yf.stride.first().copied().unwrap_or(enc_w);
        let us = yf.stride.get(1).copied().unwrap_or(enc_w);
        let mut yuv = Vec::new();
        assert!(bgra_to_nv12_scaled(&bgra, stride, sw, sh, &mut yuv, enc_w, enc_h, ys, us, yf.u));

        let mut h264_state = H264StreamState::default();
        // Encode frames 0..5 BEFORE P2P connects (dropped on wire, sniffed by h264_state).
        for idx in 0..5i64 {
            let vf = enc
                .encode_to_message(scrap::EncodeInput::YUV(&yuv), idx * 33)
                .expect("pre-connect encode");
            for f in vf.h264s().frames.iter() {
                h264_state.observe(&f.data);
            }
        }
        assert_eq!(h264_state.profile_idc(), Some(0x64), "AMF must report High profile 0x64");

        // Establish real str0m P2P loopback with Chrome's exact SDP codec list.
        let mut now = Instant::now();
        let a_addr: SocketAddr = "127.0.0.1:42001".parse().unwrap();
        let b_addr: SocketAddr = "127.0.0.1:42002".parse().unwrap();
        let mut rx_cfg = RtcConfig::new().clear_codecs();
        {
            let cc = rx_cfg.codec_config();
            cc.add_h264(102.into(), Some(103.into()), true, 0x42001f);
            cc.add_h264(104.into(), Some(107.into()), false, 0x42001f);
            cc.add_h264(108.into(), Some(109.into()), true, 0x42e01f);
            cc.add_h264(116.into(), Some(117.into()), true, 0x4d001f);
            cc.add_h264(118.into(), Some(119.into()), true, 0x64001f);
        }
        let mut rx = rx_cfg.build(now);
        rx.add_local_candidate(Candidate::host(b_addr, "udp").unwrap());
        let mut change = rx.sdp_api();
        let _rx_mid = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().unwrap();

        let mut tx = configure_h264_codecs(RtcConfig::new()).build(now);
        tx.add_local_candidate(Candidate::host(a_addr, "udp").unwrap());
        let answer = tx.sdp_api().accept_offer(offer).unwrap();
        rx.sdp_api().accept_answer(pending, answer).unwrap();

        let mut tx_mid = None;
        let mut tx_pt = None;
        let mut tx_connected = false;
        let mut rx_frames: Vec<(bool, Vec<u8>)> = Vec::new();
        let mut pacer = TxPacer::new(now);
        let mut max_burst_seen = 0usize;
        let mut total_rtp_packets = 0usize;

        let pump = |tx: &mut Rtc,
                    rx: &mut Rtc,
                    pacer: &mut TxPacer,
                    now: &mut Instant,
                    tx_mid: &mut Option<Mid>,
                    tx_pt: &mut Option<Pt>,
                    tx_connected: &mut bool,
                    rx_frames: &mut Vec<(bool, Vec<u8>)>,
                    max_burst_seen: &mut usize,
                    total_rtp_packets: &mut usize,
                    h264_state: &H264StreamState| {
            loop {
                match tx.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(t) => pacer.push(t.contents.to_vec(), b_addr, *now),
                    Output::Event(ev) => match ev {
                        Event::IceConnectionStateChange(
                            IceConnectionState::Connected | IceConnectionState::Completed,
                        ) => *tx_connected = true,
                        Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                            *tx_mid = Some(m.mid);
                            *tx_pt = tx
                                .writer(m.mid)
                                .and_then(|w| select_h264_pt(w.payload_params(), h264_state.profile_idc()))
                                .map(|x| x.0);
                        }
                        _ => {}
                    },
                }
            }
            let mut burst_bytes = 0usize;
            let mut to_rx = Vec::new();
            pacer.drain_with(*now, |pkt, _, _| {
                burst_bytes += pkt.len();
                *total_rtp_packets += 1;
                to_rx.push(pkt.to_vec());
            });
            *max_burst_seen = (*max_burst_seen).max(burst_bytes);
            for pkt in to_rx {
                let _ = rx.handle_input(Input::Receive(
                    *now,
                    Receive {
                        proto: Protocol::Udp,
                        source: a_addr,
                        destination: b_addr,
                        contents: (&pkt[..]).try_into().unwrap(),
                    },
                ));
            }
            let mut to_tx = Vec::new();
            loop {
                match rx.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(t) => to_tx.push(t.contents),
                    Output::Event(Event::MediaData(md)) => {
                        let is_kf = crate::rtsp::split_nals(&md.data)
                            .iter()
                            .any(|n| !n.is_empty() && (n[0] & 0x1f) == 5);
                        rx_frames.push((is_kf, md.data.to_vec()));
                    }
                    Output::Event(_) => {}
                }
            }
            for pkt in to_tx {
                let _ = tx.handle_input(Input::Receive(
                    *now,
                    Receive {
                        proto: Protocol::Udp,
                        source: b_addr,
                        destination: a_addr,
                        contents: (&pkt[..]).try_into().unwrap(),
                    },
                ));
            }
        };

        for _ in 0..80 {
            pump(
                &mut tx, &mut rx, &mut pacer, &mut now, &mut tx_mid, &mut tx_pt,
                &mut tx_connected, &mut rx_frames, &mut max_burst_seen, &mut total_rtp_packets,
                &h264_state,
            );
            if tx_connected && tx_mid.is_some() && tx_pt.is_some() {
                break;
            }
            now += Duration::from_millis(10);
            let _ = tx.handle_input(Input::Timeout(now));
            let _ = rx.handle_input(Input::Timeout(now));
        }
        assert!(tx_connected);
        assert_eq!(tx_pt, Some(Pt::from(118)), "must select High Pt(118)");

        // Simulate our exact P2P-connect fix:
        // (a) Rebuild HwRamEncoder immediately on connect + emit cached static frame
        // (b) Continue encoding through frame 92 to ALSO verify bare periodic IDR (#90)
        //     gets cached SPS+PPS injected automatically!
        let (rebuilt_enc, _) = make_hwram_encoder(enc_w, enc_h, ratio).expect("rebuild hwram");
        enc = rebuilt_enc;
        let mid = tx_mid.unwrap();
        let pt = tx_pt.unwrap();
        let mut awaiting_kf = true;
        let mut sent_frames = 0usize;

        for idx in 0..95usize {
            // Subtle moving indicator on real captured desktop so P-frames aren't trivial empty.
            let bar_x = (idx * 16) % (sw - 48);
            for y in 20..60 {
                let row = &mut bgra[y * stride..y * stride + sw * 4];
                for x in bar_x..bar_x + 48 {
                    row[x * 4] = 40;
                    row[x * 4 + 1] = 220;
                    row[x * 4 + 2] = 240;
                }
            }
            if idx > 0 {
                assert!(bgra_to_nv12_scaled(&bgra, stride, sw, sh, &mut yuv, enc_w, enc_h, ys, us, yf.u));
            }
            let vf = enc
                .encode_to_message(scrap::EncodeInput::YUV(&yuv), (idx * 33) as i64)
                .expect("encode");
            for f in vf.h264s().frames.iter() {
                let (prepared, is_idr) = h264_state.prepare_frame(&f.data);
                if awaiting_kf {
                    if !is_idr {
                        continue;
                    }
                    awaiting_kf = false;
                }
                let wire = prepared.unwrap_or_else(|| f.data.to_vec());
                tx.writer(mid)
                    .unwrap()
                    .write(pt, now, MediaTime::from_90khz((idx as u64 + 1) * 3000), wire)
                    .unwrap();
                sent_frames += 1;
            }
            for _ in 0..8 {
                now += Duration::from_millis(4);
                let _ = tx.handle_input(Input::Timeout(now));
                let _ = rx.handle_input(Input::Timeout(now));
                pump(
                    &mut tx, &mut rx, &mut pacer, &mut now, &mut tx_mid, &mut tx_pt,
                    &mut tx_connected, &mut rx_frames, &mut max_burst_seen, &mut total_rtp_packets,
                    &h264_state,
                );
            }
        }
        // Final drain of any paced tail packets.
        for _ in 0..30 {
            now += Duration::from_millis(4);
            let _ = tx.handle_input(Input::Timeout(now));
            let _ = rx.handle_input(Input::Timeout(now));
            pump(
                &mut tx, &mut rx, &mut pacer, &mut now, &mut tx_mid, &mut tx_pt,
                &mut tx_connected, &mut rx_frames, &mut max_burst_seen, &mut total_rtp_packets,
                &h264_state,
            );
        }

        assert!(
            max_burst_seen <= TxPacer::MAX_BURST_BYTES,
            "paced burst {max_burst_seen} exceeded cap {}",
            TxPacer::MAX_BURST_BYTES
        );
        assert_eq!(rx_frames.len(), sent_frames, "every sent frame must arrive cleanly");
        assert!(rx_frames[0].0, "frame 0 at receiver must be IDR");
        assert!(rx_frames[90].0, "frame 90 periodic IDR at receiver must be IDR");
        let f90_nals: Vec<u8> = crate::rtsp::split_nals(&rx_frames[90].1)
            .into_iter()
            .filter(|n| !n.is_empty())
            .map(|n| n[0] & 0x1f)
            .collect();
        assert!(
            f90_nals.contains(&7) && f90_nals.contains(&8) && f90_nals.contains(&5),
            "periodic frame #90 at receiver must carry injected SPS+PPS+IDR, got {f90_nals:?}"
        );

        if let Ok(out_path) = std::env::var("OMNI_LOOPBACK_H264") {
            let mut file = std::fs::File::create(&out_path).expect("create loopback h264");
            for (_, data) in &rx_frames {
                file.write_all(data).unwrap();
            }
            // Also write a second file starting ONLY at frame #90 to prove
            // mid-stream join at periodic IDR is independently decodable too!
            let mid_path = format!("{out_path}.from90.h264");
            let mut mid_file = std::fs::File::create(&mid_path).expect("create from90 h264");
            for (_, data) in &rx_frames[90..] {
                mid_file.write_all(data).unwrap();
            }
            eprintln!(
                "LOOPBACK OK: encoder={enc_name} pt={tx_pt:?} sent={sent_frames} rx={} rtp_pkts={total_rtp_packets} max_burst={max_burst_seen}B out={out_path}",
                rx_frames.len()
            );
        }
    }
}
