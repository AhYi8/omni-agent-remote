//! Capture setup, display ordering, hardware codec probing, and H.264 encoder assembly.

/// Whether a `capturer.frame()` error is just "no new frame yet"
/// (vs. a broken/invalidated DXGI duplication that needs rebuilding).
///
/// Note: `capturer.frame()` only performs screen capture; `scrap` maps
/// DXGI errors such as `DXGI_ERROR_ACCESS_LOST` -> `ConnectionReset`
/// and `DXGI_ERROR_INVALID_CALL` -> `InvalidData` with
/// `raw_os_error=None`. None of these are network errors, so they must
/// never drop the RTSP publisher -- instead we rebuild the capturer.
pub fn is_transient_capture_wait(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Order displays to try: primary first, then the rest by name.
/// A virtual display (UU/GameViewer) may hold the primary slot;
/// if its adapter has no encoder we retry the next display.
pub fn display_order(meta: &[(String, bool)]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..meta.len()).collect();
    idx.sort_by(|&a, &b| {
        meta[b]
            .1
            .cmp(&meta[a].1)
            .then_with(|| meta[a].0.cmp(&meta[b].0))
    });
    idx
}

#[cfg(target_os = "windows")]
mod imp {
    use super::display_order;
    use crate::control::status;
    use crate::scale::compute_enc_dims;
    use crate::{qos, Args};
    use scrap::codec::{base_bitrate, Encoder, EncoderCfg};
    use scrap::hwcodec::HwRamEncoder;
    use scrap::vram::VRamEncoder;
    use scrap::{Capturer, Display, TraitCapturer};
    use std::time::{Duration, Instant};

    fn hwcodec_cache_path() -> Option<std::path::PathBuf> {
        std::env::current_exe()
            .ok()?
            .parent()
            .map(|d| d.join("hwcodec-cache.json"))
    }

