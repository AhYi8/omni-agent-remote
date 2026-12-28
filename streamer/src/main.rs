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
//!   {"cmd":"set","mode":"watch","capability":"control"}  permission
//!   {"cmd":"input","events":[{...}]}       enigo key/mouse injection
//!   {"cmd":"stop"}

mod audio;
mod capture;
mod clipboard;
mod control;
mod cursor;
mod file_transfer;
mod input;
mod privacy;
mod qos;
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
mod video_queue;
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
mod frame_metrics;
#[cfg(any(test, target_os = "windows", target_os = "macos"))]
mod p2p_pace;
mod rtsp;
mod scale;
mod secure_desktop;
#[cfg(target_os = "windows")]
mod secure;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod p2p;
mod mac_input;
mod permission;
// macOS 推流端纯决策逻辑，平台无关以便在任意平台跑单测
mod macos_logic;
// Windows 推流端纯决策逻辑，平台无关以便在任意平台跑单测
mod win_logic;
// Windows 显示器唤醒与安全桌面判定（仅标准系统 API）
#[cfg(target_os = "windows")]
mod win_display;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod session;
#[cfg(target_os = "windows")]
mod wgc;

pub use input::InputEvent;
pub use scale::sample_frame_hash;

use control::{spawn_stdin, status, Command};
use std::sync::mpsc;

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
    /// Gateway-issued session permission (agent launch args only).
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub remote_mode: permission::Mode,
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub remote_capability: permission::Mode,
    /// Pre-DPI-awareness logical primary screen size on Windows (for WHEP HTTP fallback input).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub logical_primary: Option<(i32, i32)>,
}

fn parse_args() -> anyhow::Result<Args> {
    let mut a = Args {
        rtsp_url: String::new(),
        width: 1280,
        height: 800,
        max_width: 1920,
        fps: 15,
        bitrate_kbps: 800,
        max_bitrate_kbps: 24000,
        max_fps: 60,
        prefer_udp: true,
        remote_mode: permission::Mode::Control,
        remote_capability: permission::Mode::Control,
        logical_primary: None,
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
            "--remote-mode" => {
                if let Some(m) = permission::Mode::parse(Some(&v)) {
                    a.remote_mode = m;
                }
            }
            "--remote-capability" => {
                if let Some(m) = permission::Mode::parse(Some(&v)) {
                    a.remote_capability = m;
                }
            }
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

fn main() {
    #[cfg(target_os = "windows")]
    if let Some(code) = secure::run_mode() {
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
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
    let mut args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            status(serde_json::json!({"event":"error","message":e.to_string()}));
            std::process::exit(2);
        }
    };
    #[cfg(target_os = "windows")]
    {
        args.logical_primary = win_display::enable_per_monitor_dpi_awareness();
    }
    let (tx, rx) = mpsc::channel::<Command>();
    spawn_stdin(tx);
    #[cfg(target_os = "windows")]
    let result = session::run(&args, rx);
    #[cfg(target_os = "macos")]
    let result = macos::run(&args, rx);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let result = {
        let _ = rx;
        Err(anyhow::anyhow!(
            "streamer capture is Windows/macOS-only in this build"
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
