//! win-agent-streamer: native remote-desktop publisher.
//!
//! Capture/encode reuse RustDesk components (scrap DXGI + hwcodec
//! hardware H.264, VRAM zero-copy when available); this binary is a
//! thin shell: capture -> encode -> RTSP publish to the gateway's
//! MediaMTX, with hot bitrate/fps adjustment (no restart, invisible
//! gear changes) driven by viewer lag feedback.
//!
//! Control channel: JSON lines on stdin, status JSON lines on stdout.
//! agent.ps1 spawns us, forwards gateway feedback/input, and falls
//! back to the ffmpeg pipeline if we exit or report an error.
//!
//! Commands:
//!   {"cmd":"lag","ms":220}                 viewer lag sample -> QoS
//!   {"cmd":"set","bitrate_kbps":1500,"fps":30}
//!   {"cmd":"input","events":[{...}]}       enigo key/mouse injection
//!   {"cmd":"stop"}

mod audio;
mod clipboard;
mod cursor;
mod file_transfer;
mod privacy;
mod qos;
mod rtsp;
mod scale;
#[cfg(target_os = "windows")]
mod p2p;
#[cfg(target_os = "windows")]
mod wgc;

use serde::Deserialize;
use std::io::BufRead;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    Lag {
        ms: u32,
    },
    Set {
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
        max_width: Option<u32>,
    },
    Input {
        events: Vec<InputEvent>,
    },
    WebrtcOffer {
        sdp: String,
    },
    Privacy {
        enabled: bool,
    },
    Stop,
}

#[derive(Debug, Deserialize, Clone)]
pub struct InputEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub button: Option<String>,
    pub delta_x: Option<i32>,
    pub delta_y: Option<i32>,
    pub key: Option<String>,
    pub text: Option<String>,
}

pub struct Args {
    pub rtsp_url: String,
    pub width: u32,
    pub height: u32,
    pub max_width: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub max_fps: u32,
    pub prefer_udp: bool,
}

fn parse_args() -> anyhow::Result<Args> {
    let mut a = Args {
        rtsp_url: String::new(),
        width: 1280,
        height: 800,
        max_width: 1920,
        fps: 15,
        bitrate_kbps: 800,
        max_bitrate_kbps: 12000,
        max_fps: 60,
        prefer_udp: true,
    };
    let argv: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < argv.len() {
        let v = argv.get(i + 1).cloned().unwrap_or_default();
        match argv[i].as_str() {
            "--rtsp-url" => a.rtsp_url = v,
            "--width" => a.width = v.parse().unwrap_or(a.width),
            "--height" => a.height = v.parse().unwrap_or(a.height),
            "--max-width" => a.max_width = v.parse().unwrap_or(a.max_width),
            "--fps" => a.fps = v.parse().unwrap_or(a.fps),
            "--bitrate-kbps" => a.bitrate_kbps = v.parse().unwrap_or(a.bitrate_kbps),
            "--max-bitrate-kbps" => a.max_bitrate_kbps = v.parse().unwrap_or(a.max_bitrate_kbps),
            "--max-fps" => a.max_fps = v.parse().unwrap_or(a.max_fps),
            "--tcp" => {
                a.prefer_udp = false;
                i += 1;
                continue;
            }
            "--version" => {
                println!("streamer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => eprintln!("unknown arg: {other}"),
        }
        i += 2;
    }
    if a.rtsp_url.is_empty() {
        anyhow::bail!("--rtsp-url required");
    }
    // H.264 needs even dimensions.
    a.width &= !1;
    a.height &= !1;
    Ok(a)
}

/// Whether a `capturer.frame()` error is just "no new frame yet"
/// (vs. a broken/invalidated DXGI duplication that needs rebuilding).
///
/// Note: `capturer.frame()` only performs screen capture; `scrap` maps
/// DXGI errors such as `DXGI_ERROR_ACCESS_LOST` -> `ConnectionReset`
/// and `DXGI_ERROR_INVALID_CALL` -> `InvalidData` with
/// `raw_os_error=None`. None of these are network errors, so they must
/// never drop the RTSP publisher -- instead we rebuild the capturer.
fn is_transient_capture_wait(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn status(json: serde_json::Value) {
    println!("{json}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn spawn_stdin(tx: mpsc::Sender<Command>) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match lock.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Command>(&line) {
                        Ok(cmd) => {
                            if tx.send(cmd).is_err() {
                                break;
                            }
                        }
                        Err(e) => eprintln!("bad command: {e}"),
                    }
                }
                Err(e) => {
                    eprintln!("stdin read error: {e}");
                    break;
                }
            }
        }
        let _ = tx.send(Command::Stop);
    });
}

