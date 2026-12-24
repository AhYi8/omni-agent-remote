//! Optional direct WebRTC P2P channel (video + DataChannel input) using str0m.
//!
//! Signaling reuses the existing gateway WSS + stdin/stdout JSON channel:
//!   Command::WebRtcOffer { sdp } -> {"event":"webrtc_answer","sdp":"..."}
//!
//! Any failure (NAT, STUN timeout, SDP error) is non-fatal: the existing
//! RTSP/MediaMTX relay path keeps running uninterrupted.

mod dc;
mod stun;

pub use dc::P2pControl;
#[allow(unused_imports)]
pub use stun::{build_stun_binding_request, parse_stun_binding_response};

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::from_feature_flags;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::video_queue::{note_failed_send, take_keyframe_request, QueueWindow, LOG_INTERVAL};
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
    List(String),
    Down { dir: String, name: String },
    UpStart { id: u32, name: String, size: u64, sha256: Option<String> },
    UpChunk { id: u32, data: String },
    UpEnd { id: u32 },
    UpCancel { id: u32 },
    CancelAll,
}

/// File IO runs on its own thread: on macOS, reading ~/Desktop or
/// ~/Downloads can block indefinitely behind a TCC permission prompt.
/// Doing that on the P2P thread froze video + DataChannel (black screen,
/// then ICE disconnect). Responses go back through dc_out.
fn spawn_file_worker(dc_out_tx: mpsc::SyncSender<String>) -> mpsc::Sender<FileJob> {
    spawn_file_worker_with(
        dc_out_tx,
        crate::file_transfer::UPLOAD_IDLE_TIMEOUT,
        None,
    )
    .0
}

