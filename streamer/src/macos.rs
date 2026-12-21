//! macOS native streamer backend: ScreenCaptureKit + VideoToolbox H.264
//! + CoreGraphics CGEvent input + RTSP (MediaMTX / relay443) + P2P WebRTC.

use crate::control::{status, Command};
use crate::mac_input::MacInput;
use crate::p2p::{P2pControl, P2pHandle};
use crate::qos::Qos;
use crate::rtsp::Publisher;
use crate::scale::compute_enc_dims;
use crate::{Args, InputEvent};
use std::ffi::{c_char, c_void, CStr};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct MacDisplayInfo {
    display_id: u32,
    origin_x: i32,
    origin_y: i32,
    point_w: i32,
    point_h: i32,
    pixel_w: i32,
    pixel_h: i32,
    is_primary: i32,
}

extern "C" {
    fn mac_init_app();
    fn mac_check_screen_recording() -> i32;
    fn mac_check_accessibility() -> i32;
    fn mac_list_displays(out_buf: *mut MacDisplayInfo, max_count: i32) -> i32;
    fn mac_capture_start(
        display_id: u32,
        enc_w: i32,
        enc_h: i32,
        fps: i32,
        bitrate_kbps: i32,
        err_buf: *mut c_char,
        err_len: i32,
    ) -> *mut c_void;
    fn mac_capture_set_params(handle: *mut c_void, fps: i32, bitrate_kbps: i32);
    fn mac_capture_set_audio(handle: *mut c_void, enabled: i32);
    fn mac_capture_pop_audio(handle: *mut c_void, out_pcm: *mut i16, max_samples: i32) -> i32;
    fn mac_capture_set_privacy(handle: *mut c_void, enabled: i32) -> i32;
    fn mac_pump_runloop();
    fn mac_capture_force_idr(handle: *mut c_void);
    fn mac_capture_pop_frame(
        handle: *mut c_void,
        out_buf: *mut u8,
        out_cap: i32,
        out_len: *mut i32,
        out_pts_ms: *mut i64,
        out_is_key: *mut i32,
        timeout_ms: i32,
    ) -> i32;
    fn mac_capture_stop(handle: *mut c_void);
}

struct CaptureGuard(*mut c_void);