fn main() {
    env_logger::init();
    // RustDesk probes hardware codecs in a child process (the probe
    // can crash/hang on broken drivers) and feeds the JSON result
    // back via HwCodecConfig::set. Without this step the config is
    // empty and both VRamEncoder::try_get and HwRamEncoder::try_get
    // always return None -- exactly the dell failure.
    if std::env::args().any(|a| a == "--check-hwcodec-config") {
        #[cfg(target_os = "windows")]
        println!("{}", scrap::hwcodec::check_available_hwcodec());
        #[cfg(not(target_os = "windows"))]
        println!("{{}}");
        return;
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            status(serde_json::json!({"event":"error","message":e.to_string()}));
            std::process::exit(2);
        }
    };
    let (tx, rx) = mpsc::channel::<Command>();
    spawn_stdin(tx);
    #[cfg(target_os = "windows")]
    let result = windows::run(&args, rx);
    #[cfg(not(target_os = "windows"))]
    let result = {
        let _ = rx;
        Err(anyhow::anyhow!(
            "streamer capture is Windows-only in this build"
        ))
    };
    match result {
        Ok(()) => status(serde_json::json!({"event":"stopped"})),
        Err(e) => {
            status(serde_json::json!({"event":"error","message":format!("{e:#}")}));
            std::process::exit(1);
        }
    }
}

/// Fast FNV-1a hash sampling ~256 evenly spaced 4-byte pixels to detect static
/// desktop frames in <0.02ms without touching the whole framebuffer.
pub fn sample_frame_hash(buf: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let len = buf.len();
    if len == 0 {
        return h;
    }
    let step = (len / 1024).max(4);
    let mut i = 0usize;
    while i + 3 < len {
        let px = u32::from_ne_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
        h ^= px as u64;
        h = h.wrapping_mul(0x100000001b3);
        i += step;
    }
    h
}

/// Order displays to try: primary first, then the rest by name.
/// A virtual display (UU/GameViewer) may hold the primary slot;
/// if its adapter has no encoder we retry the next display.
fn display_order(meta: &[(String, bool)]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..meta.len()).collect();
    idx.sort_by(|&a, &b| {
        meta[b]
            .1
            .cmp(&meta[a].1)
            .then_with(|| meta[a].0.cmp(&meta[b].0))
    });
    idx
}

/// Compute aspect-preserving, even encoder dimensions capped at `max_width`
/// (0 = native resolution).
fn compute_enc_dims(real_w: usize, real_h: usize, max_w: usize) -> (usize, usize) {
    if max_w == 0 || real_w <= max_w {
        return ((real_w & !1).max(2), (real_h & !1).max(2));
    }
    let enc_w = (max_w & !1).max(2);
    let enc_h = (((real_h as u64 * enc_w as u64) / real_w.max(1) as u64) as usize & !1).max(2);
    (enc_w, enc_h)
}

/// Fast NV12 downscaler (nearest integer coordinate map).
/// Expects tightly-packed Y (sw*sh) + interleaved UV (sw*sh/2).
fn scale_nv12(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
    let sy_len = sw * sh;
    let dy_len = dw * dh;
    if src.len() < sy_len + sy_len / 2 || dw == 0 || dh == 0 {
        return false;
    }
    dst.resize(dy_len + dy_len / 2, 0);
    // Y plane
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let src_row = &src[sy * sw..(sy + 1) * sw];
        let dst_row = &mut dst[y * dw..(y + 1) * dw];
        for x in 0..dw {
            let sx = (x * sw) / dw;
            dst_row[x] = src_row[sx];
        }
    }
    // Interleaved UV plane (half height, pairs of bytes)
    let sh_uv = sh / 2;
    let dh_uv = dh / 2;
    let sw_uv = sw / 2;
    let dw_uv = dw / 2;
    let src_uv = &src[sy_len..];
    let dst_uv = &mut dst[dy_len..];
    for y in 0..dh_uv {
        let sy = (y * sh_uv) / dh_uv;
        let sr = sy * sw;
        let dr = y * dw;
        for x in 0..dw_uv {
            let sx = (x * sw_uv) / dw_uv;
            dst_uv[dr + x * 2] = src_uv[sr + sx * 2];
            dst_uv[dr + x * 2 + 1] = src_uv[sr + sx * 2 + 1];
        }
    }
    true
}

