//! Windows streaming session: capture/encode loop, control dispatch,
//! P2P + RTSP resilient delivery, keepalive, and telemetry reporting.

use crate::capture::{
    apply_qos, build_capture, is_transient_capture_wait, CaptureSetup, make_hwram_encoder,
    probe_hwcodec,
};
use crate::control::{status, Command};
use crate::input::InputEvent;
use crate::scale::{compute_enc_dims, sample_frame_hash, scale_i420, scale_nv12, StallAction, StallWatchdog, StillPolish};
use crate::win_display;
use crate::win_logic::{self, DisplayBlockKind};
use crate::permission::{filter_input_events, Mode, Permission};
use crate::{audio, input, p2p, privacy, qos, rtsp, scale, wgc, Args};
use scrap::codec::base_bitrate;
use scrap::TraitCapturer;
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// 启动构建结果：采集就绪，或唤醒等待期间收到 Stop（优雅退出）。
enum StartupBuild {
    Ready(CaptureSetup),
    Stopped,
}

/// 启动阶段构建采集器：首次失败时按「锁屏 / 显示器睡眠 / 其他」分类处理。
/// - 锁屏（安全桌面）：不唤醒、不空等，直接返回大白话错误；
/// - 显示器睡眠/无活动输出：进入最多 10s 唤醒等待循环（每 3s 唤醒一次、
///   每 300ms 重试，对齐 macOS 0.1.37），期间收 Stop 立即退出、
///   其他控制命令缓冲到 pending_cmds 由主循环回放；
/// - 其他致命错误（如无硬件编码器）：保持原错误立即返回，不空等 10s
///   延迟 agent.ps1 的 ffmpeg 回退。
fn startup_build_capture(
    args: &Args,
    probe: std::thread::JoinHandle<()>,
    rx: &mpsc::Receiver<Command>,
    pending_cmds: &mut VecDeque<Command>,
) -> anyhow::Result<StartupBuild> {
    if let Ok(setup) = build_capture(args, Some(probe), false) {
        return Ok(StartupBuild::Ready(setup));
    }
    let err = match build_capture(args, None, false) {
        Ok(setup) => return Ok(StartupBuild::Ready(setup)),
        Err(e) => e,
    };
    let msg = format!("{err:#}");
    let (secure, diag) = win_display::check_secure_desktop();
    eprintln!(
        "startup build_capture failed ({msg}); secure={secure} ({diag})"
    );
    match win_logic::classify_startup_failure(&msg, secure) {
        DisplayBlockKind::SecureDesktop => {
            // 锁屏时不发唤醒脉冲，直接返回大白话错误
            return Err(anyhow::anyhow!(win_logic::SECURE_DESKTOP_STARTUP_ERROR));
        }
        DisplayBlockKind::Fatal => return Err(err),
        // 显示器睡眠（含输出未就绪的过渡态）：进入唤醒等待循环
        _ => {}
    }
    let begin = Instant::now();
    let mut last_wake: Option<Instant> = None;
    loop {
        if let Ok(setup) = build_capture(args, None, false) {
            eprintln!(
                "startup: display woke up after {:.1}s; capture started",
                begin.elapsed().as_secs_f32()
            );
            return Ok(StartupBuild::Ready(setup));
        }
        // 等待期间保持控制通道响应：Stop 立即退出，其他命令缓冲回放
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, Command::Stop) {
                eprintln!("stop command received during startup display wait");
                return Ok(StartupBuild::Stopped);
            }
            pending_cmds.push_back(cmd);
        }
        let since_wake = last_wake.map(|t| t.elapsed());
        match win_logic::plan_startup_display_wait(begin.elapsed(), since_wake) {
            win_logic::StartupDisplayAction::WakeAndRetry(dur) => {
                let ok = win_display::wake_display();
                last_wake = Some(Instant::now());
                eprintln!(
                    "startup: display likely asleep ({:.1}s elapsed), wake_display={ok}; retrying up to {}s",
                    begin.elapsed().as_secs_f32(),
                    win_logic::STARTUP_DISPLAY_WAIT.as_secs()
                );
                std::thread::sleep(dur);
            }
            win_logic::StartupDisplayAction::Retry(dur) => {
                std::thread::sleep(dur);
            }
            win_logic::StartupDisplayAction::Fail => {
                eprintln!(
                    "startup: display still asleep after {:.1}s; giving up",
                    begin.elapsed().as_secs_f32()
                );
                return Err(anyhow::anyhow!(win_logic::DISPLAY_ASLEEP_STARTUP_ERROR));
            }
        }
    }
}

/// RAII guard raising Windows kernel timer resolution from the default
/// 15.625 ms tick to 1 ms while a streaming session is active.
///
/// Without this, Winsock `SO_RCVTIMEO` (1..5 ms), WGC `sleep(2ms)`, and
/// capture `frame_deadline` sleeps all quantize to 15.6 ms ticks, causing
/// jerky frame cadence and severe RTP packet-spread latency.
struct WinTimerPeriodGuard(bool);

impl WinTimerPeriodGuard {
    fn acquire() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uPeriod: u32) -> u32;
        }
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self(ok)
    }
}