    pub fn probe_hwcodec() {
        // Cached probe result: the child-process probe costs
        // seconds on old CPUs and the hardware does not change
        // between sessions. Delete hwcodec-cache.json to re-probe.
        if let Some(path) = hwcodec_cache_path() {
            if let Ok(json) = std::fs::read_to_string(&path) {
                let json = json.trim().to_string();
                if json.len() > 2 {
                    eprintln!("hwcodec config (cached)");
                    scrap::hwcodec::HwCodecConfig::set(json);
                    return;
                }
            }
        }
        // Mirror RustDesk: probe in a child process, set config
        // from its JSON. Fall back to in-process probe.
        let json = (|| -> Option<String> {
            let exe = std::env::current_exe().ok()?;
            let mut child = std::process::Command::new(exe)
                .arg("--check-hwcodec-config")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    _ => {
                        let _ = child.kill();
                        return None;
                    }
                }
            }
            let out = child.wait_with_output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() { None } else { Some(text) }
        })()
        .unwrap_or_else(|| {
            log::warn!("hwcodec child probe failed, probing in-process");
            scrap::hwcodec::check_available_hwcodec()
        });
        eprintln!("hwcodec config: {json}");
        if let Some(path) = hwcodec_cache_path() {
            let _ = std::fs::write(&path, &json);
        }
        scrap::hwcodec::HwCodecConfig::set(json);
    }

    pub type CaptureSetup = (
        Capturer,
        Encoder,
        String,
        String,
        usize,
        usize,
        usize,
        usize,
        u32,
    );

    /// Enumerate displays, build capturer + hardware encoder.
    /// Used at startup and to rebuild after sustained capture
    /// transport errors (DXGI capturer失效时重建; 失败则退出走
    /// agent.ps1 ffmpeg 回退, 永不死循环黑屏).
    pub fn build_capture(
        args: &Args,
        probe: Option<std::thread::JoinHandle<()>>,
        use_gdi: bool,
    ) -> anyhow::Result<CaptureSetup> {
        // scrap's Display::primary() is unimplemented upstream
        // (always NotFound "entity not found"); RustDesk itself
        // enumerates Display::all() and picks is_primary().
        let displays = Display::all()
            .map_err(|e| anyhow::anyhow!("enumerate displays (Display::all): {e}"))?;
        if displays.is_empty() {
            anyhow::bail!("enumerate displays: no displays found");
        }
        let meta: Vec<(String, bool)> = displays
            .iter()
            .map(|d| (d.name(), d.is_primary()))
            .collect();
        for (d, (name, primary)) in displays.iter().zip(&meta) {
            eprintln!(
                "display {name} {}x{} primary={primary} online={} origin={:?} adapter_luid={:?}",
                d.width(),
                d.height(),
                d.is_online(),
                d.origin(),
                d.adapter_luid()
            );
        }
        // Try each display: a virtual display's adapter may have
        // no hardware encoder while the physical one does.
        let mut displays: Vec<Option<Display>> =
            displays.into_iter().map(Some).collect();
        let mut last_err = String::new();
        let mut chosen = None;
        if let Some(probe) = probe { let _ = probe.join(); }
        for idx in display_order(&meta) {
            let display = displays[idx].take().unwrap();
            let display_name = display.name();
            let real_w = display.width();
            let real_h = display.height();
            // Honor --max-width on the DXGI path too: encoding native
            // 2560x1600 when the viewer asked for 1920 left dell Chrome
            // black at 0fps while the sender happily encoded 11fps
            // (2026-12-24). Downscaling needs CPU YUV buffers, so it
            // forces HwRamEncoder below (VRAM zero-copy cannot resize);
            // session.rs scale_nv12/scale_i420 handles the resize.
            let (enc_w, enc_h) = compute_enc_dims(real_w, real_h, args.max_width as usize);
            let downscale = enc_w < real_w || enc_h < real_h;
            let base = base_bitrate(enc_w as u32, enc_h as u32).max(1);
            let quality = args.bitrate_kbps as f32 / base as f32;
            let mut capturer = match Capturer::new(display) {
                Ok(c) => c,
                Err(e) => {
                    last_err = format!("capturer {display_name}: {e}");
                    eprintln!("{last_err}, trying next display");
                    continue;
                }
            };
            if use_gdi && !capturer.set_gdi() {
                last_err = format!("capturer {display_name}: set_gdi failed");
                eprintln!("{last_err}, trying next display");
                continue;
            }
            match make_encoder(&capturer, enc_w, enc_h, quality, use_gdi || downscale) {
                Ok((encoder, encoder_name)) => {
                    chosen = Some((
                        capturer,
                        encoder,
                        encoder_name,
                        display_name,
                        real_w,
                        real_h,
                        enc_w,
                        enc_h,
                        base,
                    ));
                    break;
                }
                Err(e) => {
                    last_err = format!("encoder on {display_name}: {e:#}");
                    eprintln!("{last_err}, trying next display");
                }
            }
        }
        let (mut capturer, encoder, encoder_name, _display_name, real_w, real_h, w, h, base) =
            chosen.ok_or_else(|| {
                anyhow::anyhow!("no display with a hardware H.264 encoder ({last_err})")
            })?;
        // Mirror RustDesk video_service: VRAM encoders consume the
        // DXGI texture directly (input_texture), so the capturer
        // must output textures. Without this, frame.to() runs CPU
        // pixfmt conversion against the VRAM encoder's placeholder
        // BGRA yuvfmt and dies with "unsupported pixfmt conversion:
        // BGRA -> BGRA". HWRAM encoders get pixel buffers and
        // convert BGRA -> NV12 as before.
        capturer.set_output_texture(encoder.input_texture());
        Ok((
            capturer, encoder, encoder_name, _display_name, real_w, real_h, w, h, base,
        ))
    }

    pub fn apply_qos(encoder: &mut Encoder, base: u32, w: usize, h: usize, s: qos::QosState) {
        // Hot bitrate change -- the whole point: no restart.
        let ratio = s.bitrate_kbps as f32 / base.max(1) as f32;
        if let Err(e) = encoder.set_quality(ratio) {
            log::warn!("set_quality: {e}");
        }
        status(serde_json::json!({
            "event": "qos", "fps": s.fps, "bitrate_kbps": s.bitrate_kbps,
            "enc_w": w, "enc_h": h,
        }));
    }

    pub fn make_hwram_encoder(w: usize, h: usize, quality: f32) -> anyhow::Result<(Encoder, String)> {
        use scrap::CodecFormat;
        match HwRamEncoder::try_get(CodecFormat::H264) {
            Some(hw) => {
                let name = format!("hwram:{}", hw.name);
                let cfg = EncoderCfg::HWRAM(scrap::hwcodec::HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: w,
                    height: h,
                    quality,
                    keyframe_interval: Some(90),
                });
                let enc = Encoder::new(cfg, false)
                    .map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
                Ok((enc, name))
            }
            None => anyhow::bail!("hwram: no hardware H.264 encoder found"),
        }
    }

    fn make_encoder(
        capturer: &Capturer,
        w: usize,
        h: usize,
        quality: f32,
        use_gdi: bool,
    ) -> anyhow::Result<(Encoder, String)> {
        use scrap::CodecFormat;
        // VRAM zero-copy first (dell-class old CPU), then HW RAM.
        // In GDI mode, frames are CPU pixel buffers (not DXGI textures),
        // so skip VRamEncoder and use HwRamEncoder directly.
        let mut errors: Vec<String> = Vec::new();
        if !use_gdi {
            match VRamEncoder::try_get(&capturer.device(), CodecFormat::H264) {
                Some(feature) => {
                    let name = format!("vram:{:?}", feature.driver);
                    let cfg = EncoderCfg::VRAM(scrap::vram::VRamEncoderConfig {
                        device: capturer.device(),
                        width: w,
                        height: h,
                        quality,
                        feature,
                        keyframe_interval: Some(90),
                    });
                    match Encoder::new(cfg, false) {
                        Ok(enc) => return Ok((enc, name)),
                        Err(e) => {
                            log::warn!("vram encoder {name} failed, trying hwram: {e}");
                            errors.push(format!("{name}: {e}"));
                        }
                    }
                }
                None => errors.push("vram: no H.264 feature on capture adapter".into()),
            }
        }
        match HwRamEncoder::try_get(CodecFormat::H264) {
            Some(hw) => {
                let name = format!("hwram:{}", hw.name);
                let cfg = EncoderCfg::HWRAM(scrap::hwcodec::HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: w,
                    height: h,
                    quality,
                    keyframe_interval: Some(90),
                });
                match Encoder::new(cfg, false) {
                    Ok(enc) => return Ok((enc, name)),
                    Err(e) => errors.push(format!("{name}: {e}")),
                }
            }
            None => errors.push("hwram: no hardware H.264 encoder found".into()),
        }
        anyhow::bail!(
            "no hardware H.264 encoder available ({})",
            errors.join("; ")
        )
    }
}