/// Fast I420 downscaler. Expects tightly-packed Y + U + V planes.
fn scale_i420(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
    let sy_len = sw * sh;
    let su_len = (sw / 2) * (sh / 2);
    let dy_len = dw * dh;
    let du_len = (dw / 2) * (dh / 2);
    if src.len() < sy_len + su_len * 2 || dw == 0 || dh == 0 {
        return false;
    }
    dst.resize(dy_len + du_len * 2, 0);
    // Y
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let sr = &src[sy * sw..(sy + 1) * sw];
        let dr = &mut dst[y * dw..(y + 1) * dw];
        for x in 0..dw {
            dr[x] = sr[(x * sw) / dw];
        }
    }
    // U and V
    let (sh_uv, sw_uv, dh_uv, dw_uv) = (sh / 2, sw / 2, dh / 2, dw / 2);
    for plane in 0..2 {
        let s_off = sy_len + plane * su_len;
        let d_off = dy_len + plane * du_len;
        for y in 0..dh_uv {
            let sy = (y * sh_uv) / dh_uv;
            let sr = s_off + sy * sw_uv;
            let dr = d_off + y * dw_uv;
            for x in 0..dw_uv {
                dst[dr + x] = src[sr + (x * sw_uv) / dw_uv];
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{compute_enc_dims, display_order, is_transient_capture_wait, scale_i420, scale_nv12};
    use std::io::ErrorKind;

    #[test]
    fn enc_dims_caps_and_preserves_aspect() {
        assert_eq!(compute_enc_dims(2560, 1600, 1920), (1920, 1200));
        assert_eq!(compute_enc_dims(2560, 1600, 0), (2560, 1600));
        assert_eq!(compute_enc_dims(1920, 1080, 1920), (1920, 1080));
        assert_eq!(compute_enc_dims(1280, 720, 1920), (1280, 720));
    }

    #[test]
    fn yuv_downscalers_produce_exact_size() {
        let src = vec![42u8; 8 * 8 * 3 / 2];
        let mut dst = Vec::new();
        assert!(scale_nv12(&src, 8, 8, 4, 4, &mut dst));
        assert_eq!(dst.len(), 4 * 4 * 3 / 2);
        assert!(dst.iter().all(|&b| b == 42));
        dst.clear();
        assert!(scale_i420(&src, 8, 8, 4, 4, &mut dst));
        assert_eq!(dst.len(), 4 * 4 * 3 / 2);
        assert!(dst.iter().all(|&b| b == 42));
    }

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
    fn frame_hash_detects_change() {
        let mut a = vec![0u8; 4096];
        let b = a.clone();
        assert_eq!(super::sample_frame_hash(&a), super::sample_frame_hash(&b));
        a[2048] = 42;
        assert_ne!(super::sample_frame_hash(&a), super::sample_frame_hash(&b));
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

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use scrap::codec::{base_bitrate, Encoder, EncoderApi, EncoderCfg};
    use scrap::hwcodec::HwRamEncoder;
    use scrap::vram::VRamEncoder;
    use scrap::{Capturer, Display, TraitCapturer};
    use std::time::Duration as StdDuration;

    fn hwcodec_cache_path() -> Option<std::path::PathBuf> {
        std::env::current_exe()
            .ok()?
            .parent()
            .map(|d| d.join("hwcodec-cache.json"))
    }

    fn probe_hwcodec() {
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

    type CaptureSetup = (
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
    fn build_capture(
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
        for idx in super::display_order(&meta) {
            let display = displays[idx].take().unwrap();
            let display_name = display.name();
            let real_w = display.width();
            let real_h = display.height();
            // Match encoder dimensions to the captured frame for scrap DXGI/GDI
            // (VRam zero-copy requires src <= dst; scrap frame.to does not resize).
            // WGC path uses scale::bgra_to_{nv12,i420}_scaled for live downscaling.
            let enc_w = (real_w & !1).max(2);
            let enc_h = (real_h & !1).max(2);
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
            match make_encoder(&capturer, enc_w, enc_h, quality, use_gdi) {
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
        let mut wgc: Option<super::wgc::WgcCapturer> = None;
        let mut capture_mode: &'static str = "dxgi";
        let mut cur_max_width: usize = args.max_width as usize;
        let mut privacy = super::privacy::PrivacyScreen::new();
        let mut privacy_p2p_active = false;
        let mut monitors = super::wgc::list_monitors();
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
        let mut last_input_at = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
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
                super::input::apply_with_offset(&mut enigo, &events, ox, oy);
            }
            super::input::release_modifiers(&mut enigo);
        });
        let (p2p_ctrl_tx, p2p_ctrl_rx) = mpsc::channel::<super::p2p::P2pControl>();
        let p2p = super::p2p::P2pHandle::spawn(input_tx.clone(), p2p_ctrl_tx);
        let audio_guard = super::audio::AudioGuard::spawn(p2p.clone());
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
                                let (nw, nh) = super::compute_enc_dims(real_w, real_h, cur_max_width);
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
                    super::p2p::P2pControl::Config {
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
                                let (nw, nh) = super::compute_enc_dims(real_w, real_h, cur_max_width);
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
                    super::p2p::P2pControl::Privacy { enabled } => {
                        privacy_p2p_active = enabled;
                        privacy.set_enabled(enabled);
                        status(serde_json::json!({
                            "event": "privacy",
                            "enabled": privacy.is_enabled(),
                        }));
                    }
                    super::p2p::P2pControl::Audio { enabled } => {
                        audio_guard.set_enabled(enabled);
                        eprintln!("audio enabled={enabled}");
                    }
                    super::p2p::P2pControl::Monitor { index } => {
                        monitors = super::wgc::list_monitors();
                        if let Some(mon) = monitors.iter().find(|m| m.index == index).cloned() {
                            match super::wgc::WgcCapturer::new_monitor(mon.hmon, mon.x, mon.y) {
                                Ok(wc) => {
                                    let rw = wc.width;
                                    let rh = wc.height;
                                    let (nw, nh) = super::compute_enc_dims(rw, rh, cur_max_width);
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
                    super::p2p::P2pControl::Action { name } => {
                        match name.as_str() {
                            "lock_screen" => {
                                super::input::lock_workstation();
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
                }
            }
            // Push monitor list whenever DataChannel finishes opening.
            if p2p.take_dc_opened() {
                monitors = super::wgc::list_monitors();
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
                        let hval = super::sample_frame_hash(bgra);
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
                            scrap::Pixfmt::NV12 => super::scale::bgra_to_nv12_scaled(
                                bgra, stride, sw, sh, &mut scaled_yuv, w, h, ys, us, yf.u,
                            ),
                            scrap::Pixfmt::I420 => super::scale::bgra_to_i420_scaled(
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
                                    super::scale_nv12(&yuv, real_w, real_h, w, h, &mut scaled_yuv)
                                }
                                scrap::Pixfmt::I420 => {
                                    super::scale_i420(&yuv, real_w, real_h, w, h, &mut scaled_yuv)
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
                Err(e) if super::is_transient_capture_wait(e.kind()) => {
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
                            match super::wgc::WgcCapturer::new_primary() {
                                Ok(wc) => {
                                    let rw = wc.width;
                                    let rh = wc.height;
                                    let (nw, nh) = super::compute_enc_dims(rw, rh, cur_max_width);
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

    fn send_monitors_dc(p2p: &super::p2p::P2pHandle, monitors: &[super::wgc::MonitorInfo], active: usize) {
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
        p2p: &super::p2p::P2pHandle,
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
        p2p: &super::p2p::P2pHandle,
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

    fn apply_qos(encoder: &mut Encoder, base: u32, w: usize, h: usize, s: qos::QosState) {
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

    fn make_hwram_encoder(w: usize, h: usize, quality: f32) -> anyhow::Result<(Encoder, String)> {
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
mod input {
    use super::InputEvent;
    use enigo::{Key, KeyboardControllable, MouseButton, MouseControllable};

    pub fn release_modifiers(enigo: &mut enigo::Enigo) {
        for key in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
            enigo.key_up(key);
        }
    }

    pub fn lock_workstation() {
        #[link(name = "user32")]
        extern "system" {
            fn LockWorkStation() -> i32;
        }
        unsafe {
            let _ = LockWorkStation();
        }
    }

    pub fn apply(enigo: &mut enigo::Enigo, events: &[InputEvent]) {
        apply_with_offset(enigo, events, 0, 0);
    }

    pub fn apply_with_offset(enigo: &mut enigo::Enigo, events: &[InputEvent], ox: i32, oy: i32) {
        for ev in events {
            match ev.kind.as_str() {
                "move" => {
                    if let (Some(x), Some(y)) = (ev.x, ev.y) {
                        enigo.mouse_move_to(ox + x, oy + y);
                    }
                }
                "down" | "up" => {
                    if let (Some(x), Some(y)) = (ev.x, ev.y) {
                        enigo.mouse_move_to(ox + x, oy + y);
                    }
                    let btn = match ev.button.as_deref() {
                        Some("right") => MouseButton::Right,
                        Some("middle") => MouseButton::Middle,
                        _ => MouseButton::Left,
                    };
                    if ev.kind == "down" {
                        let _ = enigo.mouse_down(btn);
                    } else {
                        enigo.mouse_up(btn);
                    }
                }
                "wheel" => {
                    if let (Some(x), Some(y)) = (ev.x, ev.y) {
                        enigo.mouse_move_to(ox + x, oy + y);
                    }
                    let dy = ev.delta_y.unwrap_or(0);
                    let dx = ev.delta_x.unwrap_or(0);
                    if dy != 0 {
                        enigo.mouse_scroll_y(dy);
                    }
                    if dx != 0 {
                        enigo.mouse_scroll_x(dx);
                    }
                }
                "key_down" | "key_up" => {
                    if let Some(name) = ev.key.as_deref() {
                        match map_key(name) {
                            Some(k) => {
                                if ev.kind == "key_down" {
                                    let _ = enigo.key_down(k);
                                } else {
                                    enigo.key_up(k);
                                }
                            }
                            None => eprintln!("input: unmapped key {name:?}"),
                        }
                    }
                }
                "text" => {
                    if let Some(t) = &ev.text {
                        let filtered: String = t.chars().filter(|&c| c != '\r').collect();
                        eprintln!("input: text len={}", filtered.chars().count());
                        for part in filtered.split('\n').enumerate() {
                            if part.0 > 0 {
                                enigo.key_click(Key::Return);
                            }
                            if !part.1.is_empty() {
                                enigo.key_sequence(part.1);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn map_key(name: &str) -> Option<Key> {
        Some(match name {
            "Escape" => Key::Escape,
            "Tab" => Key::Tab,
            "Enter" => Key::Return,
            "Backspace" => Key::Backspace,
            "Delete" => Key::Delete,
            "Insert" => Key::Insert,
            "Home" => Key::Home,
            "End" => Key::End,
            "PageUp" => Key::PageUp,
            "PageDown" => Key::PageDown,
            "ArrowUp" => Key::UpArrow,
            "ArrowDown" => Key::DownArrow,
            "ArrowLeft" => Key::LeftArrow,
            "ArrowRight" => Key::RightArrow,
            "Shift" => Key::Shift,
            "Control" => Key::Control,
            "Alt" => Key::Alt,
            "Meta" => Key::Meta,
            "CapsLock" => Key::CapsLock,
            " " | "Space" => Key::Space,
            "F1" => Key::F1,
            "F2" => Key::F2,
            "F3" => Key::F3,
            "F4" => Key::F4,
            "F5" => Key::F5,
            "F6" => Key::F6,
            "F7" => Key::F7,
            "F8" => Key::F8,
            "F9" => Key::F9,
            "F10" => Key::F10,
            "F11" => Key::F11,
            "F12" => Key::F12,
            s if s.chars().count() == 1 => Key::Layout(s.chars().next().unwrap()),
            _ => return None,
        })
    }
}