impl Drop for WinTimerPeriodGuard {
    fn drop(&mut self) {
        if self.0 {
            #[link(name = "winmm")]
            extern "system" {
                fn timeEndPeriod(uPeriod: u32) -> u32;
            }
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

pub fn run(args: &Args, rx: mpsc::Receiver<Command>) -> anyhow::Result<()> {
    let _timer_guard = WinTimerPeriodGuard::acquire();
    let secure_bridge = crate::secure_desktop::SecureBridge::start();
    let mut start_secure = false;
    if win_display::check_secure_desktop().0 {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if secure_bridge.is_secure() {
                start_secure = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // Probe (child process, slow) in parallel with display
    // enumeration; join before encoder creation needs config.
    let probe = std::thread::spawn(probe_hwcodec);
    // 启动唤醒等待期间收到的非 Stop 控制命令先缓冲，构建完成后由主循环回放
    let mut pending_cmds: VecDeque<Command> = VecDeque::new();
    let initial_setup: Option<CaptureSetup> = if start_secure {
        // 锁屏启动仍要等硬件编码器探测完成，否则 HwRamEncoder 配置为空会失败。
        let _ = probe.join();
        None
    } else {
        match startup_build_capture(args, probe, &rx, &mut pending_cmds) {
            Ok(StartupBuild::Ready(setup)) => Some(setup),
            // 等待唤醒期间收到 Stop：与主循环 Stop 行为一致，优雅退出
            Ok(StartupBuild::Stopped) => return Ok(()),
            Err(e) => return Err(e),
        }
    };
    let (
        mut capturer,
        mut encoder,
        mut encoder_name,
        _display_name,
        mut real_w,
        mut real_h,
        mut w,
        mut h,
        mut base,
    ) = match initial_setup {
        Some((c, enc, name, display_name, rw, rh, nw, nh, nb)) => (
            Some(c),
            enc,
            name,
            display_name,
            rw,
            rh,
            nw,
            nh,
            nb,
        ),
        None => {
            let rw = (args.width as usize).max(2);
            let rh = (args.height as usize).max(2);
            let nw = rw & !1;
            let nh = rh & !1;
            let nb = base_bitrate(nw as u32, nh as u32).max(1);
            let quality = args.bitrate_kbps as f32 / nb as f32;
            let (enc, name) = make_hwram_encoder(nw, nh, quality)?;
            (None, enc, name, "secure-desktop".to_string(), rw, rh, nw, nh, nb)
        }
    };
    let publisher = rtsp::Publisher::connect(&args.rtsp_url, args.prefer_udp)
        .map_err(|e| anyhow::anyhow!("rtsp publish connect: {e:#}"))?;
    let mut publisher = Some(publisher);
    let mut next_reconnect = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut send_err: u64 = 0;
    let mut consecutive_capture_err: u32 = 0;
    let mut rebuilds_without_frame: u32 = 0;
    let mut use_gdi = false;
    let mut wgc: Option<wgc::WgcCapturer> = None;
    let mut capture_mode: &'static str = if start_secure { "secure" } else { "dxgi" };
    // Downscale encode (max-width < native) must capture via WGC:
    // the DXGI frame.to() conversion targets the encoder-sized
    // yuvfmt, so every frame failed conversion/encode and the
    // viewer stayed black at 0fps (0.1.45 first cut, 2026-12-24).
    // WGC BGRA -> scaled NV12 is the proven downscale path.
    if !start_secure && (w < real_w || h < real_h) {
        match wgc::WgcCapturer::new_primary() {
            Ok(wc) => {
                real_w = wc.width;
                real_h = wc.height;
                eprintln!(
                    "downscale {real_w}x{real_h} -> {w}x{h}: capturing via WGC"
                );
                wgc = Some(wc);
                capture_mode = "wgc";
            }
            Err(e) => {
                eprintln!("downscale WGC unavailable ({e:#}); staying on DXGI");
            }
        }
    }    let mut cur_max_width: usize = args.max_width as usize;
    let mut privacy = privacy::PrivacyScreen::new();
    let mut privacy_p2p_active = false;
    let mut monitors = wgc::list_monitors();
    let mut active_monitor_idx: usize = 0;
    let origin_x = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(
        monitors.first().map(|m| m.x).unwrap_or(0),
    ));
    let origin_y = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(
        monitors.first().map(|m| m.y).unwrap_or(0),
    ));
    let mut secure_notice_sent = false;
    let mut asleep_notice_sent = false;
    let mut last_rebuild_wake: Option<Instant> = None;
    let mut last_rebuild_log: Option<Instant> = None;
    let mut last_local_rebuild_log: Option<Instant> = None;
    let mut power_save = true;
    let mut last_frame_hash: u64 = 0;
    let mut last_frame_change = Instant::now();
    let last_input_at = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start_epoch = Instant::now();
    let mut secure_source_active = start_secure;
    let mut need_local_rebuild = false;
    let mut secure_unavailable_sent = false;
    let mut last_secure_unavailable_at: Option<Instant> = None;
    let mut last_dc_stats = Instant::now();
    let mut last_dc_frames: u64 = 0;
    let mut idle_throttled = false;
    let mut qos = qos::Qos::new(
        args.bitrate_kbps,
        args.fps,
        args.max_bitrate_kbps,
        args.max_fps,
    );
    status(serde_json::json!({
        "event": "started",
        "encoder": encoder_name,
        "transport": publisher.as_ref().map(|p| p.transport_name()).unwrap_or("none"),
        "real_w": real_w, "real_h": real_h,
        "width": w, "height": h,
        "fps": qos.state.fps, "bitrate_kbps": qos.state.bitrate_kbps,
    }));

    let start = Instant::now();
    let mut yuv: Vec<u8> = Vec::new();
    let mut scaled_yuv: Vec<u8> = Vec::new();
    let mut mid: Vec<u8> = Vec::new();
    struct InputGuard {
        tx: Option<mpsc::Sender<Vec<InputEvent>>>,
        handle: Option<std::thread::JoinHandle<()>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for InputGuard {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            drop(self.tx.take());
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let permission = Permission::new(args.remote_capability, args.remote_mode);
    let (input_tx, input_rx) = mpsc::channel::<Vec<InputEvent>>();
    let inp_ox = std::sync::Arc::clone(&origin_x);
    let inp_oy = std::sync::Arc::clone(&origin_y);
    let inp_ts = std::sync::Arc::clone(&last_input_at);
    let inp_bridge = secure_bridge.clone();
    let inp_permission = permission.clone();
    let input_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let inp_stop = input_stop.clone();
    let input_handle = std::thread::spawn(move || {
        let mut enigo = enigo::Enigo::new();
        let mut was_secure = false;
        let mut secure_input_logged = false;
        loop {
            if inp_stop.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let events = match input_rx.recv_timeout(Duration::from_millis(80)) {
                Ok(ev) => ev,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if inp_stop.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            // 模式可能在事件排队后才切到观看，因此出队时再按当前权限过滤一次。
            let events = filter_input_events(events, inp_permission.mode());
            if events.is_empty() {
                continue;
            }
            inp_ts.store(
                start_epoch.elapsed().as_millis() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            let is_secure = inp_bridge.is_secure();
            if is_secure != was_secure {
                if was_secure {
                    // worker 在退出安全线程时会释放全部键鼠；普通桌面只需释放修饰键。
                    input::release_modifiers(&mut enigo);
                } else {
                    input::release_modifiers(&mut enigo);
                }
                was_secure = is_secure;
            }
            let ox = inp_ox.load(std::sync::atomic::Ordering::Relaxed);
            let oy = inp_oy.load(std::sync::atomic::Ordering::Relaxed);
            if is_secure {
                if !secure_input_logged {
                    secure_input_logged = true;
                    let kinds: Vec<&str> = events.iter().take(4).map(|e| e.kind.as_str()).collect();
                    eprintln!("secure input first batch events={} kinds={kinds:?}", events.len());
                }
                if !inp_bridge.send_input(&events) {
                    eprintln!("secure input not delivered (helper unavailable or not locked)");
                }
            } else {
                input::apply_with_offset(&mut enigo, &events, ox, oy);
            }
        }
        input::release_modifiers(&mut enigo);
    });
    let (p2p_ctrl_tx, p2p_ctrl_rx) = mpsc::channel::<p2p::P2pControl>();
    let p2p = p2p::P2pHandle::spawn(
        input_tx.clone(), p2p_ctrl_tx, permission.clone());
    let audio_guard = audio::AudioGuard::spawn(p2p.clone());
    let input_guard = InputGuard {
        tx: Some(input_tx),
        handle: Some(input_handle),
        stop: input_stop,
    };
    let mut last_status = Instant::now();
    let mut frames: u64 = 0;
    let mut captured: u64 = 0;
    let mut would_block: u64 = 0;
    let mut encode_err: u64 = 0;
    let mut encode_ms_total: u64 = 0;
    let mut capture_ms_total: u64 = 0;
    let mut frame_metrics = crate::frame_metrics::FrameMetrics::default();
    let mut last_frames: u64 = 0;
    let mut repeat_counter: u32 = 0;
    let mut still_polish = StillPolish::new(Instant::now());
    let mut last_idr_nudge = Instant::now() - Duration::from_secs(5);
    let mut stall_wd = StallWatchdog::new(Instant::now());
    let mut wd_prev_frames: u64 = 0;
    let mut wd_captured_at_emit: u64 = 0;
    let mut last_still_keepalive = Instant::now();
    let mut rtsp_h264 = rtsp::H264StreamState::default();

    loop {
        // Drain control commands without blocking capture.
        // 启动唤醒等待期间缓冲的非 Stop 命令排在最前回放。
        loop {
            let cmd = if let Some(c) = pending_cmds.pop_front() {
                Some(c)
            } else {
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        eprintln!("control channel closed");
                        return Ok(());
                    }
                }
            };
            let Some(cmd) = cmd else { break };
            match cmd {
                Command::Stop => { eprintln!("stop command received"); return Ok(()); }
                Command::Lag { ms } => {
                    let (bwe_bps, loss_pct) = if p2p.is_connected() {
                        (
                            p2p.bwe_snapshot().map(|b| b.estimated_bps),
                            p2p.net_feedback().and_then(|f| f.loss_pct),
                        )
                    } else {
                        (None, None)
                    };
                    if let Some(s) = qos.on_sample(ms, bwe_bps, loss_pct) {
                        apply_qos(&mut encoder, base, w, h, s);
                        p2p.set_bwe_target(0, qos.max_bitrate() as u64);
                    }
                }
                Command::Set {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width,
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
                    let s = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    let desired_bwe = if qos.manual { s.bitrate_kbps } else { qos.max_bitrate() };
                    p2p.set_bwe_target(0, desired_bwe as u64);
                    if let Some(mw) = max_width {
                        cur_max_width = mw as usize;
                        if !encoder.input_texture() {
                            let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                            if nw != w || nh != h {
                                let want_downscale = nw < real_w || nh < real_h;
                                let mut wgc_ok = wgc.is_some();
                                if want_downscale && !wgc_ok {
                                    if let Ok(wc) = wgc::WgcCapturer::new_primary() {
                                        real_w = wc.width;
                                        real_h = wc.height;
                                        wgc = Some(wc);
                                        capture_mode = "wgc";
                                        wgc_ok = true;
                                    }
                                }
                                if !want_downscale || wgc_ok {
                                    let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                                    let nb = base_bitrate(nw as u32, nh as u32).max(1);
                                    let ratio = s.bitrate_kbps as f32 / nb as f32;
                                    if let Ok((new_enc, new_name)) = make_hwram_encoder(nw, nh, ratio) {
                                        encoder = new_enc;
                                        encoder_name = new_name;
                                        w = nw;
                                        h = nh;
                                        base = nb;
                                        scaled_yuv.clear();
                                        repeat_counter = 0;
                                        still_polish.reset(Instant::now());
                                        eprintln!("encoder resized to {w}x{h} ({encoder_name}, capture={capture_mode})");
                                    }
                                }
                            }
                        }
                    }
                    apply_qos(&mut encoder, base, w, h, s);
                }
                Command::Input { events } => {
                    let events = filter_input_events(
                        events, permission.mode());
                    if let Some(tx) = &input_guard.tx {
                        let mapped = if active_monitor_idx == 0 {
                            win_logic::rescale_logical_input(
                                events,
                                args.logical_primary,
                                (real_w as i32, real_h as i32),
                            )
                        } else {
                            events
                        };
                        let _ = tx.send(mapped);
                    }
                }
                Command::WebrtcOffer { sdp } => match p2p.accept_offer(sdp) {
                    Ok(answer) => status(serde_json::json!({
                        "event": "webrtc_answer",
                        "sdp": answer,
                    })),
                    Err(e) => status(serde_json::json!({
                        "event": "webrtc_error",
                        "error": format!("{e:#}"),
                    })),
                },
                Command::Privacy { enabled } => {
                    privacy_p2p_active = false;
                    privacy.set_enabled(enabled);
                    status(serde_json::json!({
                        "event": "privacy",
                        "enabled": privacy.is_enabled(),
                    }));
                }
            }
        }
        // Drain fast P2P DataChannel control updates.
        while let Ok(ctrl) = p2p_ctrl_rx.try_recv() {
            match ctrl {
                p2p::P2pControl::Config {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width,
                    power_save: ps_opt,
                } => {
                    if let Some(ps) = ps_opt {
                        power_save = ps;
                        if !ps {
                            idle_throttled = false;
                        }
                        eprintln!("power_save={power_save}");
                    }
                    let s = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    let desired_bwe = if qos.manual { s.bitrate_kbps } else { qos.max_bitrate() };
                    p2p.set_bwe_target(0, desired_bwe as u64);
                    if let Some(mw) = max_width {
                        cur_max_width = mw as usize;
                        if !encoder.input_texture() {
                            let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                            if nw != w || nh != h {
                                let want_downscale = nw < real_w || nh < real_h;
                                let mut wgc_ok = wgc.is_some();
                                if want_downscale && !wgc_ok {
                                    if let Ok(wc) = wgc::WgcCapturer::new_primary() {
                                        real_w = wc.width;
                                        real_h = wc.height;
                                        wgc = Some(wc);
                                        capture_mode = "wgc";
                                        wgc_ok = true;
                                    }
                                }
                                if !want_downscale || wgc_ok {
                                    let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                                    let nb = base_bitrate(nw as u32, nh as u32).max(1);
                                    let ratio = s.bitrate_kbps as f32 / nb as f32;
                                    if let Ok((new_enc, new_name)) = make_hwram_encoder(nw, nh, ratio) {
                                        encoder = new_enc;
                                        encoder_name = new_name;
                                        w = nw;
                                        h = nh;
                                        base = nb;
                                        scaled_yuv.clear();
                                        repeat_counter = 0;
                                        still_polish.reset(Instant::now());
                                        eprintln!("encoder resized to {w}x{h} ({encoder_name}, capture={capture_mode})");
                                    }
                                }
                            }
                        }
                    }
                    apply_qos(&mut encoder, base, w, h, s);
                }
                p2p::P2pControl::Privacy { enabled } => {
                    if !permission.allows_control() {
                        eprintln!("privacy denied in watch mode");
                        continue;
                    }
                    privacy_p2p_active = enabled;
                    privacy.set_enabled(enabled);
                    status(serde_json::json!({
                        "event": "privacy",
                        "enabled": privacy.is_enabled(),
                    }));
                }
                p2p::P2pControl::Audio { enabled } => {
                    audio_guard.set_enabled(enabled);
                    eprintln!("audio enabled={enabled}");
                }
                p2p::P2pControl::Monitor { index } => {
                    monitors = wgc::list_monitors();
                    if let Some(mon) = monitors.iter().find(|m| m.index == index).cloned() {
                        match wgc::WgcCapturer::new_monitor(mon.hmon, mon.x, mon.y) {
                            Ok(wc) => {
                                let rw = wc.width;
                                let rh = wc.height;
                                let (nw, nh) = compute_enc_dims(rw, rh, cur_max_width);
                                let nb = base_bitrate(nw as u32, nh as u32).max(1);
                                let ratio = qos.state.bitrate_kbps as f32 / nb as f32;
                                if let Ok((enc, name)) = make_hwram_encoder(nw, nh, ratio) {
                                    wgc = Some(wc);
                                    encoder = enc;
                                    encoder_name = name;
                                    real_w = rw;
                                    real_h = rh;
                                    w = nw;
                                    h = nh;
                                    base = nb;
                                    capture_mode = "wgc";
                                    active_monitor_idx = mon.index;
                                    origin_x.store(mon.x, std::sync::atomic::Ordering::Relaxed);
                                    origin_y.store(mon.y, std::sync::atomic::Ordering::Relaxed);
                                    yuv.clear();
                                    scaled_yuv.clear();
                                    mid.clear();
                                    repeat_counter = 0;
                                    still_polish.reset(Instant::now());
                                    send_monitors_dc(&p2p, &monitors, active_monitor_idx);
                                    eprintln!("switched to monitor #{index} {} ({rw}x{rh}) -> {w}x{h}", mon.name);
                                }
                            }
                            Err(e) => {
                                p2p.send_dc_json(serde_json::json!({
                                    "type": "notice",
                                    "code": "monitor_switch_failed",
                                    "message": format!("切换显示器失败: {e}"),
                                }).to_string());
                            }
                        }
                    }
                }
                p2p::P2pControl::Action { name } => {
                    match name.as_str() {
                        "lock_screen" if permission.allows_control() => {
                            input::lock_workstation();
                        }
                        "restart_explorer" if permission.allows_control() => {
                            let _ = std::process::Command::new("cmd")
                                .args(["/C", "taskkill /F /IM explorer.exe & start explorer.exe"])
                                .spawn();
                        }
                        "force_idr" => {
                            if force_idr_now(
                                &mut encoder,
                                &mut encoder_name,
                                w,
                                h,
                                base,
                                qos.state.bitrate_kbps,
                                &scaled_yuv,
                                &yuv,
                                &mut publisher,
                                &p2p,
                                args,
                                &start,
                                &mut next_reconnect,
                                &mut send_err,
                                &mut frames,
                                &mut rtsp_h264,
                            ) {
                                last_idr_nudge = Instant::now();
                                repeat_counter = 0;
                                still_polish.reset(Instant::now());
                            }
                        }
                        _ => {}
                    }
                }
                p2p::P2pControl::ModifierMap { .. } => {}
            }
        }
        // Push monitor list whenever DataChannel finishes opening.
        if p2p.take_dc_opened() {
            qos.reset_bwe_state();
            let desired_bwe = if qos.manual { qos.state.bitrate_kbps } else { qos.max_bitrate() };
            p2p.set_bwe_target(0, desired_bwe as u64);
            monitors = wgc::list_monitors();
            send_monitors_dc(&p2p, &monitors, active_monitor_idx);
            secure_notice_sent = false;
            asleep_notice_sent = false;
            if secure_unavailable_sent {
                secure_unavailable_sent = false;
                last_secure_unavailable_at = None;
            }
        }
        // Safety: auto-disable privacy screen if the P2P viewer disconnects.
        if privacy_p2p_active && !p2p.is_connected() {
            privacy_p2p_active = false;
            privacy.disable();
            status(serde_json::json!({
                "event": "privacy",
                "enabled": false,
            }));
        }
        // Honor initial P2P connect (urgent, 0ms cooldown) and PLI/FIR / force_idr.
        // AMD AMF (h264_amf) ignores set_quality for keyframe generation and only
        // emits SPS+PPS on encoder frame #0; rebuilding HwRamEncoder (~125ms) and
        // immediately re-encoding the cached YUV frame guarantees an instant
        // [SPS, PPS, IDR] even on a static desktop.
        let idr_cooldown = if encoder.input_texture() {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(1500)
        };
        let urgent_kf = p2p.take_urgent_keyframe();
        if urgent_kf || p2p.take_keyframe_request(last_idr_nudge.elapsed() >= idr_cooldown) {
            last_idr_nudge = Instant::now();
            if force_idr_now(
                &mut encoder,
                &mut encoder_name,
                w,
                h,
                base,
                qos.state.bitrate_kbps,
                &scaled_yuv,
                &yuv,
                &mut publisher,
                &p2p,
                args,
                &start,
                &mut next_reconnect,
                &mut send_err,
                &mut frames,
                &mut rtsp_h264,
            ) {
                repeat_counter = 0;
                still_polish.reset(Instant::now());
            }
        }

        let now_ms = start_epoch.elapsed().as_millis() as u64;
        let inp_ms = last_input_at.load(std::sync::atomic::Ordering::Relaxed);
        let input_recent = now_ms.saturating_sub(inp_ms) < 1500;
        idle_throttled = power_save
            && p2p.is_connected()
            && !input_recent
            && last_frame_change.elapsed() >= Duration::from_millis(1500);
        let eff_fps = if idle_throttled { 2 } else { qos.state.fps.max(1) };
        let frame_deadline = Duration::from_millis((1000 / eff_fps) as u64);
        let t0 = Instant::now();
        let mut hold_frames = false;
        let secure_now = secure_bridge.is_secure();
        if secure_now {
            if !secure_source_active {
                secure_source_active = true;
                need_local_rebuild = false;
                wgc = None;
                capture_mode = "secure";
                yuv.clear();
                scaled_yuv.clear();
                mid.clear();
                repeat_counter = 0;
                last_frame_hash = 0;
                still_polish.reset(Instant::now());
                consecutive_capture_err = 0;
                asleep_notice_sent = false;
                secure_unavailable_sent = false;
                eprintln!(
                    "secure desktop source active generation={} helper={}",
                    secure_bridge.generation(),
                    secure_bridge.helper_version()
                );
            }
            if let Some(frame) = secure_bridge.latest_frame() {
                let hval = sample_frame_hash(&frame.data);
                if hval != last_frame_hash {
                    last_frame_hash = hval;
                    last_frame_change = Instant::now();
                }
                captured += 1;
                capture_ms_total += t0.elapsed().as_millis() as u64;
                let ms = start.elapsed().as_millis() as i64;
                let yf = encoder.yuvfmt();
                let ys = yf.stride.first().copied().unwrap_or(w);
                let us = yf.stride.get(1).copied().unwrap_or(w);
                let vs = yf.stride.get(2).copied().unwrap_or(w / 2);
                let ok = match yf.pixfmt {
                    scrap::Pixfmt::NV12 => scale::bgra_to_nv12_scaled(
                        &frame.data,
                        frame.width * 4,
                        frame.width,
                        frame.height,
                        &mut scaled_yuv,
                        w,
                        h,
                        ys,
                        us,
                        yf.u,
                    ),
                    scrap::Pixfmt::I420 => scale::bgra_to_i420_scaled(
                        &frame.data,
                        frame.width * 4,
                        frame.width,
                        frame.height,
                        &mut scaled_yuv,
                        w,
                        h,
                        ys,
                        us,
                        vs,
                        yf.u,
                        yf.v,
                    ),
                    _ => false,
                };
                if ok {
                    let enc_t0 = Instant::now();
                    let enc_res = encoder.encode_to_message(
                        scrap::EncodeInput::YUV(&scaled_yuv),
                        ms,
                    );
                    encode_ms_total += enc_t0.elapsed().as_millis() as u64;
                    if let Ok(vf) = enc_res {
                        let mut emitted = false;
                        for f in vf.h264s().frames.iter() {
                            send_resilient(
                                &mut publisher,
                                &p2p,
                                args,
                                &f.data,
                                f.pts,
                                &start,
                                &mut next_reconnect,
                                &mut send_err,
                                &mut rtsp_h264,
                            );
                            frames += 1;
                            emitted = true;
                        }
                        if emitted {
                            still_polish.on_real_frame(Instant::now());
                        }
                    } else {
                        encode_err += 1;
                    }
                }
            } else {
                would_block += 1;
                capture_ms_total += t0.elapsed().as_millis() as u64;
            }
        } else {
            let (desktop_secure, _diag) = win_display::check_secure_desktop();
            if secure_source_active {
                secure_source_active = false;
                need_local_rebuild = true;
                wgc = None;
                capture_mode = "dxgi";
                yuv.clear();
                scaled_yuv.clear();
                mid.clear();
                repeat_counter = 0;
                last_frame_hash = 0;
                still_polish.reset(Instant::now());
                if desktop_secure {
                    eprintln!("secure helper unavailable while still locked; holding last real frame");
                } else {
                    eprintln!("secure desktop ended; rebuilding local capture");
                }
            }
            if need_local_rebuild && !desktop_secure {
                match build_capture(args, None, false) {
                    Ok((c, enc, name, _dn, rw, rh, nw, nh, nb)) => {
                        capturer = Some(c);
                        encoder = enc;
                        encoder_name = name;
                        real_w = rw;
                        real_h = rh;
                        w = nw;
                        h = nh;
                        base = nb;
                        capture_mode = "dxgi";
                        need_local_rebuild = false;
                        consecutive_capture_err = 0;
                        capture_ms_total += t0.elapsed().as_millis() as u64;
                        // 解锁恢复本地源时沿用主线的降分辨率策略：编码尺寸
                        // 小于原生分辨率时改走 WGC 缩放，避免 DXGI+缩放黑屏。
                        if w < real_w || h < real_h {
                            match wgc::WgcCapturer::new_primary() {
                                Ok(wc) => {
                                    real_w = wc.width;
                                    real_h = wc.height;
                                    wgc = Some(wc);
                                    capture_mode = "wgc";
                                }
                                Err(e) => {
                                    eprintln!("post-unlock downscale WGC unavailable ({e:#}); staying on DXGI");
                                }
                            }
                        }
                        eprintln!(
                            "local capture rebuilt after unlock encoder={encoder_name} {real_w}x{real_h} -> {w}x{h}"
                        );
                    }
                    Err(e) => {
                        would_block += 1;
                        capture_ms_total += t0.elapsed().as_millis() as u64;
                        std::thread::sleep(Duration::from_millis(80));
                        if last_local_rebuild_log.map(|t| t.elapsed() >= Duration::from_secs(2)).unwrap_or(true) {
                            last_local_rebuild_log = Some(Instant::now());
                            eprintln!("local capture rebuild after unlock pending: {e:#}");
                        }
                    }
                }
            }
            let lock_without_helper = desktop_secure;
            if lock_without_helper {
                would_block += 1;
                capture_ms_total += t0.elapsed().as_millis() as u64;
                hold_frames = true;
                let resend = last_secure_unavailable_at
                    .map(|t| t.elapsed() >= Duration::from_secs(2))
                    .unwrap_or(true);
                if p2p.is_connected() && resend {
                    secure_unavailable_sent = true;
                    last_secure_unavailable_at = Some(Instant::now());
                    p2p.send_dc_json(serde_json::json!({
                        "type": "notice",
                        "code": "secure_desktop_unavailable",
                        "message": "当前锁屏无法控制：安全桌面助手不可用或版本不兼容，请先在本机解锁",
                    }).to_string());
                }
            } else {
                secure_unavailable_sent = false;
                last_secure_unavailable_at = None;
            }
            if need_local_rebuild {
                hold_frames = true;
            }
        if !need_local_rebuild && !lock_without_helper {
        if let Some(wc) = wgc.as_mut() {
            match wc.grab(frame_deadline) {
                Ok(Some((bgra, sw, sh, stride))) => {
                    let hval = sample_frame_hash(bgra);
                    if hval != last_frame_hash {
                        last_frame_hash = hval;
                        last_frame_change = Instant::now();
                    }
                    captured += 1;
                    let cap_dur = t0.elapsed(); capture_ms_total += cap_dur.as_millis() as u64; frame_metrics.record_capture_wait(cap_dur);
                    rebuilds_without_frame = 0;
                    // 出帧即视为显示器已唤醒，重置睡眠通知标记
                    asleep_notice_sent = false;
                    repeat_counter = 0;
                    let ms = start.elapsed().as_millis() as i64;
                    let yf = encoder.yuvfmt();
                    let ys = yf.stride.first().copied().unwrap_or(w);
                    let us = yf.stride.get(1).copied().unwrap_or(w);
                    let vs = yf.stride.get(2).copied().unwrap_or(w / 2);
                    let ok = match yf.pixfmt {
                        scrap::Pixfmt::NV12 => scale::bgra_to_nv12_scaled(
                            bgra, stride, sw, sh, &mut scaled_yuv, w, h, ys, us, yf.u,
                        ),
                        scrap::Pixfmt::I420 => scale::bgra_to_i420_scaled(
                            bgra, stride, sw, sh, &mut scaled_yuv, w, h, ys, us, vs, yf.u, yf.v,
                        ),
                        _ => false,
                    };
                    if !ok {
                        encode_err += 1;
                        continue;
                    }
                    let enc_t0 = Instant::now();
                    let enc_res = encoder.encode_to_message(scrap::EncodeInput::YUV(&scaled_yuv), ms);
                    let enc_dur = enc_t0.elapsed(); encode_ms_total += enc_dur.as_millis() as u64; frame_metrics.record_encode(enc_dur);
                    match enc_res {
                        Ok(vf) => {
                            let mut emitted = false;
                            for f in vf.h264s().frames.iter() {
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &start, &mut next_reconnect, &mut send_err, &mut rtsp_h264);
                                frames += 1;
                                emitted = true;
                            }
                            if emitted {
                                still_polish.on_real_frame(Instant::now());
                            }
                        }
                        Err(e) => {
                            encode_err += 1;
                            log::debug!("wgc encode: {e}");
                        }
                    }
                }
                Ok(None) => {
                    would_block += 1;
                    let cap_dur = t0.elapsed(); capture_ms_total += cap_dur.as_millis() as u64; frame_metrics.record_capture_wait(cap_dur);
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    let now = Instant::now();
                    let do_latency_repeat = !encoder.latency_free() && repeat_counter < 2;
                    let do_polish = still_polish.should_polish(now);
                    if (do_latency_repeat || do_polish) && !scaled_yuv.is_empty() {
                        if do_latency_repeat {
                            repeat_counter += 1;
                        }
                        if do_polish {
                            still_polish.mark_polished(now);
                        }
                        let ms = start.elapsed().as_millis() as i64;
                        if let Ok(vf) = encoder.encode_to_message(scrap::EncodeInput::YUV(&scaled_yuv), ms) {
                            for f in vf.h264s().frames.iter() {
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &start, &mut next_reconnect, &mut send_err, &mut rtsp_h264);
                                frames += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("WGC capture failed ({e:#}); falling back to GDI + HwRamEncoder");
                    wgc = None;
                    use_gdi = true;
                    capture_mode = "gdi";
                    if let Ok((c, enc, name, _dn, rw, rh, nw, nh, nb)) = build_capture(args, None, true) {
                        capturer = Some(c);
                        encoder = enc;
                        encoder_name = name;
                        real_w = rw;
                        real_h = rh;
                        w = nw;
                        h = nh;
                        base = nb;
                        yuv.clear();
                        scaled_yuv.clear();
                        mid.clear();
                        repeat_counter = 0;
                        still_polish.reset(Instant::now());
                    } else {
                        return Err(anyhow::anyhow!("WGC failed ({e:#}) and GDI fallback failed"));
                    }
                }
            }
        } else {
            match capturer.as_mut().map(|c| c.frame(frame_deadline)).unwrap_or(Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "local capturer unavailable",
            ))) {
                Ok(frame) => {
                    consecutive_capture_err = 0;
                    // 出帧即视为显示器已唤醒，重置睡眠通知标记
                    asleep_notice_sent = false;
                    captured += 1;
                    let cap_dur = t0.elapsed(); capture_ms_total += cap_dur.as_millis() as u64; frame_metrics.record_capture_wait(cap_dur);
                    if frame.valid() {
                        // DXGI only returns changed frames; without this
                        // idle_throttled stuck on (last_frame_change was
                        // only updated in the WGC branch) and capped the
                        // session at 2fps whenever no input was recent.
                        last_frame_change = Instant::now();
                        rebuilds_without_frame = 0;
                        repeat_counter = 0;
                        let ms = start.elapsed().as_millis() as i64;
                        let need_scale = !encoder.input_texture() && (w < real_w || h < real_h);
                        let enc_t0;
                        let enc_res = if need_scale {
                            if let Err(e) = frame.to(encoder.yuvfmt(), &mut yuv, &mut mid) {
                                encode_err += 1;
                                log::debug!("frame convert: {e}");
                                continue;
                            }
                            let ok = match encoder.yuvfmt().pixfmt {
                                scrap::Pixfmt::NV12 => {
                                    scale_nv12(&yuv, real_w, real_h, w, h, &mut scaled_yuv)
                                }
                                scrap::Pixfmt::I420 => {
                                    scale_i420(&yuv, real_w, real_h, w, h, &mut scaled_yuv)
                                }
                                _ => false,
                            };
                            let enc_input = if ok {
                                scrap::EncodeInput::YUV(&scaled_yuv)
                            } else {
                                scrap::EncodeInput::YUV(&yuv)
                            };
                            enc_t0 = Instant::now();
                            encoder.encode_to_message(enc_input, ms)
                        } else {
                            let input = match frame.to(encoder.yuvfmt(), &mut yuv, &mut mid) {
                                Ok(i) => i,
                                Err(e) => {
                                    encode_err += 1;
                                    log::debug!("frame convert: {e}");
                                    continue;
                                }
                            };
                            enc_t0 = Instant::now();
                            encoder.encode_to_message(input, ms)
                        };
                        let enc_dur = enc_t0.elapsed(); encode_ms_total += enc_dur.as_millis() as u64; frame_metrics.record_encode(enc_dur);
                        match enc_res {
                            Ok(vf) => {
                                let mut emitted = false;
                                for f in vf.h264s().frames.iter() {
                                    send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &start, &mut next_reconnect, &mut send_err, &mut rtsp_h264);
                                    frames += 1;
                                    emitted = true;
                                }
                                if emitted {
                                    still_polish.on_real_frame(Instant::now());
                                }
                            }
                            Err(e) => {
                                encode_err += 1;
                                log::debug!("encode: {e}");
                            }
                        }
                    }
                }
                Err(e) if is_transient_capture_wait(e.kind()) => {
                    would_block += 1;
                    let cap_dur = t0.elapsed(); capture_ms_total += cap_dur.as_millis() as u64; frame_metrics.record_capture_wait(cap_dur);
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    let now = Instant::now();
                    let do_latency_repeat = !encoder.latency_free() && repeat_counter < 2;
                    let do_polish = still_polish.should_polish(now);
                    if do_latency_repeat || do_polish {
                        if do_latency_repeat {
                            repeat_counter += 1;
                        }
                        if do_polish {
                            still_polish.mark_polished(now);
                        }
                        let ms = start.elapsed().as_millis() as i64;
                        // VRAM texture frames repeat via EncodeInput::Repeat (zero-copy GPU polish);
                        // HWRAM repeats the last (possibly downscaled) YUV buffer.
                        let input = if !scaled_yuv.is_empty() && !encoder.input_texture() && (w < real_w || h < real_h) {
                            scrap::EncodeInput::YUV(&scaled_yuv)
                        } else if yuv.is_empty() {
                            scrap::EncodeInput::Repeat
                        } else {
                            scrap::EncodeInput::YUV(&yuv)
                        };
                        if let Ok(vf) = encoder.encode_to_message(input, ms) {
                            for f in vf.h264s().frames.iter() {
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &start, &mut next_reconnect, &mut send_err, &mut rtsp_h264);
                                frames += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    // 采集错误（DXGI_ERROR_ACCESS_LOST -> ConnectionReset、
                    // DXGI_ERROR_SESSION_DISCONNECTED -> ConnectionAborted）。
                    // 此处绝不丢弃 RTSP publisher。连续 3 次后先分类：
                    // 锁屏/安全桌面只提示不唤醒不重建；显示器睡眠走
                    // 「节流唤醒 + 退避重建 + 日志降频」闭环不退出进程；
                    // 其他错误保持既有节奏（>5 次重建退出走 ffmpeg 回退）。
                    consecutive_capture_err += 1;
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    if consecutive_capture_err < 3 {
                        eprintln!(
                            "capture error ({consecutive_capture_err}): {e} kind={:?} raw_os_error={:?}",
                            e.kind(),
                            e.raw_os_error()
                        );
                    } else {
                        let err_str = format!("{e:#}");
                        let (secure, secure_diag) = win_display::check_secure_desktop();
                        let kind = win_logic::classify_capture_error(e.kind(), &err_str, secure);
                        eprintln!(
                            "capture error ({consecutive_capture_err}): {err_str} kind={:?} raw_os_error={:?} secure={secure} ({secure_diag})",
                            e.kind(),
                            e.raw_os_error()
                        );
                        if kind == DisplayBlockKind::SecureDesktop {
                            // 锁屏/UAC 安全桌面：只提示一次，不发唤醒脉冲、不重建
                            // （安全桌面下重建必然失败）；解锁后按分类自然走重建恢复。
                            if !secure_notice_sent && p2p.is_connected() {
                                secure_notice_sent = true;
                                p2p.send_dc_json(serde_json::json!({
                                    "type": "notice",
                                    "code": "secure_desktop",
                                    "message": win_logic::SECURE_DESKTOP_NOTICE,
                                }).to_string());
                            }
                            std::thread::sleep(Duration::from_millis(500));
                        } else if kind == DisplayBlockKind::DisplayAsleep {
                            // 显示器睡眠：10s 节流唤醒 + 退避重建 + 日志降频。
                            // 不再因 >5 次重建退出——退出只会切到 ffmpeg，而睡眠期
                            // ffmpeg 同样采不到画面，且丢失唤醒闭环；持续尝试直到
                            // 出帧或收到 Stop。
                            rebuilds_without_frame += 1;
                            if win_logic::should_wake_on_rebuild(
                                last_rebuild_wake.map(|t| t.elapsed()),
                            ) {
                                let ok = win_display::wake_display();
                                last_rebuild_wake = Some(Instant::now());
                                eprintln!(
                                    "display asleep: wake_display={ok} (attempt {rebuilds_without_frame})"
                                );
                            }
                            if win_logic::should_send_asleep_notice(
                                rebuilds_without_frame,
                                asleep_notice_sent,
                            ) && p2p.is_connected()
                            {
                                asleep_notice_sent = true;
                                p2p.send_dc_json(serde_json::json!({
                                    "type": "notice",
                                    "code": "display_asleep",
                                    "message": win_logic::DISPLAY_ASLEEP_NOTICE,
                                }).to_string());
                            }
                            // 虚拟显示器（如 GameViewer DISPLAY9）上 DXGI 会反复
                            // ACCESS_LOST 且唤醒无效，桌面其实活着。连续 3 次
                            // 重建仍无帧就升级采集方式：先 WGC，失败切 GDI，
                            // 不再无限 DXGI 重建黑屏。
                            if rebuilds_without_frame >= 3 && wgc.is_none() && !use_gdi {
                                eprintln!("DXGI asleep-loop x{rebuilds_without_frame}; trying WGC + HwRamEncoder");
                                match wgc::WgcCapturer::new_primary() {
                                    Ok(wc) => {
                                        let rw = wc.width;
                                        let rh = wc.height;
                                        let (nw, nh) = compute_enc_dims(rw, rh, cur_max_width);
                                        let nb = base_bitrate(nw as u32, nh as u32).max(1);
                                        let ratio = qos.state.bitrate_kbps as f32 / nb as f32;
                                        match make_hwram_encoder(nw, nh, ratio) {
                                            Ok((enc, name)) => {
                                                wgc = Some(wc);
                                                encoder = enc;
                                                encoder_name = name;
                                                real_w = rw;
                                                real_h = rh;
                                                w = nw;
                                                h = nh;
                                                base = nb;
                                                capture_mode = "wgc";
                                                yuv.clear();
                                                scaled_yuv.clear();
                                                mid.clear();
                                                repeat_counter = 0;
                                                still_polish.reset(Instant::now());
                                                consecutive_capture_err = 0;
                                                eprintln!("switched to WGC encoder={encoder_name} {real_w}x{real_h} -> {w}x{h}");
                                                continue;
                                            }
                                            Err(ee) => {
                                                eprintln!("WGC encoder init failed ({ee:#}); falling back to GDI");
                                                use_gdi = true;
                                                capture_mode = "gdi";
                                            }
                                        }
                                    }
                                    Err(we) => {
                                        eprintln!("WGC unavailable ({we:#}); falling back to GDI + HwRamEncoder");
                                        use_gdi = true;
                                        capture_mode = "gdi";
                                    }
                                }
                            }
                            let backoff = win_logic::rebuild_backoff(rebuilds_without_frame);
                            if win_logic::should_log_rebuild_failure(
                                rebuilds_without_frame,
                                last_rebuild_log.map(|t| t.elapsed()),
                            ) {
                                eprintln!(
                                    "display asleep rebuild (attempt {rebuilds_without_frame}, gdi={use_gdi}): {err_str} kind={:?}; retry in {backoff:?}",
                                    e.kind()
                                );
                                last_rebuild_log = Some(Instant::now());
                            }
                            std::thread::sleep(backoff);
                            match build_capture(args, None, use_gdi) {
                                Ok((c, enc, name, _dn, rw, rh, nw, nh, nb)) => {
                                    capturer = Some(c);
                                    encoder = enc;
                                    encoder_name = name;
                                    real_w = rw;
                                    real_h = rh;
                                    w = nw;
                                    h = nh;
                                    base = nb;
                                    yuv.clear();
                                    scaled_yuv.clear();
                                    mid.clear();
                                    repeat_counter = 0;
                                    still_polish.reset(Instant::now());
                                    consecutive_capture_err = 0;
                                    // 注意：重建成功不等于出帧，不重置
                                    // asleep_notice_sent / 唤醒节流，否则
                                    // 睡眠通知每轮重发、前端提示常驻。
                                    eprintln!(
                                        "capturer rebuilt (gdi={use_gdi}) encoder={encoder_name} {real_w}x{real_h}"
                                    );
                                }
                                Err(re) => {
                                    // 重建失败继续唤醒+退避循环，不退出进程
                                    eprintln!(
                                        "display asleep rebuild failed ({re:#}); keep waking/retrying"
                                    );
                                }
                            }
                        } else {
                            // TransientWait / Fatal：保持既有重建与退出节奏
                            rebuilds_without_frame += 1;
                            if rebuilds_without_frame > 5 {
                                return Err(anyhow::anyhow!(
                                    "capturer failed after {rebuilds_without_frame} rebuilds ({e}); exiting for ffmpeg fallback"
                                ));
                            }
                            if rebuilds_without_frame >= 2 && wgc.is_none() && !use_gdi {
                                eprintln!("DXGI capture unstable; trying WGC + HwRamEncoder");
                                match wgc::WgcCapturer::new_primary() {
                                    Ok(wc) => {
                                        let rw = wc.width;
                                        let rh = wc.height;
                                        let (nw, nh) = compute_enc_dims(rw, rh, cur_max_width);
                                        let nb = base_bitrate(nw as u32, nh as u32).max(1);
                                        let ratio = qos.state.bitrate_kbps as f32 / nb as f32;
                                        match make_hwram_encoder(nw, nh, ratio) {
                                            Ok((enc, name)) => {
                                                wgc = Some(wc);
                                                encoder = enc;
                                                encoder_name = name;
                                                real_w = rw;
                                                real_h = rh;
                                                w = nw;
                                                h = nh;
                                                base = nb;
                                                capture_mode = "wgc";
                                                yuv.clear();
                                                scaled_yuv.clear();
                                                mid.clear();
                                                repeat_counter = 0;
                                                still_polish.reset(Instant::now());
                                                consecutive_capture_err = 0;
                                                eprintln!(
                                                    "switched to WGC encoder={encoder_name} {real_w}x{real_h} -> {w}x{h}"
                                                );
                                                std::thread::sleep(Duration::from_millis(20));
                                                continue;
                                            }
                                            Err(ee) => {
                                                eprintln!("WGC encoder init failed ({ee:#}); falling back to GDI");
                                                use_gdi = true;
                                                capture_mode = "gdi";
                                            }
                                        }
                                    }
                                    Err(we) => {
                                        eprintln!("WGC unavailable ({we:#}); falling back to GDI + HwRamEncoder");
                                        use_gdi = true;
                                        capture_mode = "gdi";
                                    }
                                }
                            }
                            eprintln!(
                                "rebuilding capturer (attempt {rebuilds_without_frame}/5, gdi={use_gdi}) after capture errors"
                            );
                            match build_capture(args, None, use_gdi) {
                                Ok((c, enc, name, _dn, rw, rh, nw, nh, nb)) => {
                                    capturer = Some(c);
                                    encoder = enc;
                                    encoder_name = name;
                                    real_w = rw;
                                    real_h = rh;
                                    w = nw;
                                    h = nh;
                                    base = nb;
                                    yuv.clear();
                                    scaled_yuv.clear();
                                    mid.clear();
                                    repeat_counter = 0;
                                    still_polish.reset(Instant::now());
                                    consecutive_capture_err = 0;
                                    eprintln!(
                                        "capturer rebuilt (gdi={use_gdi}) encoder={encoder_name} {real_w}x{real_h}"
                                    );
                                }
                                Err(re) => {
                                    return Err(anyhow::anyhow!(
                                        "capturer rebuild failed ({re:#}); exiting for ffmpeg fallback"
                                    ));
                                }
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        }
        }
        if last_keepalive.elapsed() >= Duration::from_secs(20) {
            last_keepalive = Instant::now();
            if let Some(pub_) = publisher.as_mut() {
                if let Err(e) = pub_.keepalive() {
                    eprintln!("rtsp keepalive failed ({e:#}), will reconnect");
                    publisher = None;
                    next_reconnect = Instant::now() + Duration::from_millis(300);
                }
            }
        }
        if p2p.is_connected() && last_dc_stats.elapsed() >= Duration::from_secs(2) {
            let dt = last_dc_stats.elapsed().as_secs_f64();
            last_dc_stats = Instant::now();
            let dc_fps = (frames - last_dc_frames) as f64 / dt;
            last_dc_frames = frames;
            p2p.send_dc_json(serde_json::json!({
                "type": "stats",
                "actual_fps": (dc_fps * 10.0).round() / 10.0,
                "target_fps": qos.state.fps,
                "bitrate_kbps": qos.state.bitrate_kbps,
                "enc_w": w,
                "enc_h": h,
                "capture": capture_mode,
                "encoder": encoder_name,
                "capture_ms": if captured + would_block > 0 { capture_ms_total / (captured + would_block) } else { 0 },
                "encode_ms": if captured > 0 { encode_ms_total / captured } else { 0 },
                "idle": idle_throttled,
                "power_save": power_save,
                "bwe": p2p.bwe_snapshot().map(crate::p2p::BweSnapshot::to_json),
                "pacer": p2p.pacer_snapshot().map(crate::p2p::PacerSnapshot::to_json),
                "downgrade_reason": qos.last_reason_str(),
                "frame_timing": frame_metrics.snapshot_json_with_p2p(p2p.p2p_timing_stats()),
            }).to_string());
        }
        if last_status.elapsed() >= Duration::from_secs(5) {
            let dt = last_status.elapsed().as_secs_f64();
            last_status = Instant::now();
            let actual_fps = (frames - last_frames) as f64 / dt;
            last_frames = frames;
            status(serde_json::json!({
                "event": "status", "frames": frames,
                "fps": qos.state.fps,
                "actual_fps": (actual_fps * 10.0).round() / 10.0,
                "captured": captured, "would_block": would_block,
                "encode_err": encode_err, "send_err": send_err,
                "transport": if p2p.is_connected() {
                    "p2p"
                } else {
                    publisher.as_ref().map(|p| p.transport_name()).unwrap_or("reconnecting")
                },
                "p2p": p2p.is_connected(),
                "privacy": privacy.is_enabled(),
                "capture": capture_mode,
                "enc_w": w, "enc_h": h,
                "avg_capture_ms": if captured + would_block > 0 {
                    capture_ms_total / (captured + would_block)
                } else { 0 },
                "avg_encode_ms": if captured > 0 {
                    encode_ms_total / captured
                } else { 0 },
                "bitrate_kbps": qos.state.bitrate_kbps,
            }));
        }
        // Frame-stall watchdog + still keepalive. Static screens emit
        // nothing by design; escalate only when motion is expected
        // (recent input, or capture produces frames encoder swallows).
        if !hold_frames && frames != wd_prev_frames {
            wd_prev_frames = frames;
            wd_captured_at_emit = captured;
            stall_wd.on_emit(Instant::now());
        } else if !hold_frames {
            let expect_motion = !secure_now && !need_local_rebuild
                && (input_recent || captured > wd_captured_at_emit);
            let action = stall_wd.check(Instant::now(), p2p.is_connected(), expect_motion);
            let keepalive = idle_throttled
                && last_still_keepalive.elapsed() >= Duration::from_secs(2)
                && (!scaled_yuv.is_empty() || !yuv.is_empty() || encoder.input_texture());
            if action == StallAction::Rebuild {
                eprintln!("stall watchdog: no emitted frame despite motion; rebuilding encoder ({encoder_name})");
                let ratio = qos.state.bitrate_kbps as f32 / base.max(1) as f32;
                if wgc.is_some() || use_gdi {
                    if let Ok((enc, name)) = make_hwram_encoder(w, h, ratio) {
                        encoder = enc; encoder_name = name;
                        repeat_counter = 0; still_polish.reset(Instant::now());
                    }
                } else if let Ok((c, enc, name, _dn, rw, rh, nw, nh, nb)) =
                    build_capture(args, None, use_gdi)
                {
                    capturer = Some(c); encoder = enc; encoder_name = name;
                    real_w = rw; real_h = rh; w = nw; h = nh; base = nb;
                    yuv.clear(); scaled_yuv.clear(); mid.clear();
                    repeat_counter = 0; still_polish.reset(Instant::now());
                }
                p2p.send_dc_json(serde_json::json!({
                    "type": "notice", "code": "stall_recovered",
                    "message": "画面卡住，已自动恢复",
                }).to_string());
            } else if action == StallAction::Nudge || keepalive {
                if action == StallAction::Nudge {
                    eprintln!("stall watchdog: nudging encoder (repeat + IDR)");
                    let ratio = qos.state.bitrate_kbps as f32 / base.max(1) as f32;
                    let _ = encoder.set_quality(ratio);
                }
                last_still_keepalive = Instant::now();
                let ms = start.elapsed().as_millis() as i64;
                let input = if !scaled_yuv.is_empty() && !encoder.input_texture() {
                    scrap::EncodeInput::YUV(&scaled_yuv)
                } else if yuv.is_empty() || encoder.input_texture() {
                    scrap::EncodeInput::Repeat
                } else {
                    scrap::EncodeInput::YUV(&yuv)
                };
                if let Ok(vf) = encoder.encode_to_message(input, ms) {
                    for f in vf.h264s().frames.iter() {
                        send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &start, &mut next_reconnect, &mut send_err, &mut rtsp_h264);
                        frames += 1;
                    }
                }
            }
        }
        let spent = t0.elapsed();
        if spent < frame_deadline {
            std::thread::sleep(frame_deadline - spent);
        }
    }
}

fn send_monitors_dc(p2p: &p2p::P2pHandle, monitors: &[wgc::MonitorInfo], active: usize) {
    let list: Vec<serde_json::Value> = monitors
        .iter()
        .map(|m| serde_json::json!({
            "index": m.index,
            "name": m.name,
            "x": m.x,
            "y": m.y,
            "width": m.width,
            "height": m.height,
            "primary": m.primary,
        }))
        .collect();
    p2p.send_dc_json(serde_json::json!({
        "type": "monitors",
        "list": list,
        "active": active,
    }).to_string());
}

fn ensure_connected(
    publisher: &mut Option<rtsp::Publisher>,
    args: &Args,
    p2p: &p2p::P2pHandle,
    next_reconnect: &mut Instant,
) {
    if p2p.is_connected() || publisher.is_some() || Instant::now() < *next_reconnect {
        return;
    }
    match rtsp::Publisher::connect(&args.rtsp_url, false) {
        Ok(p) => {
            eprintln!("rtsp reconnected over {}", p.transport_name());
            status(serde_json::json!({
                "event": "transport", "transport": p.transport_name(),
            }));
            *publisher = Some(p);
        }
        Err(e) => {
            eprintln!("rtsp reconnect failed ({e:#}), retrying");
            *next_reconnect = Instant::now() + Duration::from_secs(2);
        }
    }
}

/// Trigger an immediate IDR keyframe (with SPS+PPS) and emit it right away if
/// a cached frame is available so even a static desktop renders immediately.
#[allow(clippy::too_many_arguments)]
fn force_idr_now(
    encoder: &mut scrap::codec::Encoder,
    encoder_name: &mut String,
    w: usize,
    h: usize,
    base: u32,
    bitrate_kbps: u32,
    scaled_yuv: &[u8],
    yuv: &[u8],
    publisher: &mut Option<rtsp::Publisher>,
    p2p: &p2p::P2pHandle,
    args: &Args,
    start: &Instant,
    next_reconnect: &mut Instant,
    send_err: &mut u64,
    frames: &mut u64,
    rtsp_h264: &mut rtsp::H264StreamState,
) -> bool {
    let ratio = bitrate_kbps as f32 / base.max(1) as f32;
    if !encoder.input_texture() {
        match make_hwram_encoder(w, h, ratio) {
            Ok((new_enc, new_name)) => {
                *encoder = new_enc;
                *encoder_name = new_name;
                eprintln!("idr: rebuilt {encoder_name} ({w}x{h}) for immediate keyframe");
                // Immediately emit frame #0 ([SPS, PPS, IDR]) from cached YUV
                // if available and compatible with the new encoder's buffer size.
                let yf = encoder.yuvfmt();
                let need_bytes = expected_yuv_bytes(&yf, w, h);
                let cached = if scaled_yuv.len() >= need_bytes && need_bytes > 0 {
                    Some(scaled_yuv)
                } else if yuv.len() >= need_bytes && need_bytes > 0 {
                    Some(yuv)
                } else {
                    None
                };
                if let Some(buf) = cached {
                    let ms = start.elapsed().as_millis() as i64;
                    if let Ok(vf) = encoder.encode_to_message(scrap::EncodeInput::YUV(buf), ms) {
                        for f in vf.h264s().frames.iter() {
                            send_resilient(
                                publisher,
                                p2p,
                                args,
                                &f.data,
                                f.pts,
                                start,
                                next_reconnect,
                                send_err,
                                rtsp_h264,
                            );
                            *frames += 1;
                        }
                    }
                }
                return true;
            }
            Err(e) => {
                log::warn!("idr rebuild failed ({e:#}); falling back to set_quality");
                let _ = encoder.set_quality(ratio);
                return false;
            }
        }
    }
    let _ = encoder.set_quality(ratio);
    let ms = start.elapsed().as_millis() as i64;
    if let Ok(vf) = encoder.encode_to_message(scrap::EncodeInput::Repeat, ms) {
        for f in vf.h264s().frames.iter() {
            send_resilient(
                publisher,
                p2p,
                args,
                &f.data,
                f.pts,
                start,
                next_reconnect,
                send_err,
                rtsp_h264,
            );
            *frames += 1;
        }
    }
    true
}

fn expected_yuv_bytes(yf: &scrap::EncodeYuvFormat, w: usize, h: usize) -> usize {
    match yf.pixfmt {
        scrap::Pixfmt::NV12 => {
            let ys = yf.stride.first().copied().unwrap_or(w).max(w);
            let uvs = yf.stride.get(1).copied().unwrap_or(w).max(w);
            let u_off = if yf.u >= ys * h { yf.u } else { ys * h };
            u_off + uvs * (h / 2)
        }
        scrap::Pixfmt::I420 => {
            let ys = yf.stride.first().copied().unwrap_or(w).max(w);
            let us = yf.stride.get(1).copied().unwrap_or(w / 2).max(w / 2);
            let vs = yf.stride.get(2).copied().unwrap_or(w / 2).max(w / 2);
            let u_off = if yf.u >= ys * h { yf.u } else { ys * h };
            let v_off = if yf.v >= u_off + us * (h / 2) {
                yf.v
            } else {
                u_off + us * (h / 2)
            };
            v_off + vs * (h / 2)
        }
        _ => 0,
    }
}

/// Send one frame, surviving transport failures. On error
/// (e.g. Windows UDP WSAECONNRESET when the server UDP port is
/// unreachable) DROP the old publisher first and reconnect over
/// TCP on a later frame. Reconnecting while the old session is
/// still alive lets the old session's close tear down the path
/// the new session just claimed (publishing -> EOF after ~1s).
/// Failures never kill the loop: capture/status keep running
/// and reconnect retries with backoff until it succeeds.
#[allow(clippy::too_many_arguments)]
fn send_resilient(
    publisher: &mut Option<rtsp::Publisher>,
    p2p: &p2p::P2pHandle,
    args: &Args,
    data: &[u8],
    pts: i64,
    start: &Instant,
    next_reconnect: &mut Instant,
    send_err: &mut u64,
    rtsp_h264: &mut rtsp::H264StreamState,
) {
    let (prepared, _is_idr) = rtsp_h264.prepare_frame(data);
    let wire_data = prepared.as_deref().unwrap_or(data);
    let safe_pts_ms = if pts >= 0 {
        pts as u64
    } else {
        start.elapsed().as_millis() as u64
    };
    let captured_at = (*start + Duration::from_millis(safe_pts_ms)).min(Instant::now());
    p2p.send_frame_at(wire_data, safe_pts_ms * 90, captured_at);
    // Save ~50% uplink bandwidth while direct WebRTC P2P is active;
    // resume RTSP automatically if P2P disconnects.
    if p2p.is_connected() {
        return;
    }
    ensure_connected(publisher, args, p2p, next_reconnect);
    if let Some(pub_) = publisher.as_mut() {
        if let Err(e) = pub_.send_frame(wire_data, pts) {
            *send_err += 1;
            eprintln!("rtsp send failed ({e:#}), dropping session, will reconnect over TCP");
            *publisher = None;
            // Give MediaMTX a moment to reap the old session
            // before the new publisher claims the same path.
            *next_reconnect = Instant::now() + Duration::from_millis(300);
            status(serde_json::json!({
                "event": "transport", "transport": "reconnecting",
            }));
        }
    }
}
