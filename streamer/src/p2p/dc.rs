//! DataChannel JSON envelope schema and message parser for WebRTC P2P.

use serde::Deserialize;

use crate::InputEvent;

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
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ModifierMap {
        meta: String,
        alt: String,
        control: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DcEnvelope {
    Input {
        events: Vec<InputEvent>,
        motion_seq: Option<u32>,
    },
    Motion { seq: u32, event: InputEvent },
    DcReady { version: u32 },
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
    ModifierMap {
        meta: String,
        alt: String,
        control: String,
    },
}

pub(super) enum DcAction {
    Input(Vec<InputEvent>),
    OrderedInput(Vec<InputEvent>, u32),
    Motion(u32, InputEvent),
    Ready(u32),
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
    ModifierMap { meta: String, alt: String, control: String },
    Unknown,
}

pub(super) fn parse_dc_message(data: &[u8]) -> DcAction {
    // Tagged control envelope (v0.1.23+).
    if let Ok(env) = serde_json::from_slice::<DcEnvelope>(data) {
        return match env {
            DcEnvelope::Input { events, motion_seq: Some(seq) } => DcAction::OrderedInput(events, seq),
            DcEnvelope::Input { events, motion_seq: None } => DcAction::Input(events),
            DcEnvelope::Motion { seq, event } => DcAction::Motion(seq, event),
            DcEnvelope::DcReady { version } => DcAction::Ready(version),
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
            DcEnvelope::ModifierMap { meta, alt, control } => {
                DcAction::ModifierMap { meta, alt, control }
            }
        };
    }
    // Legacy format: bare JSON array of InputEvent.
    if let Ok(events) = serde_json::from_slice::<Vec<InputEvent>>(data) {
        return DcAction::Input(events);
    }
    DcAction::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(
            parse_dc_message(br#"{"type":"modifier_map","meta":"control","alt":"option","control":"command"}"#),
            DcAction::ModifierMap { meta, alt, control }
                if meta == "control" && alt == "option" && control == "command"
        ));
    }
}
