//! macOS native streamer backend: ScreenCaptureKit + VideoToolbox H.264
//! + CoreGraphics CGEvent input + RTSP (MediaMTX / relay443) + P2P WebRTC.

use crate::control::{status, Command};
use crate::mac_input::MacInput;
use crate::macos_logic::{self, DisplayChange, DisplaySnapshot, StartupDisplayAction};
use crate::p2p::{P2pControl, P2pHandle};
use crate::permission::{filter_input_events, Mode, Permission};
use crate::qos::Qos;
use crate::rtsp::Publisher;
use crate::scale::{compute_enc_dims, StillPolish};
use crate::{Args, InputEvent};
use std::collections::VecDeque;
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
    fn mac_wake_display() -> i32;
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
    fn mac_capture_refine_last_frame(handle: *mut c_void) -> i32;
    fn mac_capture_pop_frame(
        handle: *mut c_void,
        out_buf: *mut u8,
        out_cap: i32,
        out_len: *mut i32,
        out_pts_ms: *mut i64,
        out_is_key: *mut i32,
        out_queue_sample: *mut MacFrameQueueSample,
        timeout_ms: i32,
    ) -> i32;
    fn mac_capture_stop(handle: *mut c_void);
}

// Private, same-binary bridge ABI; no wire format changes.
#[repr(C)]
#[derive(Default)]
struct MacFrameQueueSample {
    wait_us: u64,
    overflow: u64,
    depth: u32,
}

struct CaptureGuard(*mut c_void);

impl CaptureGuard {
    fn is_active(&self) -> bool {
        !self.0.is_null()
    }