impl CaptureGuard {
    fn stop(&mut self) {
        if !self.0.is_null() {
            unsafe { mac_capture_stop(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn list_displays() -> Vec<MacDisplayInfo> {
    let mut buf = [MacDisplayInfo {
        display_id: 0,
        origin_x: 0,
        origin_y: 0,
        point_w: 0,
        point_h: 0,
        pixel_w: 0,
        pixel_h: 0,
        is_primary: 0,
    }; 16];
    let n = unsafe { mac_list_displays(buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return Vec::new();
    }
    let mut out = buf[..n as usize].to_vec();
    out.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.display_id.cmp(&b.display_id))
    });
    out
}

fn start_capture(
    display: &MacDisplayInfo,
    max_width: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> anyhow::Result<(CaptureGuard, u32, u32)> {
    let raw_w = display.pixel_w.max(display.point_w).max(2) as u32;
    let raw_h = display.pixel_h.max(display.point_h).max(2) as u32;
    let cap_w = if max_width == 0 { raw_w } else { max_width };
    let (enc_w, enc_h) = compute_enc_dims(raw_w as usize, raw_h as usize, cap_w as usize);
    let (enc_w, enc_h) = (enc_w as u32, enc_h as u32);
    let mut err_buf = [0i8; 512];
    let handle = unsafe {
        mac_capture_start(
            display.display_id,
            enc_w as i32,
            enc_h as i32,
            fps as i32,
            bitrate_kbps as i32,
            err_buf.as_mut_ptr() as *mut c_char,
            err_buf.len() as i32,
        )
    };
    if handle.is_null() {
        let msg = unsafe { CStr::from_ptr(err_buf.as_ptr() as *const c_char) }
            .to_string_lossy()
            .into_owned();
        anyhow::bail!("mac_capture_start failed: {msg}");
    }
    Ok((CaptureGuard(handle), enc_w, enc_h))
}

fn send_monitors_dc(p2p: &P2pHandle, displays: &[MacDisplayInfo], active_idx: usize) {
    let items: Vec<serde_json::Value> = displays
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            serde_json::json!({
                "index": idx,
                "name": format!("Display {}", d.display_id),
                "x": d.origin_x,
                "y": d.origin_y,
                "width": d.point_w,
                "height": d.point_h,
                "pixel_width": d.pixel_w,
                "pixel_height": d.pixel_h,
                "primary": d.is_primary != 0,
            })
        })
        .collect();
    p2p.send_dc_json(
        serde_json::json!({
            "type": "monitors",
            "active": active_idx,
            "list": items,
        })
        .to_string(),
    );
}

fn send_tcc_dc(p2p: &P2pHandle, screen_ok: bool, ax_ok: bool) {
    p2p.send_dc_json(
        serde_json::json!({
            "type": "tcc",
            "screen_recording": screen_ok,
            "accessibility": ax_ok,
        })
        .to_string(),
    );
}

fn open_tcc_pane(pane: &str) -> bool {
    let url = match pane {
        "screen" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        "accessibility" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        _ => "x-apple.systempreferences:com.apple.preference.security",
    };
    std::process::Command::new("/usr/bin/open")
        .arg(url)
        .spawn()
        .is_ok()
}

pub fn run(args: &Args, rx: mpsc::Receiver<Command>) -> anyhow::Result<()> {
    unsafe { mac_init_app() };
    let screen_ok = unsafe { mac_check_screen_recording() != 0 };
    let mut ax_ok = unsafe { mac_check_accessibility() != 0 };
    if !screen_ok {
        status(serde_json::json!({
            "event": "error",
            "code": "tcc_screen_recording",
            "message": "需要「屏幕录制」权限：请在 系统设置 -> 隐私与安全性 -> 屏幕录制 中勾选 streamer-mac 后重连"
        }));
        anyhow::bail!("missing screen recording permission");
    }
    if !ax_ok {
        eprintln!(
            "warning: missing Accessibility permission; mouse/keyboard injection will be ignored"
        );
    }

    let mut displays = list_displays();
    if displays.is_empty() {
        anyhow::bail!("no active macOS displays found");
    }
    let mut active_idx = 0usize;
    let mut cur_disp = displays[active_idx];
    let mut max_width = args.max_width;

    let mut qos = Qos::new(
        args.bitrate_kbps,
        args.fps,
        args.max_bitrate_kbps,
        args.max_fps,
    );
    let (mut capture, mut enc_w, mut enc_h) =
        start_capture(&cur_disp, max_width, qos.state.fps, qos.state.bitrate_kbps)?;

    let mut publisher = match Publisher::connect(&args.rtsp_url, args.prefer_udp) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("rtsp initial connect failed (will retry): {e:#}");
            None
        }
    };
    let transport = publisher
        .as_ref()
        .map(|p| p.transport_name())
        .unwrap_or("reconnecting");

    let (input_tx, input_rx) = mpsc::channel::<Vec<InputEvent>>();
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<P2pControl>();
    let p2p = P2pHandle::spawn(input_tx, ctrl_tx);
    let mut mac_input = MacInput::new();

    // Report logical points as real_w/real_h so CGEvent coordinates match 1:1 on Retina displays.
    status(serde_json::json!({
        "event": "started",
        "encoder": "videotoolbox_h264",
        "transport": transport,
        "width": enc_w,
        "height": enc_h,
        "real_w": cur_disp.point_w,
        "real_h": cur_disp.point_h,
        "fps": qos.state.fps,
        "bitrate_kbps": qos.state.bitrate_kbps,
        "accessibility": ax_ok,
    }));

    let mut frame_buf = vec![0u8; 2 * 1024 * 1024];
    let mut audio_pcm_buf = vec![0i16; 4096];
    let mut audio_enabled = false;
    let mut audio_chunker = crate::audio::AudioChunker::new();
    let mut privacy_enabled = false;
    let mut privacy_p2p_active = false;
    let mut last_status = Instant::now();
    let mut last_dc_stats = Instant::now();
    let mut frames_sent: u64 = 0;
    let mut last_dc_frames: u64 = 0;
    let mut last_reconnect = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut last_tcc_poll = Instant::now();

