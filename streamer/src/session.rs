//! Windows streaming session: capture/encode loop, control dispatch,
//! P2P + RTSP resilient delivery, keepalive, and telemetry reporting.

use crate::capture::{
    apply_qos, build_capture, is_transient_capture_wait, make_hwram_encoder, probe_hwcodec,
};
use crate::control::{status, Command};
use crate::input::InputEvent;
use crate::scale::{compute_enc_dims, sample_frame_hash, scale_i420, scale_nv12};
use crate::{audio, input, p2p, privacy, qos, rtsp, scale, wgc, Args};
use scrap::codec::base_bitrate;
use scrap::TraitCapturer;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub fn run(args: &Args, rx: mpsc::Receiver<Command>) -> anyhow::Result<()> {
    // Probe (child process, slow) in parallel with display
    // enumeration; join before encoder creation needs config.
    let probe = std::thread::spawn(probe_hwcodec);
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
    ) = build_capture(args, Some(probe), false)?;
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
    let mut capture_mode: &'static str = "dxgi";
    let mut cur_max_width: usize = args.max_width as usize;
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
    let mut power_save = true;
    let mut last_frame_hash: u64 = 0;
    let mut last_frame_change = Instant::now();
    let last_input_at = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start_epoch = Instant::now();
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
    }
    impl Drop for InputGuard {
        fn drop(&mut self) {
            drop(self.tx.take());
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let (input_tx, input_rx) = mpsc::channel::<Vec<InputEvent>>();
    let inp_ox = std::sync::Arc::clone(&origin_x);
    let inp_oy = std::sync::Arc::clone(&origin_y);
    let inp_ts = std::sync::Arc::clone(&last_input_at);
    let input_handle = std::thread::spawn(move || {
        let mut enigo = enigo::Enigo::new();
        while let Ok(events) = input_rx.recv() {
            inp_ts.store(
                start_epoch.elapsed().as_millis() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            let ox = inp_ox.load(std::sync::atomic::Ordering::Relaxed);
            let oy = inp_oy.load(std::sync::atomic::Ordering::Relaxed);
            input::apply_with_offset(&mut enigo, &events, ox, oy);
        }
        input::release_modifiers(&mut enigo);
    });
    let (p2p_ctrl_tx, p2p_ctrl_rx) = mpsc::channel::<p2p::P2pControl>();
    let p2p = p2p::P2pHandle::spawn(input_tx.clone(), p2p_ctrl_tx);
    let audio_guard = audio::AudioGuard::spawn(p2p.clone());
    let input_guard = InputGuard {
        tx: Some(input_tx),
        handle: Some(input_handle),
    };
    let mut last_status = Instant::now();
    let mut frames: u64 = 0;
    let mut captured: u64 = 0;
    let mut would_block: u64 = 0;
    let mut encode_err: u64 = 0;
    let mut encode_ms_total: u64 = 0;
    let mut capture_ms_total: u64 = 0;
    let mut last_frames: u64 = 0;
    let mut repeat_counter: u32 = 0;
    let mut last_idr_nudge = Instant::now() - Duration::from_secs(1);

    loop {
        // Drain control commands without blocking capture.
        loop {
            match rx.try_recv() {
                Ok(Command::Stop) => { eprintln!("stop command received"); return Ok(()); }
                Ok(Command::Lag { ms }) => {
                    if let Some(s) = qos.on_lag(ms) {
                        apply_qos(&mut encoder, base, w, h, s);
                    }
                }
                Ok(Command::Set {
                    bitrate_kbps,
                    fps,
                    auto_qos,
                    max_width,
                }) => {
                    let s = qos.set_manual(bitrate_kbps, fps, auto_qos);
                    if let Some(mw) = max_width {
                        cur_max_width = mw as usize;
                        if wgc.is_some() {
                            let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                            if nw != w || nh != h {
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
                                    eprintln!("wgc encoder resized to {w}x{h} ({encoder_name})");
                                }
                            }
                        }
                    }
                    apply_qos(&mut encoder, base, w, h, s);
                }
                Ok(Command::Input { events }) => {
                    if let Some(tx) = &input_guard.tx {
                        let _ = tx.send(events);
                    }
                }
                Ok(Command::WebrtcOffer { sdp }) => match p2p.accept_offer(sdp) {
                    Ok(answer) => status(serde_json::json!({
                        "event": "webrtc_answer",
                        "sdp": answer,
                    })),
                    Err(e) => status(serde_json::json!({
                        "event": "webrtc_error",
                        "error": format!("{e:#}"),
                    })),
                },
                Ok(Command::Privacy { enabled }) => {
                    privacy_p2p_active = false;
                    privacy.set_enabled(enabled);
                    status(serde_json::json!({
                        "event": "privacy",
                        "enabled": privacy.is_enabled(),
                    }));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => { eprintln!("control channel closed"); return Ok(()); }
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
                    if let Some(mw) = max_width {
                        cur_max_width = mw as usize;
                        if wgc.is_some() {
                            let (nw, nh) = compute_enc_dims(real_w, real_h, cur_max_width);
                            if nw != w || nh != h {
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
                                    eprintln!("wgc encoder resized to {w}x{h} ({encoder_name})");
                                }
                            }
                        }
                    }
                    apply_qos(&mut encoder, base, w, h, s);
                }
                p2p::P2pControl::Privacy { enabled } => {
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
                        "lock_screen" => {
                            input::lock_workstation();
                        }
                        "restart_explorer" => {
                            let _ = std::process::Command::new("cmd")
                                .args(["/C", "taskkill /F /IM explorer.exe & start explorer.exe"])
                                .spawn();
                        }
                        "force_idr" => {
                            let ratio = qos.state.bitrate_kbps as f32 / base.max(1) as f32;
                            let _ = encoder.set_quality(ratio);
                        }
                        _ => {}
                    }
                }
                p2p::P2pControl::ModifierMap { .. } => {}
            }
        }
        // Push monitor list whenever DataChannel finishes opening.
        if p2p.take_dc_opened() {
            monitors = wgc::list_monitors();
            send_monitors_dc(&p2p, &monitors, active_monitor_idx);
            secure_notice_sent = false;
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
        // Honor PLI/FIR or viewer-requested keyframe nudge (QSV emits IDR on set_quality).
        // Cooldown prevents PLI bursts from spamming keyframes and spiking bandwidth.
        if p2p.take_keyframe_request() && last_idr_nudge.elapsed() >= Duration::from_millis(250) {
            last_idr_nudge = Instant::now();
            let ratio = qos.state.bitrate_kbps as f32 / base.max(1) as f32;
            let _ = encoder.set_quality(ratio);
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
        if let Some(wc) = wgc.as_mut() {
            match wc.grab(frame_deadline) {
                Ok(Some((bgra, sw, sh, stride))) => {
                    let hval = sample_frame_hash(bgra);
                    if hval != last_frame_hash {
                        last_frame_hash = hval;
                        last_frame_change = Instant::now();
                    }
                    captured += 1;
                    capture_ms_total += t0.elapsed().as_millis() as u64;
                    rebuilds_without_frame = 0;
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
                    encode_ms_total += enc_t0.elapsed().as_millis() as u64;
                    match enc_res {
                        Ok(vf) => {
                            for f in vf.h264s().frames.iter() {
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &mut next_reconnect, &mut send_err);
                                frames += 1;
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
                    capture_ms_total += t0.elapsed().as_millis() as u64;
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    if !encoder.latency_free() && repeat_counter < 2 && !scaled_yuv.is_empty() {
                        repeat_counter += 1;
                        let ms = start.elapsed().as_millis() as i64;
                        if let Ok(vf) = encoder.encode_to_message(scrap::EncodeInput::YUV(&scaled_yuv), ms) {
                            for f in vf.h264s().frames.iter() {
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &mut next_reconnect, &mut send_err);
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
                        capturer = c;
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
                    } else {
                        return Err(anyhow::anyhow!("WGC failed ({e:#}) and GDI fallback failed"));
                    }
                }
            }
        } else {
            match capturer.frame(frame_deadline) {
                Ok(frame) => {
                    consecutive_capture_err = 0;
                    captured += 1;
                    capture_ms_total += t0.elapsed().as_millis() as u64;
                    if frame.valid() {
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
                        encode_ms_total += enc_t0.elapsed().as_millis() as u64;
                        match enc_res {
                            Ok(vf) => {
                                for f in vf.h264s().frames.iter() {
                                    send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &mut next_reconnect, &mut send_err);
                                    frames += 1;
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
                    capture_ms_total += t0.elapsed().as_millis() as u64;
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    if !encoder.latency_free() && repeat_counter < 2 {
                        repeat_counter += 1;
                        let ms = start.elapsed().as_millis() as i64;
                        // VRAM texture frames repeat via EncodeInput::Repeat;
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
                                send_resilient(&mut publisher, &p2p, args, &f.data, f.pts, &mut next_reconnect, &mut send_err);
                                frames += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    // Capture error (e.g. DXGI_ERROR_ACCESS_LOST -> ConnectionReset,
                    // DXGI_ERROR_INVALID_CALL -> InvalidData). Never drop the RTSP
                    // publisher here; rebuild capturer+encoder after 3 consecutive
                    // failures, or exit for ffmpeg fallback if rebuilds keep failing.
                    consecutive_capture_err += 1;
                    if !secure_notice_sent && consecutive_capture_err >= 3 && p2p.is_connected() {
                        secure_notice_sent = true;
                        p2p.send_dc_json(serde_json::json!({
                            "type": "notice",
                            "code": "secure_desktop",
                            "message": "画面采集受阻（可能处于锁屏 / UAC 安全桌面），解锁后自动恢复",
                        }).to_string());
                    }
                    eprintln!(
                        "capture error ({consecutive_capture_err}): {e} kind={:?} raw_os_error={:?}",
                        e.kind(),
                        e.raw_os_error()
                    );
                    ensure_connected(&mut publisher, args, &p2p, &mut next_reconnect);
                    if consecutive_capture_err >= 3 {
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
                                capturer = c;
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
                    std::thread::sleep(Duration::from_millis(100));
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

/// Send one frame, surviving transport failures. On error
/// (e.g. Windows UDP WSAECONNRESET when the server UDP port is
/// unreachable) DROP the old publisher first and reconnect over
/// TCP on a later frame. Reconnecting while the old session is
/// still alive lets the old session's close tear down the path
/// the new session just claimed (publishing -> EOF after ~1s).
/// Failures never kill the loop: capture/status keep running
/// and reconnect retries with backoff until it succeeds.
fn send_resilient(
    publisher: &mut Option<rtsp::Publisher>,
    p2p: &p2p::P2pHandle,
    args: &Args,
    data: &[u8],
    pts: i64,
    next_reconnect: &mut Instant,
    send_err: &mut u64,
) {
    p2p.send_frame(data, (pts.max(0) as u64) * 90);
    // Save ~50% uplink bandwidth while direct WebRTC P2P is active;
    // resume RTSP automatically if P2P disconnects.
    if p2p.is_connected() {
        return;
    }
    ensure_connected(publisher, args, p2p, next_reconnect);
    if let Some(pub_) = publisher.as_mut() {
        if let Err(e) = pub_.send_frame(data, pts) {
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