#[cfg(target_os = "windows")]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::{display_order, is_transient_capture_wait};
    use std::io::ErrorKind;

    #[test]
    fn dxgi_fatal_errors_trigger_capturer_rebuild() {
        // DXGI_ERROR_ACCESS_LOST -> ConnectionReset,
        // DXGI_ERROR_INVALID_CALL -> InvalidData,
        // DXGI_ERROR_SESSION_DISCONNECTED -> ConnectionAborted.
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::InvalidData,
            ErrorKind::ConnectionAborted,
            ErrorKind::AddrNotAvailable,
            ErrorKind::PermissionDenied,
            ErrorKind::Other,
        ] {
            assert!(!is_transient_capture_wait(kind), "{kind:?}");
        }
    }

    #[test]
    fn wait_timeouts_do_not_rebuild_capturer() {
        assert!(is_transient_capture_wait(ErrorKind::WouldBlock));
        assert!(is_transient_capture_wait(ErrorKind::TimedOut));
    }

    #[test]
    fn primary_first_then_by_name() {
        let meta = vec![
            (r"\\.\DISPLAY2".to_string(), false),
            (r"\\.\DISPLAY9".to_string(), true),
            (r"\\.\DISPLAY1".to_string(), false),
        ];
        assert_eq!(display_order(&meta), vec![1, 2, 0]);
    }
}