    loop {
        // 1. Drain stdin control commands
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::Stop => return Ok(()),
                Command::Lag { ms } => {
                    if let Some(st) = qos.on_lag(ms) {
                        unsafe {
                            mac_capture_set_params(capture.0, st.fps as i32, st.bitrate_kbps as i32);
                        }
                        status(serde_json::json!({
                            "event": "qos",
                            "fps": st.fps,
                            "bitrate_kbps": st.bitrate_kbps,
                            "enc_w": enc_w,
                            "enc_h": enc_h,
                        }));
                    }
                }
                Command::Set {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width: new_mw,
                } => {
                    let st = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    if let Some(mw) = new_mw {
                        if mw != max_width {
                            max_width = mw;
                            capture.stop();
                            let (c, w, h) =
                                start_capture(&cur_disp, max_width, st.fps, st.bitrate_kbps)?;
                            capture = c;
                            enc_w = w;
                            enc_h = h;
                            if audio_enabled {
                                unsafe { mac_capture_set_audio(capture.0, 1) };
                            }
                            if privacy_enabled {
                                privacy_enabled =
                                    unsafe { mac_capture_set_privacy(capture.0, 1) != 0 };
                            }
                        }
                    }
                    unsafe {
                        mac_capture_set_params(capture.0, st.fps as i32, st.bitrate_kbps as i32);
                    }
                    status(serde_json::json!({
                        "event": "status",
                        "fps": st.fps,
                        "bitrate_kbps": st.bitrate_kbps,
                        "enc_w": enc_w,
                        "enc_h": enc_h,
                    }));
                }
                Command::Input { events } => {
                    mac_input.apply_with_offset(
                        &events,
                        cur_disp.origin_x as f64,
                        cur_disp.origin_y as f64,
                    );
                }
                Command::WebrtcOffer { sdp } => match p2p.accept_offer(sdp) {
                    Ok(answer) => {
                        status(serde_json::json!({
                            "event": "webrtc_answer",
                            "sdp": answer,
                        }));
                    }
                    Err(e) => {
                        status(serde_json::json!({
                            "event": "webrtc_error",
                            "error": format!("{e:#}"),
                        }));
                    }
                },
                Command::Privacy { enabled } => {
                    privacy_p2p_active = false;
                    privacy_enabled = unsafe {
                        mac_capture_set_privacy(capture.0, if enabled { 1 } else { 0 }) != 0
                    };
                    status(serde_json::json!({
                        "event": "privacy",
                        "enabled": privacy_enabled,
                    }));
                }
            }
        }

        // 2. Drain P2P input and control channels
        if p2p.take_dc_opened() {
            send_monitors_dc(&p2p, &displays, active_idx);
            ax_ok = unsafe { mac_check_accessibility() != 0 };
            send_tcc_dc(&p2p, true, ax_ok);
            if !ax_ok {
                p2p.send_dc_json(
                    serde_json::json!({
                        "type": "notice",
                        "code": "tcc_accessibility",
                        "message": "提示：被控 Mac 尚未开启「辅助功能」权限，目前只能看画面，鼠标键盘点不动。请点上方按钮一键打开系统设置并勾选 streamer-mac。",
                    })
                    .to_string(),
                );
            }
        }
        if p2p.take_keyframe_request() {
            unsafe { mac_capture_force_idr(capture.0) };
        }
        while let Ok(events) = input_rx.try_recv() {
            mac_input.apply_with_offset(
                &events,
                cur_disp.origin_x as f64,
                cur_disp.origin_y as f64,
            );
        }
        while let Ok(ctrl) = ctrl_rx.try_recv() {
            match ctrl {
                P2pControl::Config {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width: new_mw,
                    ..
                } => {
                    let st = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    if let Some(mw) = new_mw {
                        if mw != max_width {
                            max_width = mw;
                            capture.stop();
                            if let Ok((c, w, h)) =
                                start_capture(&cur_disp, max_width, st.fps, st.bitrate_kbps)
                            {
                                capture = c;
                                enc_w = w;
                                enc_h = h;
                                if audio_enabled {
                                    unsafe { mac_capture_set_audio(capture.0, 1) };
                                }
                                if privacy_enabled {
                                    privacy_enabled =
                                        unsafe { mac_capture_set_privacy(capture.0, 1) != 0 };
                                }
                            }
                        }
                    }
                    unsafe {
                        mac_capture_set_params(capture.0, st.fps as i32, st.bitrate_kbps as i32);
                    }
                }
                P2pControl::Monitor { index } => {
                    displays = list_displays();
                    if index < displays.len() {
                        let prev_idx = active_idx;
                        let prev_disp = cur_disp;
                        active_idx = index;
                        cur_disp = displays[index];
                        capture.stop();
                        match start_capture(
                            &cur_disp,
                            max_width,
                            qos.state.fps,
                            qos.state.bitrate_kbps,
                        ) {
                            Ok((c, w, h)) => {
                                capture = c;
                                enc_w = w;
                                enc_h = h;
                                if audio_enabled {
                                    unsafe { mac_capture_set_audio(capture.0, 1) };
                                }
                                if privacy_enabled {
                                    privacy_enabled =
                                        unsafe { mac_capture_set_privacy(capture.0, 1) != 0 };
                                }
                                send_monitors_dc(&p2p, &displays, active_idx);
                                eprintln!(
                                    "macos switched to monitor #{index} id={} origin=({},{}) {}x{} -> {}x{}",
                                    cur_disp.display_id, cur_disp.origin_x, cur_disp.origin_y,
                                    cur_disp.point_w, cur_disp.point_h, enc_w, enc_h
                                );
                            }
                            Err(e) => {
                                active_idx = prev_idx;
                                cur_disp = prev_disp;
                                p2p.send_dc_json(
                                    serde_json::json!({
                                        "type": "notice",
                                        "code": "monitor_switch_failed",
                                        "message": format!("切换显示器失败: {e}"),
                                    })
                                    .to_string(),
                                );
                                if let Ok((c, w, h)) = start_capture(
                                    &cur_disp,
                                    max_width,
                                    qos.state.fps,
                                    qos.state.bitrate_kbps,
                                ) {
                                    capture = c;
                                    enc_w = w;
                                    enc_h = h;
                                }
                            }
                        }
                    }
                }
                P2pControl::Action { name } => match name.as_str() {
                    "lock_screen" => mac_input.lock_workstation(),
                    "release_mods" => mac_input.release_modifiers(),
                    "open_tcc_accessibility" => {
                        let _ = open_tcc_pane("accessibility");
                    }
                    "open_tcc_screen_recording" => {
                        let _ = open_tcc_pane("screen");
                    }
                    "check_tcc" => {
                        let scr = unsafe { mac_check_screen_recording() != 0 };
                        ax_ok = unsafe { mac_check_accessibility() != 0 };
                        send_tcc_dc(&p2p, scr, ax_ok);
                    }
                    _ => {}
                },
                P2pControl::Audio { enabled } => {
                    audio_enabled = enabled;
                    if !enabled {
                        audio_chunker.reset();
                    }
                    unsafe { mac_capture_set_audio(capture.0, if enabled { 1 } else { 0 }) };
                    eprintln!("macos audio enabled={enabled}");
                }
                P2pControl::ModifierMap { meta, alt, control } => {
                    let map = crate::mac_input::ModifierMap::from_names(&meta, &alt, &control);
                    mac_input.set_modifier_map(map);
                    eprintln!("macos modifier_map updated: {map:?}");
                }
                P2pControl::Privacy { enabled } => {
                    privacy_enabled = unsafe {
                        mac_capture_set_privacy(capture.0, if enabled { 1 } else { 0 }) != 0
                    };
                    privacy_p2p_active = privacy_enabled;
                    status(serde_json::json!({
                        "event": "privacy",
                        "enabled": privacy_enabled,
                    }));
                    p2p.send_dc_json(
                        serde_json::json!({
                            "type": "privacy",
                            "enabled": privacy_enabled,
                        })
                        .to_string(),
                    );
                    if enabled && !privacy_enabled {
                        p2p.send_dc_json(
                            serde_json::json!({
                                "type": "notice",
                                "code": "privacy_failed",
                                "message": "隐私屏开启失败（无法确认遮罩窗口已被采集排除），已自动取消以防黑屏",
                            })
                            .to_string(),
                        );
                    }
                }
            }
        }

        // Safety: auto-disable privacy screen if the P2P viewer disconnects.
        if privacy_p2p_active && !p2p.is_connected() {
            privacy_p2p_active = false;
            privacy_enabled = unsafe { mac_capture_set_privacy(capture.0, 0) != 0 };
            status(serde_json::json!({
                "event": "privacy",
                "enabled": privacy_enabled,
            }));
        }
        if privacy_enabled {
            unsafe { mac_pump_runloop() };
        }

        // 3. Pop next encoded H.264 Annex-B frame from VideoToolbox
        let mut out_len: i32 = 0;
        let mut pts_ms: i64 = 0;
        let mut is_key: i32 = 0;
        let rc = unsafe {
            mac_capture_pop_frame(
                capture.0,
                frame_buf.as_mut_ptr(),
                frame_buf.len() as i32,
                &mut out_len,
                &mut pts_ms,
                &mut is_key,
                30,
            )
        };
        if rc == 0 && out_len as usize > frame_buf.len() {
            frame_buf.resize(out_len as usize + 65536, 0);
            continue;
        }
        if rc < 0 {
            anyhow::bail!("macOS capture stream stopped");
        }
        if rc == 1 && out_len > 0 {
            let nal = &frame_buf[..out_len as usize];
            frames_sent += 1;
            if p2p.is_connected() {
                p2p.send_frame(nal, (pts_ms.max(0) as u64) * 90);
            }
            if let Some(ref mut pub_client) = publisher {
                if let Err(e) = pub_client.send_frame(nal, pts_ms) {
                    eprintln!("rtsp send failed: {e:#}");
                    publisher = None;
                }
            } else if last_reconnect.elapsed() > Duration::from_secs(3) {
                last_reconnect = Instant::now();
                if let Ok(p) = Publisher::connect(&args.rtsp_url, args.prefer_udp) {
                    unsafe { mac_capture_force_idr(capture.0) };
                    publisher = Some(p);
                }
            }
        }

        if let Some(ref mut pub_client) = publisher {
            if last_keepalive.elapsed() > Duration::from_secs(20) {
                last_keepalive = Instant::now();
                pub_client.keepalive();
            }
        }

        // 3.5. Drain ScreenCaptureKit system audio (24 kHz mono PCM -> IMA-ADPCM DC packets)
        if audio_enabled {
            if p2p.is_connected() {
                let n = unsafe {
                    mac_capture_pop_audio(
                        capture.0,
                        audio_pcm_buf.as_mut_ptr(),
                        audio_pcm_buf.len() as i32,
                    )
                };
                if n > 0 {
                    for pkt in audio_chunker.push_pcm(&audio_pcm_buf[..n as usize]) {
                        p2p.send_dc_json(pkt);
                    }
                }
            } else {
                // Auto-disable audio capture when P2P viewer disconnects.
                audio_enabled = false;
                audio_chunker.reset();
                unsafe { mac_capture_set_audio(capture.0, 0) };
            }
        }

        // 4. Periodically re-check macOS Accessibility permission so badge auto-recovers
        // (Text + image clipboard sync is handled natively inside p2p.rs via NSPasteboard changeCount.)
        if p2p.is_connected() && last_tcc_poll.elapsed() > Duration::from_secs(3) {
            last_tcc_poll = Instant::now();
            let now_ax = unsafe { mac_check_accessibility() != 0 };
            if now_ax != ax_ok {
                ax_ok = now_ax;
                send_tcc_dc(&p2p, true, ax_ok);
                if ax_ok {
                    p2p.send_dc_json(
                        serde_json::json!({
                            "type": "notice",
                            "code": "tcc_ok",
                            "message": "「辅助功能」权限已生效，现在可以直接用鼠标键盘操控了！",
                        })
                        .to_string(),
                    );
                }
            }
        }

        if p2p.is_connected() && last_dc_stats.elapsed() >= Duration::from_secs(2) {
            let dt = last_dc_stats.elapsed().as_secs_f64();
            last_dc_stats = Instant::now();
            let dc_fps = (frames_sent - last_dc_frames) as f64 / dt;
            last_dc_frames = frames_sent;
            p2p.send_dc_json(
                serde_json::json!({
                    "type": "stats",
                    "actual_fps": (dc_fps * 10.0).round() / 10.0,
                    "target_fps": qos.state.fps,
                    "bitrate_kbps": qos.state.bitrate_kbps,
                    "enc_w": enc_w,
                    "enc_h": enc_h,
                    "capture": "sck",
                    "encoder": "videotoolbox_h264",
                    "idle": false,
                    "power_save": false,
                })
                .to_string(),
            );
        }

        if last_status.elapsed() > Duration::from_secs(5) {
            last_status = Instant::now();
            status(serde_json::json!({
                "event": "status",
                "fps": qos.state.fps,
                "bitrate_kbps": qos.state.bitrate_kbps,
                "enc_w": enc_w,
                "enc_h": enc_h,
                "p2p": p2p.is_connected(),
            }));
        }
    }
}
