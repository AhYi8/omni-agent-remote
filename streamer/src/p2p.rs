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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use str0m::change::SdpOffer;
use str0m::channel::{ChannelId, Reliability};
use str0m::crypto::from_feature_flags;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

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
    queued_at: Option<Instant>,
}

#[derive(Clone)]
pub struct P2pHandle {
    cmd_tx: mpsc::Sender<P2pCmd>,
    frame_tx: mpsc::SyncSender<P2pFrame>,
    dc_out_tx: mpsc::SyncSender<String>,
    connected: Arc<AtomicBool>,
    keyframe_req: Arc<AtomicBool>,
    dc_opened: Arc<AtomicBool>,
    full_drops: Arc<std::sync::atomic::AtomicU64>,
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
        let dc_opened = Arc::new(AtomicBool::new(false));
        let full_drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let thread_drops = Arc::clone(&full_drops);
        let conn_flag = Arc::clone(&connected);
        let kf_flag = Arc::clone(&keyframe_req);
        let dco_flag = Arc::clone(&dc_opened);
        std::thread::Builder::new()
            .name("p2p-webrtc".into())
            .spawn(move || {
                from_feature_flags().install_process_default();
                run_loop(
                    cmd_rx, frame_rx, dc_out_rx, input_tx, ctrl_tx, conn_flag, kf_flag,
                    dco_flag, thread_drops, permission,
                );
            })
            .expect("spawn p2p thread");
        Self {
            cmd_tx,
            frame_tx,
            dc_out_tx,
            connected,
            keyframe_req,
            dc_opened,
            full_drops,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn take_keyframe_request(&self, ready: bool) -> bool {
        take_keyframe_request(&self.keyframe_req, ready)
    }

    pub fn take_dc_opened(&self) -> bool {
        self.dc_opened.swap(false, Ordering::Relaxed)
    }

    pub fn send_dc_json(&self, json: String) {
        let _ = self.dc_out_tx.try_send(json);
    }

    pub fn accept_offer(&self, sdp: String) -> anyhow::Result<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(P2pCmd::Offer { sdp, reply: tx })
            .map_err(|_| anyhow::anyhow!("p2p thread exited"))?;
        rx.recv_timeout(Duration::from_secs(8))
            .map_err(|_| anyhow::anyhow!("p2p answer timed out"))?
    }

    pub fn send_frame(&self, data: &[u8], pts_90k: u64) {
        let bytes = data.to_vec();
        let result = self.frame_tx.try_send(P2pFrame {
            data: bytes,
            pts_90k,
            queued_at: self.is_connected().then(Instant::now),
        });
        if let Err(e) = result {
            note_failed_send(e, self.is_connected(), &self.full_drops, &self.keyframe_req);
        }
    }
}

fn emit(v: serde_json::Value) {
    println!("{v}");
}