    fn stop(&mut self) {
        if !self.0.is_null() {
            unsafe { mac_capture_stop(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

fn wake_display() -> bool {
    unsafe { mac_wake_display() != 0 }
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

fn snapshot(d: &MacDisplayInfo) -> DisplaySnapshot {
    DisplaySnapshot {
        display_id: d.display_id,
        pixel_w: d.pixel_w,
        pixel_h: d.pixel_h,
        is_primary: d.is_primary != 0,
    }
}

/// 在新采集引擎上恢复音频与隐私屏状态（热切显示器/重建后的统一恢复入口）。
fn restore_stream_state(handle: *mut c_void, audio_enabled: bool, privacy_enabled: &mut bool) {
    if audio_enabled {
        unsafe { mac_capture_set_audio(handle, 1) };
    }
    if *privacy_enabled {
        *privacy_enabled = unsafe { mac_capture_set_privacy(handle, 1) != 0 };
    }
}

/// 应用采集/编码参数；节能降帧期间以 IDLE_FPS 为准，避免 QoS 调整把帧率改回目标值。
/// 重建成功后的新引擎同样走这里，保证降帧状态在重建后不丢失。
unsafe fn apply_stream_params(capture: &CaptureGuard, qos: &Qos, idle_throttled: bool) {
    let fps = macos_logic::effective_fps(qos.state.fps, idle_throttled);
    mac_capture_set_params(capture.0, fps as i32, qos.state.bitrate_kbps as i32);
}

/// 重建采集引擎（SCStream 停止 / 显示器拓扑变化后的自动恢复入口）。
/// 调用前调用方须已停止旧引擎。当前显示器仍在则沿用；已消失则退回主显示器。
/// 成功时恢复音频/隐私屏并刷新显示器列表；失败返回 Err 由调用方退避重试。
fn rebuild_capture(
    cur_disp: &mut MacDisplayInfo,
    displays: &mut Vec<MacDisplayInfo>,
    max_width: u32,
    qos: &Qos,
    audio_enabled: bool,
    privacy_enabled: &mut bool,
) -> anyhow::Result<(CaptureGuard, u32, u32)> {
    let now_displays = list_displays();
    if now_displays.is_empty() {
        // 合盖/睡眠过渡态没有任何活动显示器：稍后重试，不误报
        anyhow::bail!("no active displays (可能处于合盖/睡眠过渡态)");
    }
    let next = now_displays
        .iter()
        .find(|d| d.display_id == cur_disp.display_id)
        .unwrap_or_else(|| now_displays.first().expect("checked non-empty"));
    let (capture, w, h) = start_capture(next, max_width, qos.state.fps, qos.state.bitrate_kbps)?;
    restore_stream_state(capture.0, audio_enabled, privacy_enabled);
    *cur_disp = *next;
    *displays = now_displays;
    Ok((capture, w, h))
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

    let mut max_width = args.max_width;
    let mut qos = Qos::new(
        args.bitrate_kbps,
        args.fps,
        args.max_bitrate_kbps,
        args.max_fps,
    );

    let mut pending_cmds: VecDeque<Command> = VecDeque::new();
    let startup_begin = Instant::now();
    let mut last_startup_wake: Option<Instant> = None;
    let mut waited_for_display = false;
    let (mut displays, mut cur_disp, mut capture, mut enc_w, mut enc_h) = loop {
        let current_displays = list_displays();
        if !current_displays.is_empty() {
            let disp = current_displays[0];
            match start_capture(&disp, max_width, qos.state.fps, qos.state.bitrate_kbps) {
                Ok((cap, w, h)) => {
                    if waited_for_display {
                        eprintln!(
                            "macos startup: display woke up after {:.1}s; capture started on display id={}",
                            startup_begin.elapsed().as_secs_f32(),
                            disp.display_id
                        );
                    }
                    break (current_displays, disp, cap, w, h);
                }
                Err(e) => {
                    let err_str = format!("{e:#}");
                    if !macos_logic::is_no_active_display_error(&err_str) {
                        return Err(e);
                    }
                    if !waited_for_display {
                        eprintln!(
                            "macos startup: SCDisplay not ready yet ({err_str}), waiting to retry"
                        );
                    }
                }
            }
        }

        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, Command::Stop) {
                return Ok(());
            }
            pending_cmds.push_back(cmd);
        }

        let since_wake = last_startup_wake.map(|t| t.elapsed());
        match macos_logic::plan_startup_display_wait(startup_begin.elapsed(), since_wake) {
            StartupDisplayAction::WakeAndRetry(sleep_dur) => {
                let ok = wake_display();
                last_startup_wake = Some(Instant::now());
                if !waited_for_display {
                    eprintln!(
                        "macos startup: no active displays, declared user activity to wake (ok={ok}); retrying up to {}s",
                        macos_logic::STARTUP_DISPLAY_WAIT.as_secs()
                    );
                    waited_for_display = true;
                } else {
                    eprintln!(
                        "macos startup: still no active displays after {:.1}s, re-poking wake (ok={ok})",
                        startup_begin.elapsed().as_secs_f32()
                    );
                }
                std::thread::sleep(sleep_dur);
            }
            StartupDisplayAction::Retry(sleep_dur) => {
                std::thread::sleep(sleep_dur);
            }
            StartupDisplayAction::Fail => {
                eprintln!(
                    "macos startup: no active displays after {:.1}s wait; giving up",
                    startup_begin.elapsed().as_secs_f32()
                );
                anyhow::bail!("{}", macos_logic::DISPLAY_ASLEEP_STARTUP_ERROR);
            }
        }
    };
    let mut active_idx = 0usize;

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

    let permission = Permission::new(args.remote_capability, args.remote_mode);
    let (input_tx, input_rx) = mpsc::channel::<Vec<InputEvent>>();
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<P2pControl>();
    let p2p = P2pHandle::spawn(input_tx, ctrl_tx, permission.clone());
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

    let mut frame_buf = vec![0u8; 4 * 1024 * 1024];
    let mut audio_pcm_buf = vec![0i16; 4096];
    let mut audio_enabled = false;
    let mut audio_chunker = crate::audio::AudioChunker::new();
    let mut privacy_enabled = false;
    let mut privacy_p2p_active = false;
    let mut last_status = Instant::now();
    let mut last_dc_stats = Instant::now();
    let mut encoded_queue = crate::video_queue::QueueWindow::default();
    let mut encoded_queue_buffer_drops: u64 = 0;
    let mut frames_sent: u64 = 0;
    let mut last_dc_frames: u64 = 0;
    let mut last_reconnect = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut last_tcc_poll = Instant::now();
    let mut power_save = true;
    let mut last_input = Instant::now();
    let mut last_frame_change = Instant::now();
    let mut idle_throttled = false;
    let mut still_polish = StillPolish::new(Instant::now());
    let mut pending_polish_frames: u8 = 0;
    let mut was_p2p_connected = false;
    let mut need_rebuild = false;
    let mut rebuild_attempt: u32 = 0;
    let mut next_rebuild_at: Option<Instant> = None;
    let mut last_rebuild_wake: Option<Instant> = None;
    let mut last_rebuild_log: Option<Instant> = None;
    let mut suppressed_rebuild_logs: u32 = 0;
    let mut last_topology_poll = Instant::now();

    loop {
        // 1. Drain stdin control commands (including any buffered during startup wake wait)
        while let Some(cmd) = pending_cmds.pop_front().or_else(|| rx.try_recv().ok()) {
            match cmd {
                Command::Stop => return Ok(()),
                Command::Lag { ms } => {
                    let (bwe_bps, loss_pct) = if p2p.is_connected() {
                        (
                            p2p.bwe_snapshot().map(|b| b.estimated_bps),
                            p2p.net_feedback().and_then(|f| f.loss_pct),
                        )
                    } else {
                        (None, None)
                    };
                    if let Some(st) = qos.on_sample(ms, bwe_bps, loss_pct) {
                        unsafe { apply_stream_params(&capture, &qos, idle_throttled) };
                        p2p.set_bwe_target(0, qos.max_bitrate() as u64);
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
                    mode,
                    capability,
                } => {
                    if mode.is_some() || capability.is_some() {
                        let (m, cap) = permission.update(
                            Mode::parse(capability.as_deref()),
                            Mode::parse(mode.as_deref()),
                        );
                        eprintln!(
                            "permission mode={} capability={}",
                            m.as_str(), cap.as_str());
                        status(serde_json::json!({
                            "event": "mode",
                            "mode": m.as_str(),
                            "capability": cap.as_str(),
                        }));
                    }
                    let st = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    let desired_bwe = if qos.manual { st.bitrate_kbps } else { qos.max_bitrate() };
                    p2p.set_bwe_target(0, desired_bwe as u64);
                    if let Some(mw) = new_mw {
                        if mw != max_width {
                            max_width = mw;
                            capture.stop();
                            match start_capture(&cur_disp, max_width, st.fps, st.bitrate_kbps) {
                                Ok((c, w, h)) => {
                                    capture = c;
                                    enc_w = w;
                                    enc_h = h;
                                    still_polish.reset(Instant::now());
                                    pending_polish_frames = 0;
                                    restore_stream_state(
                                        capture.0,
                                        audio_enabled,
                                        &mut privacy_enabled,
                                    );
                                }
                                Err(e) => {
                                    // 重建失败不退出进程：置位后由主循环退避重试恢复
                                    eprintln!("max_width={max_width} rebuild failed: {e:#}");
                                    need_rebuild = true;
                                    next_rebuild_at = None;
                                }
                            }
                        }
                    }
                    unsafe { apply_stream_params(&capture, &qos, idle_throttled) };
                    status(serde_json::json!({
                        "event": "status",
                        "fps": st.fps,
                        "bitrate_kbps": st.bitrate_kbps,
                        "enc_w": enc_w,
                        "enc_h": enc_h,
                    }));
                }
                Command::Input { events } => {
                    let events = filter_input_events(
                        events, permission.mode());
                    mac_input.apply_with_offset(
                        &events,
                        cur_disp.origin_x as f64,
                        cur_disp.origin_y as f64,
                    );
                    last_input = Instant::now();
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
            qos.reset_bwe_state();
            let desired_bwe = if qos.manual { qos.state.bitrate_kbps } else { qos.max_bitrate() };
            p2p.set_bwe_target(0, desired_bwe as u64);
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
        if p2p.take_keyframe_request(true) {
            unsafe { mac_capture_force_idr(capture.0) };
        }
        while let Ok(events) = input_rx.try_recv() {
            mac_input.apply_with_offset(
                &events,
                cur_disp.origin_x as f64,
                cur_disp.origin_y as f64,
            );
            last_input = Instant::now();
        }
        while let Ok(ctrl) = ctrl_rx.try_recv() {
            match ctrl {
                P2pControl::Config {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width: new_mw,
                    power_save: ps_opt,
                } => {
                    if let Some(ps) = ps_opt {
                        // 开关只改状态；降帧/恢复的瞬时切换由主循环按静止判定统一处理
                        power_save = ps;
                        eprintln!("macos power_save={power_save}");
                    }
                    let st = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    let desired_bwe = if qos.manual { st.bitrate_kbps } else { qos.max_bitrate() };
                    p2p.set_bwe_target(0, desired_bwe as u64);
                    if let Some(mw) = new_mw {
                        if mw != max_width {
                            max_width = mw;
                            capture.stop();
                            match start_capture(&cur_disp, max_width, st.fps, st.bitrate_kbps) {
                                Ok((c, w, h)) => {
                                    capture = c;
                                    enc_w = w;
                                    enc_h = h;
                                    still_polish.reset(Instant::now());
                                    pending_polish_frames = 0;
                                    restore_stream_state(
                                        capture.0,
                                        audio_enabled,
                                        &mut privacy_enabled,
                                    );
                                }
                                Err(e) => {
                                    eprintln!("max_width={max_width} rebuild failed: {e:#}");
                                    need_rebuild = true;
                                    next_rebuild_at = None;
                                }
                            }
                        }
                    }
                    unsafe { apply_stream_params(&capture, &qos, idle_throttled) };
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
                                still_polish.reset(Instant::now());
                                pending_polish_frames = 0;
                                restore_stream_state(
                                    capture.0,
                                    audio_enabled,
                                    &mut privacy_enabled,
                                );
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
                                // 旧引擎已停且新引擎启动失败：交给主循环退避重建
                                need_rebuild = true;
                                next_rebuild_at = None;
                            }
                        }
                    }
                }
                P2pControl::Action { name } => match name.as_str() {
                    "lock_screen" if permission.allows_control() => {
                        mac_input.lock_workstation()
                    }
                    "release_mods" if permission.allows_control() => {
                        mac_input.release_modifiers()
                    }
                    "open_tcc_accessibility" if permission.allows_control() => {
                        let _ = open_tcc_pane("accessibility");
                    }
                    "open_tcc_screen_recording"
                        if permission.allows_control() => {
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
                    if !permission.allows_control() {
                        eprintln!("modifier_map denied in watch mode");
                        continue;
                    }
                    let map = crate::mac_input::ModifierMap::from_names(&meta, &alt, &control);
                    mac_input.set_modifier_map(map);
                    eprintln!("macos modifier_map updated: {map:?}");
                }
                P2pControl::Privacy { enabled } => {
                    if !permission.allows_control() {
                        eprintln!("privacy denied in watch mode");
                        continue;
                    }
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

        // 采集引擎停止（显示器睡眠/重配/插拔/驱动重置等）或拓扑巡检判定需要重建时，
        // 自动重建 SCStream + VTCompressionSession；无活动显示器时尝试唤醒并退避重试
        // （日志降频、不阻塞主循环），不退出进程。
        if need_rebuild && next_rebuild_at.map_or(true, |t| Instant::now() >= t) {
            // 拓扑变化路径下旧流可能仍在：先停再建；rc<0 路径为无害空操作
            capture.stop();
            match rebuild_capture(
                &mut cur_disp,
                &mut displays,
                max_width,
                &qos,
                audio_enabled,
                &mut privacy_enabled,
            ) {
                Ok((c, w, h)) => {
                    let attempts_used = rebuild_attempt;
                    capture = c;
                    enc_w = w;
                    enc_h = h;
                    still_polish.reset(Instant::now());
                    pending_polish_frames = 0;
                    rebuild_attempt = 0;
                    need_rebuild = false;
                    next_rebuild_at = None;
                    last_rebuild_wake = None;
                    last_rebuild_log = None;
                    suppressed_rebuild_logs = 0;
                    active_idx = displays
                        .iter()
                        .position(|d| d.display_id == cur_disp.display_id)
                        .unwrap_or(0);
                    // 新引擎按当前节能状态应用帧率，避免重建后丢降帧状态
                    unsafe { apply_stream_params(&capture, &qos, idle_throttled) };
                    send_monitors_dc(&p2p, &displays, active_idx);
                    if p2p.is_connected() {
                        p2p.send_dc_json(
                            serde_json::json!({
                                "type": "notice",
                                "code": "display_rebuilt",
                                "message": "显示器配置变化，画面已自动恢复推流",
                            })
                            .to_string(),
                        );
                    }
                    status(serde_json::json!({
                        "event": "status",
                        "fps": qos.state.fps,
                        "bitrate_kbps": qos.state.bitrate_kbps,
                        "enc_w": enc_w,
                        "enc_h": enc_h,
                        "p2p": p2p.is_connected(),
                    }));
                    eprintln!(
                        "macos capture rebuilt (after {attempts_used} failed attempts): display id={} {}x{} -> {}x{}",
                        cur_disp.display_id, cur_disp.pixel_w, cur_disp.pixel_h, enc_w, enc_h
                    );
                }
                Err(e) => {
                    rebuild_attempt = rebuild_attempt.saturating_add(1);
                    let err_str = format!("{e:#}");
                    let no_displays = macos_logic::is_no_active_display_error(&err_str);
                    let mut woke_note = "";
                    if macos_logic::should_wake_on_rebuild(
                        no_displays,
                        last_rebuild_wake.map(|t| t.elapsed()),
                    ) {
                        let ok = wake_display();
                        last_rebuild_wake = Some(Instant::now());
                        woke_note = if ok {
                            "; wake_display=ok"
                        } else {
                            "; wake_display=err"
                        };
                    }
                    let backoff = macos_logic::rebuild_backoff(rebuild_attempt);
                    next_rebuild_at = Some(Instant::now() + backoff);
                    if macos_logic::should_log_rebuild_failure(
                        rebuild_attempt,
                        last_rebuild_log.map(|t| t.elapsed()),
                    ) {
                        if suppressed_rebuild_logs > 0 {
                            eprintln!(
                                "macos capture rebuild failed (attempt {rebuild_attempt}, {suppressed_rebuild_logs} suppressed): {err_str}{woke_note}; retry in {backoff:?}"
                            );
                        } else {
                            eprintln!(
                                "macos capture rebuild failed (attempt {rebuild_attempt}): {err_str}{woke_note}; retry in {backoff:?}"
                            );
                        }
                        suppressed_rebuild_logs = 0;
                        last_rebuild_log = Some(Instant::now());
                    } else {
                        suppressed_rebuild_logs = suppressed_rebuild_logs.saturating_add(1);
                    }
                }
            }
        }

        // 静止节能（对齐 Windows 端）：P2P 已连接且 1.5s 内无键鼠输入、无画面变化
        // 即降到 2fps；任一恢复条件成立瞬间回到目标帧率并补一个关键帧。
        if capture.is_active() {
            let now_idle = macos_logic::idle_throttled(
                power_save,
                p2p.is_connected(),
                last_input.elapsed(),
                last_frame_change.elapsed(),
            );
            if now_idle != idle_throttled {
                idle_throttled = now_idle;
                let fps = macos_logic::effective_fps(qos.state.fps, idle_throttled);
                eprintln!("macos idle_throttled={idle_throttled} fps={fps}");
                unsafe {
                    mac_capture_set_params(capture.0, fps as i32, qos.state.bitrate_kbps as i32);
                    if !idle_throttled {
                        // 长时间无帧后恢复推流，补关键帧让浏览器解码器立即重同步
                        mac_capture_force_idr(capture.0);
                    }
                }
            }
        }

        // 3. Pop next encoded H.264 Annex-B frame from VideoToolbox
        if !capture.is_active() {
            // 等待下次退避重建期间短休眠，避免空转且保持 stdin/P2P 响应
            std::thread::sleep(Duration::from_millis(30));
        } else {
            let mut out_len: i32 = 0;
            let mut pts_ms: i64 = 0;
            let mut is_key: i32 = 0;
            let mut queue_sample = MacFrameQueueSample::default();
            let rc = unsafe {
                mac_capture_pop_frame(
                    capture.0,
                    frame_buf.as_mut_ptr(),
                    frame_buf.len() as i32,
                    &mut out_len,
                    &mut pts_ms,
                    &mut is_key,
                    &mut queue_sample,
                    30,
                )
            };
            if queue_sample.depth > 0 {
                encoded_queue.record_wait(Duration::from_micros(queue_sample.wait_us));
                encoded_queue.record_load(queue_sample.depth as usize);
                encoded_queue.record_drops(queue_sample.overflow);
            }
            if rc == 0 && out_len as usize > frame_buf.len() {
                // Bridge retains the oversized frame at queue head; resize and retry immediately.
                frame_buf.resize(out_len as usize + 65536, 0);
                continue;
            }
            if rc == 0 {
                // Screen is quiet (SCStream emits no frames when static): emit up to 2
                // still-frame polish passes so VideoToolbox refines text edge residuals.
                let now = Instant::now();
                if still_polish.should_polish(now) {
                    still_polish.mark_polished(now);
                    if unsafe { mac_capture_refine_last_frame(capture.0) } != 0 {
                        pending_polish_frames = pending_polish_frames.saturating_add(1);
                    }
                }
            }
            if rc < 0 && !need_rebuild {
                // SCStream 已停止（显示器睡眠/重配/插拔/驱动重置等）：不退出进程，自动重建
                eprintln!("macOS capture stream stopped; scheduling rebuild");
                still_polish.reset(Instant::now());
                pending_polish_frames = 0;
                need_rebuild = true;
                next_rebuild_at = None;
            }
            if rc == 1 && out_len > 0 {
                let now = Instant::now();
                if pending_polish_frames > 0 {
                    // Synthetic refinement frame: do not disturb idle power-save window.
                    pending_polish_frames -= 1;
                } else {
                    // SCStream 仅在画面内容变化时派发帧：帧到达即视为画面变化（节能恢复依据）
                    last_frame_change = now;
                    still_polish.on_real_frame(now);
                }
                let nal = &frame_buf[..out_len as usize];
                frames_sent += 1;
                let p2p_now = p2p.is_connected();
                if p2p_now {
                    p2p.send_frame(nal, (pts_ms.max(0) as u64) * 90);
                    was_p2p_connected = true;
                } else {
                    if was_p2p_connected {
                        was_p2p_connected = false;
                        unsafe { mac_capture_force_idr(capture.0) };
                    }
                    // Only publish over RTSP when P2P is not active (saves ~50% uplink bandwidth,
                    // matching Windows session.rs send_resilient).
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

        // 显示器拓扑巡检（每 2s，CG 查询开销可忽略）：插拔外接屏、分辨率变化、
        // 合盖唤醒后自动对齐采集目标；列表为空的过渡态保留现有流。
        if !need_rebuild && last_topology_poll.elapsed() >= Duration::from_secs(2) {
            last_topology_poll = Instant::now();
            let displays_now = list_displays();
            let snaps: Vec<DisplaySnapshot> = displays_now.iter().map(snapshot).collect();
            match macos_logic::plan_display_change(snapshot(&cur_disp), &snaps) {
                DisplayChange::Keep | DisplayChange::WaitEmpty => {}
                DisplayChange::Rebuild | DisplayChange::SwitchTo(_) => {
                    eprintln!("macos display topology changed; scheduling rebuild");
                    need_rebuild = true;
                    next_rebuild_at = None;
                }
            }
        }

        if p2p.is_connected() && last_dc_stats.elapsed() >= Duration::from_secs(2) {
            let dt = last_dc_stats.elapsed().as_secs_f64();
            last_dc_stats = Instant::now();
            let dc_fps = (frames_sent - last_dc_frames) as f64 / dt;
            last_dc_frames = frames_sent;
            let p2p_timing = p2p.p2p_timing_stats();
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
                    "idle": idle_throttled,
                    "power_save": power_save,
                    "bwe": p2p.bwe_snapshot().map(crate::p2p::BweSnapshot::to_json),
                    "pacer": p2p.pacer_snapshot().map(crate::p2p::PacerSnapshot::to_json),
                    "downgrade_reason": qos.last_reason_str(),
                    "frame_timing": serde_json::json!({
                        "clock": "sender_monotonic",
                        "sample_stride": crate::frame_metrics::DEFAULT_SAMPLE_STRIDE,
                        "window_capacity": crate::frame_metrics::DEFAULT_WINDOW_CAPACITY,
                        "capture_wait_ms": serde_json::Value::Null,
                        "encode_ms": serde_json::Value::Null,
                        "queue_wait_ms": p2p_timing.queue_wait_ms.map(crate::frame_metrics::StageStats::to_json),
                        "tx_interval_ms": p2p_timing.tx_interval_ms.map(crate::frame_metrics::StageStats::to_json),
                        "tx_pace_ms": p2p_timing.tx_pace_ms.map(crate::frame_metrics::StageStats::to_json),
                        "pts_drift_ms": p2p_timing.pts_drift_ms.map(crate::frame_metrics::StageStats::to_json),
                    }),
                })
                .to_string(),
            );
        }

        if last_status.elapsed() >= crate::video_queue::LOG_INTERVAL {
            last_status = Instant::now();
            let window = std::mem::take(&mut encoded_queue);
            let short = std::mem::take(&mut encoded_queue_buffer_drops);
            if let Some(line) = window.summary("mac_encoded", "pop_depth_peak", 8) {
                eprintln!("{line} output_buffer_drops={short}");
            }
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
