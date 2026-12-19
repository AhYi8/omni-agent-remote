//! Optional direct WebRTC P2P channel (video + DataChannel input) using str0m.
//!
//! Signaling reuses the existing gateway WSS + stdin/stdout JSON channel:
//!   Command::WebRtcOffer { sdp } -> {"event":"webrtc_answer","sdp":"..."}
//!
//! Any failure (NAT, STUN timeout, SDP error) is non-fatal: the existing
//! RTSP/MediaMTX relay path keeps running uninterrupted.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::from_feature_flags;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::InputEvent;

const STUN_SERVERS: &[&str] = &[
    "stun.miwifi.com:3478",
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];
const STUN_MAGIC: u32 = 0x2112_A442;

#[derive(Debug, Clone)]
pub enum P2pControl {
    Config {
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
        max_width: Option<u32>,
        power_save: Option<bool>,
    },
    Privacy {
        enabled: bool,
    },
    Audio {
        enabled: bool,
    },
    Monitor {
        index: usize,
    },
    Action {
        name: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DcEnvelope {
    Input {
        events: Vec<InputEvent>,
    },
    Ping {
        t: f64,
    },
    ForceIdr,
    Config {
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
        max_width: Option<u32>,
        power_save: Option<bool>,
    },
    Privacy {
        enabled: bool,
    },
    Audio {
        enabled: bool,
    },
    Clipboard {
        text: String,
    },
    ClipImgStart {
        id: u32,
        total: usize,
    },
    ClipImgChunk {
        id: u32,
        data: String,
    },
    ClipImgEnd {
        id: u32,
    },
    Monitor {
        index: usize,
    },
    Action {
        name: String,
    },
    FileList {
        dir: String,
    },
    FileUpStart {
        id: u32,
        name: String,
        size: u64,
    },
    FileUpChunk {
        id: u32,
        data: String,
    },
    FileUpEnd {
        id: u32,
    },
    FileDownReq {
        dir: String,
        name: String,
    },
}

enum DcAction {
    Input(Vec<InputEvent>),
    Ping(f64),
    ForceIdr,
    Config {
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
        max_width: Option<u32>,
        power_save: Option<bool>,
    },
    Privacy(bool),
    Audio(bool),
    Clipboard(String),
    ClipImgStart { id: u32, total: usize },
    ClipImgChunk { id: u32, data: String },
    ClipImgEnd { id: u32 },
    Monitor(usize),
    Action(String),
    FileList(String),
    FileUpStart { id: u32, name: String, size: u64 },
    FileUpChunk { id: u32, data: String },
    FileUpEnd { id: u32 },
    FileDownReq { dir: String, name: String },
    Unknown,
}

fn parse_dc_message(data: &[u8]) -> DcAction {
    // Tagged control envelope (v0.1.23+).
    if let Ok(env) = serde_json::from_slice::<DcEnvelope>(data) {
        return match env {
            DcEnvelope::Input { events } => DcAction::Input(events),
            DcEnvelope::Ping { t } => DcAction::Ping(t),
            DcEnvelope::ForceIdr => DcAction::ForceIdr,
            DcEnvelope::Config {
                bitrate_kbps,
                fps,
                auto_qos,
                max_width,
                power_save,
            } => DcAction::Config {
                bitrate_kbps,
                fps,
                auto_qos,
                max_width,
                power_save,
            },
            DcEnvelope::Privacy { enabled } => DcAction::Privacy(enabled),
            DcEnvelope::Audio { enabled } => DcAction::Audio(enabled),
            DcEnvelope::Clipboard { text } => DcAction::Clipboard(text),
            DcEnvelope::ClipImgStart { id, total } => DcAction::ClipImgStart { id, total },
            DcEnvelope::ClipImgChunk { id, data } => DcAction::ClipImgChunk { id, data },
            DcEnvelope::ClipImgEnd { id } => DcAction::ClipImgEnd { id },
            DcEnvelope::Monitor { index } => DcAction::Monitor(index),
            DcEnvelope::Action { name } => DcAction::Action(name),
            DcEnvelope::FileList { dir } => DcAction::FileList(dir),
            DcEnvelope::FileUpStart { id, name, size } => DcAction::FileUpStart { id, name, size },
            DcEnvelope::FileUpChunk { id, data } => DcAction::FileUpChunk { id, data },
            DcEnvelope::FileUpEnd { id } => DcAction::FileUpEnd { id },
            DcEnvelope::FileDownReq { dir, name } => DcAction::FileDownReq { dir, name },
        };
    }
    // Legacy format: bare JSON array of InputEvent.
    if let Ok(events) = serde_json::from_slice::<Vec<InputEvent>>(data) {
        return DcAction::Input(events);
    }
    DcAction::Unknown
}

enum P2pCmd {
    Offer {
        sdp: String,
        reply: mpsc::SyncSender<anyhow::Result<String>>,
    },
}

struct P2pFrame {
    data: Vec<u8>,
    pts_90k: u64,
}

#[derive(Clone)]
pub struct P2pHandle {
    cmd_tx: mpsc::Sender<P2pCmd>,
    frame_tx: mpsc::SyncSender<P2pFrame>,
    dc_out_tx: mpsc::SyncSender<String>,
    connected: Arc<AtomicBool>,
    keyframe_req: Arc<AtomicBool>,
    dc_opened: Arc<AtomicBool>,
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
        let conn_flag = Arc::clone(&connected);
        let kf_flag = Arc::clone(&keyframe_req);
        let dco_flag = Arc::clone(&dc_opened);
        std::thread::Builder::new()
            .name("p2p-webrtc".into())
            .spawn(move || {
                from_feature_flags().install_process_default();
                run_loop(cmd_rx, frame_rx, dc_out_rx, input_tx, ctrl_tx, conn_flag, kf_flag, dco_flag);
            })
            .expect("spawn p2p thread");
        Self {
            cmd_tx,
            frame_tx,
            dc_out_tx,
            connected,
            keyframe_req,
            dc_opened,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_req.swap(false, Ordering::Relaxed)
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
        if self.frame_tx.try_send(P2pFrame {
            data: data.to_vec(),
            pts_90k,
        }).is_err() && self.is_connected() {
            // Queue overflow dropped a frame; ask encoder for a clean IDR so
            // the viewer doesn't stay smeared on broken P-frame references.
            self.keyframe_req.store(true, Ordering::Relaxed);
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
    input_tx: mpsc::Sender<Vec<InputEvent>>,
    ctrl_tx: mpsc::Sender<P2pControl>,
    conn_flag: Arc<AtomicBool>,
    kf_flag: Arc<AtomicBool>,
    dco_flag: Arc<AtomicBool>,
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
    let mut active_upload: Option<crate::file_transfer::ActiveUpload> = None;
    let mut out_file_id: u32 = 1;

    loop {
        // Handle pending offers.
        match cmd_rx.try_recv() {
            Ok(P2pCmd::Offer { sdp, reply }) => {
                // Replace any previous peer cleanly.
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
        while let Ok(f) = frame_rx.try_recv() {
            latest_frames.push(f);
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
                        DcAction::FileList(dir) => {
                            let files = crate::file_transfer::list_dir_entries(&dir);
                            if let Some(id) = sess.dc_id.or(Some(cd.id)) {
                                if let Some(mut ch) = sess.rtc.channel(id) {
                                    let msg = serde_json::json!({
                                        "type": "file_list_res",
                                        "dir": dir,
                                        "files": files,
                                    }).to_string();
                                    let _ = ch.write(false, msg.as_bytes());
                                }
                            }
                        }
                        DcAction::FileUpStart { id, name, size } => {
                            active_upload = None;
                            match crate::file_transfer::ActiveUpload::start(id, &name, size) {
                                Ok(up) => {
                                    active_upload = Some(up);
                                }
                                Err(e) => {
                                    if let Some(dcid) = sess.dc_id.or(Some(cd.id)) {
                                        if let Some(mut ch) = sess.rtc.channel(dcid) {
                                            let msg = serde_json::json!({"type":"file_up_err","id":id,"error":e}).to_string();
                                            let _ = ch.write(false, msg.as_bytes());
                                        }
                                    }
                                }
                            }
                        }
                        DcAction::FileUpChunk { id, data } => {
                            let mut failed: Option<String> = None;
                            if let Some(up) = active_upload.as_mut() {
                                if up.id == id {
                                    if let Err(e) = up.write_b64(&data) {
                                        failed = Some(e);
                                    }
                                }
                            }
                            if let Some(e) = failed {
                                active_upload = None;
                                if let Some(dcid) = sess.dc_id.or(Some(cd.id)) {
                                    if let Some(mut ch) = sess.rtc.channel(dcid) {
                                        let msg = serde_json::json!({"type":"file_up_err","id":id,"error":e}).to_string();
                                        let _ = ch.write(false, msg.as_bytes());
                                    }
                                }
                            }
                        }
                        DcAction::FileUpEnd { id } => {
                            if let Some(up) = active_upload.take() {
                                if up.id == id {
                                    let msg = match up.finish() {
                                        Ok((name, path, size)) => serde_json::json!({
                                            "type": "file_up_done",
                                            "id": id,
                                            "name": name,
                                            "path": path,
                                            "size": size,
                                        }).to_string(),
                                        Err(e) => serde_json::json!({
                                            "type": "file_up_err",
                                            "id": id,
                                            "error": e,
                                        }).to_string(),
                                    };
                                    if let Some(dcid) = sess.dc_id.or(Some(cd.id)) {
                                        if let Some(mut ch) = sess.rtc.channel(dcid) {
                                            let _ = ch.write(false, msg.as_bytes());
                                        }
                                    }
                                }
                            }
                        }
                        DcAction::FileDownReq { dir, name } => {
                            if let Some(dcid) = sess.dc_id.or(Some(cd.id)) {
                                match crate::file_transfer::read_file_chunks(&dir, &name) {
                                    Ok((fname, size, chunks)) => {
                                        let fid = out_file_id;
                                        out_file_id = out_file_id.wrapping_add(1).max(1);
                                        if let Some(mut ch) = sess.rtc.channel(dcid) {
                                            let st = serde_json::json!({
                                                "type": "file_down_start",
                                                "id": fid,
                                                "name": fname,
                                                "size": size,
                                            }).to_string();
                                            let _ = ch.write(false, st.as_bytes());
                                            for c in chunks {
                                                let cm = serde_json::json!({
                                                    "type": "file_down_chunk",
                                                    "id": fid,
                                                    "data": c,
                                                }).to_string();
                                                let _ = ch.write(false, cm.as_bytes());
                                            }
                                            let en = serde_json::json!({
                                                "type": "file_down_end",
                                                "id": fid,
                                            }).to_string();
                                            let _ = ch.write(false, en.as_bytes());
                                        }
                                    }
                                    Err(e) => {
                                        if let Some(mut ch) = sess.rtc.channel(dcid) {
                                            let msg = serde_json::json!({
                                                "type": "notice",
                                                "code": "file_down_err",
                                                "message": format!("文件下载失败: {e}"),
                                            }).to_string();
                                            let _ = ch.write(false, msg.as_bytes());
                                        }
                                    }
                                }
                            }
                        }
                        DcAction::Unknown => {}
                    },
                    _ => {}
                },
                Err(e) => {
                    eprintln!("p2p: poll_output error: {e}");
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
            session = None;
            continue;
        }
        if !received_any {
            if let Err(e) = sess.rtc.handle_input(Input::Timeout(Instant::now())) {
                eprintln!("p2p: handle_input error: {e}");
                conn_flag.store(false, Ordering::Relaxed);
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

fn select_local_ipv4() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    // No packet is sent; the OS selects the egress interface for this destination.
    s.connect("8.8.8.8:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

fn is_usable_host_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !ip.is_multicast()
}

#[cfg(target_os = "windows")]
fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibIpAddrRow {
        dw_addr: u32,
        dw_index: u32,
        dw_mask: u32,
        dw_bcast_addr: u32,
        dw_reasm_size: u32,
        unused1: u16,
        w_type: u16,
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetIpAddrTable(p_ip_addr_table: *mut u8, pdw_size: *mut u32, b_order: i32) -> u32;
    }

    let mut size: u32 = 0;
    unsafe {
        GetIpAddrTable(std::ptr::null_mut(), &mut size, 0);
    }
    if size == 0 || size > 64 * 1024 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe { GetIpAddrTable(buf.as_mut_ptr(), &mut size, 0) };
    if rc != 0 || buf.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let row_size = std::mem::size_of::<MibIpAddrRow>();
    let mut out = Vec::new();
    for i in 0..count {
        let off = 4 + i * row_size;
        if off + row_size > buf.len() {
            break;
        }
        let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const MibIpAddrRow) };
        let ip = Ipv4Addr::from(row.dw_addr.to_ne_bytes());
        if is_usable_host_ipv4(ip) {
            let addr = IpAddr::V4(ip);
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

#[cfg(not(target_os = "windows"))]
fn enumerate_local_ipv4s() -> Vec<IpAddr> {
    Vec::new()
}

fn discover_stun_srflx(socket: &UdpSocket) -> Option<SocketAddr> {
    let old_timeout = socket.read_timeout().ok().flatten();
    let mut tid = [0u8; 12];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, b) in tid.iter_mut().enumerate() {
        *b = ((nanos >> ((i % 8) * 8)) as u8).wrapping_add(i as u8 * 37);
    }
    let req = build_stun_binding_request(&tid);

    // Send binding requests to all STUN servers concurrently and take the
    // first valid response (faster answer latency + better reachability).
    let mut sent = 0usize;
    for server in STUN_SERVERS {
        let Ok(addrs) = server.to_socket_addrs() else {
            continue;
        };
        if let Some(addr) = addrs.into_iter().find(|a| a.is_ipv4()) {
            if socket.send_to(&req, addr).is_ok() {
                sent += 1;
            }
        }
    }
    if sent == 0 {
        let _ = socket.set_read_timeout(old_timeout);
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(900);
    let mut buf = [0u8; 512];
    let mut found = None;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = socket.set_read_timeout(Some(rem.min(Duration::from_millis(250))));
        match socket.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(mapped) = parse_stun_binding_response(&buf[..n], &tid) {
                    found = Some(mapped);
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }
    let _ = socket.set_read_timeout(old_timeout);
    found
}

pub fn build_stun_binding_request(tid: &[u8; 12]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
    out[2..4].copy_from_slice(&0u16.to_be_bytes()); // length = 0
    out[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
    out[8..20].copy_from_slice(tid);
    out
}

pub fn parse_stun_binding_response(pkt: &[u8], expected_tid: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let magic = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != 0x0101 || magic != STUN_MAGIC || &pkt[8..20] != expected_tid {
        return None;
    }
    let end = (20 + msg_len).min(pkt.len());
    let mut i = 20;
    let mut fallback_mapped = None;
    while i + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[i], pkt[i + 1]]);
        let attr_len = u16::from_be_bytes([pkt[i + 2], pkt[i + 3]]) as usize;
        let val_start = i + 4;
        let val_end = val_start + attr_len;
        if val_end > end {
            break;
        }
        let val = &pkt[val_start..val_end];
        if attr_type == 0x0020 && val.len() >= 8 && val[1] == 0x01 {
            // XOR-MAPPED-ADDRESS (IPv4)
            let port = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC >> 16) as u16);
            let mb = STUN_MAGIC.to_be_bytes();
            let ip = Ipv4Addr::new(val[4] ^ mb[0], val[5] ^ mb[1], val[6] ^ mb[2], val[7] ^ mb[3]);
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        if attr_type == 0x0001 && val.len() >= 8 && val[1] == 0x01 {
            // MAPPED-ADDRESS (IPv4)
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            fallback_mapped = Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        i = val_end + ((4 - (attr_len % 4)) % 4);
    }
    fallback_mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_xor_mapped_ipv4() {
        let tid = [1u8; 12];
        let mut pkt = [0u8; 32];
        pkt[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
        pkt[2..4].copy_from_slice(&12u16.to_be_bytes());
        pkt[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
        pkt[8..20].copy_from_slice(&tid);
        pkt[20..22].copy_from_slice(&0x0020u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&8u16.to_be_bytes());
        pkt[24] = 0;
        pkt[25] = 1;
        let port = 54321u16 ^ ((STUN_MAGIC >> 16) as u16);
        pkt[26..28].copy_from_slice(&port.to_be_bytes());
        let mb = STUN_MAGIC.to_be_bytes();
        let ip = [192u8, 0, 2, 42];
        for j in 0..4 {
            pkt[28 + j] = ip[j] ^ mb[j];
        }
        let parsed = parse_stun_binding_response(&pkt, &tid).unwrap();
        assert_eq!(parsed, "192.0.2.42:54321".parse().unwrap());
    }

    #[test]
    fn parse_dc_messages() {
        assert!(matches!(
            parse_dc_message(br#"[{"type":"move","x":1,"y":2}]"#),
            DcAction::Input(v) if v.len() == 1
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"input","events":[{"type":"down","x":1,"y":2}]}"#),
            DcAction::Input(v) if v.len() == 1
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"ping","t":123.5}"#),
            DcAction::Ping(t) if (t - 123.5).abs() < 0.001
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"force_idr"}"#),
            DcAction::ForceIdr
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"config","bitrate_kbps":1200,"fps":30}"#),
            DcAction::Config { bitrate_kbps: Some(1200), fps: Some(30), auto_qos: None, max_width: None, power_save: None }
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"privacy","enabled":true}"#),
            DcAction::Privacy(true)
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"clipboard","text":"hello"}"#),
            DcAction::Clipboard(s) if s == "hello"
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"monitor","index":1}"#),
            DcAction::Monitor(1)
        ));
        assert!(matches!(
            parse_dc_message(br#"{"type":"action","name":"lock_screen"}"#),
            DcAction::Action(s) if s == "lock_screen"
        ));
    }
}