struct Session {
    rtc: Rtc,
    socket: UdpSocket,
    local_addr: SocketAddr,
    video_mid: Option<Mid>,
    h264_pt: Option<Pt>,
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

fn run_loop(
    cmd_rx: mpsc::Receiver<P2pCmd>,
    frame_rx: mpsc::Receiver<P2pFrame>,
    dc_out_rx: mpsc::Receiver<String>,
    input_tx: mpsc::Sender<Vec<InputEvent>>,
    ctrl_tx: mpsc::Sender<P2pControl>,
    conn_flag: Arc<AtomicBool>,
    kf_flag: Arc<AtomicBool>,
    dco_flag: Arc<AtomicBool>,
    full_drops: Arc<std::sync::atomic::AtomicU64>,
    permission: Permission,
) {
    let mut session: Option<Session> = None;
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
    let mut queue_log_at = Instant::now();

    loop {
        // Handle pending offers.
        match cmd_rx.try_recv() {
            Ok(P2pCmd::Offer { sdp, reply }) => {
                // Replace any previous peer cleanly.
                if let Some(old) = session.as_ref() {
                    let _ = old.upload.try_send(FileJob::CancelAll);
                }
                session = None;
                last_cursor_shape = "";
                last_clip_img_hash = 0;
                conn_flag.store(false, Ordering::Relaxed);
                match create_session(&sdp) {
                    Ok((sess, answer)) => {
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
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => return,
        }

        // Drain encoded frames (discard when no connected peer).
        let mut latest_frames = Vec::new();
        let mut observed_batch = 0;
        let observe = session.as_ref().is_some_and(|s| s.connected);
        while let Ok(f) = frame_rx.try_recv() {
            if let Some(queued_at) = f.queued_at.filter(|_| observe) {
                queue_window.record_wait(queued_at.elapsed());
                observed_batch += 1;
            }
            latest_frames.push(f);
        }
        // std::mpsc does not expose occupancy. A drain batch can include
        // concurrent arrivals; log it as a batch, not a queue length.
        queue_window.record_load(observed_batch);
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
            if let (Some(mid), Some(pt)) = (sess.video_mid, sess.h264_pt) {
                for f in latest_frames {
                    let now = Instant::now();
                    if let Some(w) = sess.rtc.writer(mid) {
                        let _ = w.write(pt, now, MediaTime::from_90khz(f.pts_90k), f.data);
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
                    let _ = sess.socket.send_to(&tx.contents, tx.destination);
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::IceConnectionStateChange(state) => {
                        let name = match state {
                            IceConnectionState::New => "new",
                            IceConnectionState::Checking => "checking",
                            IceConnectionState::Connected => {
                                sess.connected = true;
                                conn_flag.store(true, Ordering::Relaxed);
                                kf_flag.store(true, Ordering::Relaxed);
                                "connected"
                            }
                            IceConnectionState::Completed => {
                                sess.connected = true;
                                conn_flag.store(true, Ordering::Relaxed);
                                kf_flag.store(true, Ordering::Relaxed);
                                "completed"
                            }
                            IceConnectionState::Disconnected => {
                                sess.connected = false;
                                conn_flag.store(false, Ordering::Relaxed);
                                let _ = sess.upload.try_send(FileJob::CancelAll);
                                drop_session = true;
                                "disconnected"
                            }
                        };
                        emit(serde_json::json!({
                            "event": "p2p",
                            "state": name,
                        }));
                    }
                    Event::KeyframeRequest(_) => {
                        kf_flag.store(true, Ordering::Relaxed);
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            let pt = sess.rtc.writer(m.mid).and_then(|w| {
                                w.payload_params()
                                    .find(|p| p.spec().codec == Codec::H264)
                                    .map(|p| p.pt())
                            });
                            sess.video_mid = Some(m.mid);
                            sess.h264_pt = pt;
                            eprintln!("p2p: video mid={:?} h264_pt={:?}", m.mid, pt);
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
            session = None;
            continue;
        }

        let now = Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(15));
        if wait.is_zero() {
            let _ = sess.rtc.handle_input(Input::Timeout(now));
            continue;
        }

        let _ = sess.socket.set_read_timeout(Some(wait));
        let mut received_any = false;
        let mut fatal = false;
        // Drain RTC output between receive bursts. A full DTLS receive queue
        // otherwise disconnects the peer during a fast bulk upload.
        for _ in 0..8 {
            match sess.socket.recv_from(&mut buf) {
                Ok((n, source)) => {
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
        if received_any {
            let _ = sess.socket.set_nonblocking(false);
        }
        if fatal {
            conn_flag.store(false, Ordering::Relaxed);
            let _ = sess.upload.try_send(FileJob::CancelAll);
            session = None;
            continue;
        }
        if !received_any {
            if let Err(e) = sess.rtc.handle_input(Input::Timeout(Instant::now())) {
                eprintln!("p2p: handle_input error: {e}");
                conn_flag.store(false, Ordering::Relaxed);
                let _ = sess.upload.try_send(FileJob::CancelAll);
                session = None;
            }
        }
    }
}

fn create_session(offer_sdp: &str) -> anyhow::Result<(Session, String)> {
    let offer = SdpOffer::from_sdp_string(offer_sdp)
        .map_err(|e| anyhow::anyhow!("bad SDP offer: {e}"))?;

    let socket = UdpSocket::bind("0.0.0.0:0")?;
    let port = socket.local_addr()?.port();
    let local_ips = enumerate_local_ipv4s();
    let primary_ip = select_local_ipv4()
        .or_else(|| local_ips.first().copied())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let local_addr = SocketAddr::new(primary_ip, port);

    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());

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
            video_mid: None,
            h264_pt: None,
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
}