fn spawn_file_worker_with(
    dc_out_tx: mpsc::SyncSender<String>,
    idle_timeout: Duration,
    upload_dir_override: Option<PathBuf>,
) -> (mpsc::Sender<FileJob>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<FileJob>();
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
            let mut active_upload: Option<crate::file_transfer::ActiveUpload> = None;
            let mut out_file_id: u32 = 1;
            let send = |msg: String| {
                let _ = dc_out_tx.send(msg);
            };
            loop {
                let job = if let Some(up) = active_upload.as_ref() {
                    let idle = up.idle_for();
                    if idle >= idle_timeout {
                        if let Some(up) = active_upload.take() {
                            let id = up.id;
                            drop(up);
                            send(serde_json::json!({
                                "type": "file_up_err", "id": id,
                                "error": "上传超时，已清理未完成文件",
                            }).to_string());
                        }
                        continue;
                    }
                    let wait = idle_timeout.saturating_sub(idle);
                    match rx.recv_timeout(wait) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(up) = active_upload.take() {
                                let id = up.id;
                                drop(up);
                                send(serde_json::json!({
                                    "type": "file_up_err", "id": id,
                                    "error": "上传超时，已清理未完成文件",
                                }).to_string());
                            }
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
                    FileJob::List(dir) => {
                        let msg = match crate::file_transfer::list_dir_entries_checked(&dir) {
                            Ok(files) => serde_json::json!({
                                "type": "file_list_res", "dir": dir, "files": files,
                            }).to_string(),
                            Err(e) => serde_json::json!({
                                "type": "notice", "code": "file_list_err", "message": e,
                            }).to_string(),
                        };
                        send(msg);
                    }
                    FileJob::Down { dir, name } => {
                        match crate::file_transfer::read_file_chunks(&dir, &name) {
                            Ok((fname, size, chunks)) => {
                                let fid = out_file_id;
                                out_file_id = out_file_id.wrapping_add(1).max(1);
                                send(serde_json::json!({
                                    "type": "file_down_start", "id": fid,
                                    "name": fname, "size": size,
                                }).to_string());
                                for c in chunks {
                                    send(serde_json::json!({
                                        "type": "file_down_chunk", "id": fid, "data": c,
                                    }).to_string());
                                }
                                send(serde_json::json!({
                                    "type": "file_down_end", "id": fid,
                                }).to_string());
                            }
                            Err(e) => send(serde_json::json!({
                                "type": "notice", "code": "file_down_err",
                                "message": format!("文件下载失败: {e}"),
                            }).to_string()),
                        }
                    }
                    FileJob::UpStart { id, name, size, sha256 } => {
                        // 新上传开始会中止同连接上未结束的旧上传，并清理其临时文件。
                        active_upload = None;
                        let started = if let Some(dir) = upload_dir_override.as_deref() {
                            crate::file_transfer::ActiveUpload::start_in(
                                dir,
                                id,
                                &name,
                                size,
                                sha256.as_deref(),
                            )
                        } else {
                            crate::file_transfer::ActiveUpload::start(
                                id,
                                &name,
                                size,
                                sha256.as_deref(),
                            )
                        };
                        match started {
                            Ok(up) => active_upload = Some(up),
                            Err(e) => send(serde_json::json!({
                                "type": "file_up_err", "id": id, "error": e,
                            }).to_string()),
                        }
                    }
                    FileJob::UpChunk { id, data } => {
                        let failed = match active_upload.as_mut() {
                            Some(up) if up.id == id => up.write_b64(&data).err(),
                            _ => None,
                        };
                        if let Some(e) = failed {
                            active_upload = None;
                            send(serde_json::json!({
                                "type": "file_up_err", "id": id, "error": e,
                            }).to_string());
                        }
                    }
                    FileJob::UpEnd { id } => {
                        if active_upload.as_ref().is_some_and(|up| up.id == id) {
                            let up = active_upload.take().expect("checked active upload");
                            let msg = match up.finish() {
                                Ok((name, path, size)) => serde_json::json!({
                                    "type": "file_up_done", "id": id,
                                    "name": name, "path": path, "size": size,
                                }).to_string(),
                                Err(e) => serde_json::json!({
                                    "type": "file_up_err", "id": id, "error": e,
                                }).to_string(),
                            };
                            send(msg);
                        }
                    }
                    FileJob::UpCancel { id } => {
                        if active_upload.as_ref().is_some_and(|up| up.id == id) {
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
        let file_dc_out_tx = dc_out_tx.clone();
        let conn_flag = Arc::clone(&connected);
        let kf_flag = Arc::clone(&keyframe_req);
        let dco_flag = Arc::clone(&dc_opened);
        std::thread::Builder::new()
            .name("p2p-webrtc".into())
            .spawn(move || {
                from_feature_flags().install_process_default();
                let file_tx = spawn_file_worker(file_dc_out_tx);
                run_loop(
                    cmd_rx, frame_rx, dc_out_rx, file_tx, input_tx, ctrl_tx, conn_flag, kf_flag,
                    dco_flag, thread_drops,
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
    connected: bool,
}

fn run_loop(
    cmd_rx: mpsc::Receiver<P2pCmd>,
    frame_rx: mpsc::Receiver<P2pFrame>,
    dc_out_rx: mpsc::Receiver<String>,
    file_tx: mpsc::Sender<FileJob>,
    input_tx: mpsc::Sender<Vec<InputEvent>>,
    ctrl_tx: mpsc::Sender<P2pControl>,
    conn_flag: Arc<AtomicBool>,
    kf_flag: Arc<AtomicBool>,
    dco_flag: Arc<AtomicBool>,
    full_drops: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut session: Option<Session> = None;
    let mut buf = vec![0u8; 2048];
    let mut last_cursor_poll = Instant::now();
    let mut last_cursor_shape: &'static str = "";
    let mut last_clip_poll = Instant::now();
    let mut last_clip_seq: u32 = crate::clipboard::sequence_number();
    let mut last_clip_text: String = String::new();
    let mut last_clip_img_hash: u64 = 0;
    let mut out_img_id: u32 = 1;
    let mut in_img_id: u32 = 0;
    let mut in_img_b64 = String::new();
    let mut queue_window = QueueWindow::default();
    let mut queue_log_at = Instant::now();

    loop {
        // Handle pending offers.
        match cmd_rx.try_recv() {
            Ok(P2pCmd::Offer { sdp, reply }) => {
                // Replace any previous peer cleanly.
                let _ = file_tx.send(FileJob::CancelAll);
                session = None;
                last_cursor_shape = "";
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
                                use base64::Engine;
                                let b64 = base64::engine::general_purpose::STANDARD.encode(&bmp);
                                let img_id = out_img_id;
                                out_img_id = out_img_id.wrapping_add(1).max(1);
                                if let Some(mut ch) = sess.rtc.channel(id) {
                                    let start = serde_json::json!({"type":"clip_img_start","id":img_id,"total":b64.len()}).to_string();
                                    let _ = ch.write(false, start.as_bytes());
                                    for chunk in b64.as_bytes().chunks(24 * 1024) {
                                        let s = std::str::from_utf8(chunk).unwrap_or("");
                                        let msg = serde_json::json!({"type":"clip_img_chunk","id":img_id,"data":s}).to_string();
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

        // Poll str0m outputs until Timeout.
        let mut drop_session = false;
        let deadline = loop {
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
                                let _ = file_tx.send(FileJob::CancelAll);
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
                        sess.dc_id = Some(id);
                        dco_flag.store(true, Ordering::Relaxed);
                        eprintln!("p2p: datachannel open id={id:?} label={label}");
                        // 新增可选文件能力只走原数据通道，老浏览器会忽略未知消息。
                        if label == "input" {
                            if let Some(mut ch) = sess.rtc.channel(id) {
                                let caps = serde_json::json!({
                                    "type": "file_caps",
                                    "version": 1,
                                    "cancel": true,
                                    "sha256": true,
                                })
                                .to_string();
                                let _ = ch.write(false, caps.as_bytes());
                            }
                        }
                    }
                    Event::ChannelClose(id) => {
                        if sess.dc_id == Some(id) {
                            sess.dc_id = None;
                            let _ = file_tx.send(FileJob::CancelAll);
                        }
                    }
                    Event::ChannelData(cd) => match parse_dc_message(&cd.data) {
                        DcAction::Input(events) => {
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
                            if total <= 12 * 1024 * 1024 {
                                in_img_id = id;
                                in_img_b64.clear();
                                in_img_b64.reserve(total.min(4 * 1024 * 1024));
                            }
                        }
                        DcAction::ClipImgChunk { id, data } => {
                            if id == in_img_id && in_img_b64.len() + data.len() <= 12 * 1024 * 1024 {
                                in_img_b64.push_str(&data);
                            }
                        }
                        DcAction::ClipImgEnd { id } => {
                            if id == in_img_id && !in_img_b64.is_empty() {
                                use base64::Engine;
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&in_img_b64) {
                                    if crate::clipboard::set_image_dib(&bytes) {
                                        last_clip_seq = crate::clipboard::sequence_number();
                                        last_clip_img_hash = crate::sample_frame_hash(&bytes);
                                    }
                                }
                                in_img_b64.clear();
                                in_img_id = 0;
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
                            let _ = file_tx.send(FileJob::List(dir));
                        }
                        DcAction::FileUpStart { id, name, size, sha256 } => {
                            let _ = file_tx.send(FileJob::UpStart { id, name, size, sha256 });
                        }
                        DcAction::FileUpChunk { id, data } => {
                            let _ = file_tx.send(FileJob::UpChunk { id, data });
                        }
                        DcAction::FileUpEnd { id } => {
                            let _ = file_tx.send(FileJob::UpEnd { id });
                        }
                        DcAction::FileUpCancel { id } => {
                            let _ = file_tx.send(FileJob::UpCancel { id });
                        }
                        DcAction::FileDownReq { dir, name } => {
                            let _ = file_tx.send(FileJob::Down { dir, name });
                        }
                        DcAction::Unknown => {}
                    },
                    _ => {}
                },
                Err(e) => {
                    eprintln!("p2p: poll_output error: {e}");
                    let _ = file_tx.send(FileJob::CancelAll);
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
        for _ in 0..32 {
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
            let _ = file_tx.send(FileJob::CancelAll);
            session = None;
            continue;
        }
        if !received_any {
            if let Err(e) = sess.rtc.handle_input(Input::Timeout(Instant::now())) {
                eprintln!("p2p: handle_input error: {e}");
                conn_flag.store(false, Ordering::Relaxed);
                let _ = file_tx.send(FileJob::CancelAll);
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

    Ok((
        Session {
            rtc,
            socket,
            local_addr,
            video_mid: None,
            h264_pt: None,
            dc_id: None,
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
        rx: &mpsc::Receiver<String>,
        timeout: Duration,
    ) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match rx.recv_timeout(remaining) {
                Ok(raw) => return Some(serde_json::from_str(&raw).unwrap()),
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
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpChunk {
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
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpChunk {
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
        while let Ok(raw) = out_rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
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
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || partial_count(&dir) == 1));
        tx.send(FileJob::UpChunk {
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
        })
        .unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(b"ab");
        tx.send(FileJob::UpChunk {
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
