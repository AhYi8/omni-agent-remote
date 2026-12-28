//! streamer 与 SYSTEM 助手之间的固定本机协议。

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const PIPE_PREFIX: &str = r"\\.\pipe\mcp-gateway-secure-";
pub const FRAME_MAP_PREFIX: &str = "Local\\McpGatewaySecureFrames-";
pub const CTL_PIPE: &str = r"\\.\pipe\mcp-gateway-secure-ctl";

pub const FRAME_MAGIC: u32 = 0x4F41_5246; // "OARF"
pub const FRAME_VERSION: u32 = 1;
pub const FRAME_HEADER_SIZE: usize = 4096;
pub const FRAME_SLOTS: usize = 3;
pub const MAX_FRAME_WIDTH: usize = 3840;
pub const MAX_FRAME_HEIGHT: usize = 2160;
pub const FRAME_SLOT_SIZE: usize = MAX_FRAME_WIDTH * MAX_FRAME_HEIGHT * 4;
pub const FRAME_SLOT_WRITING: u64 = 1 << 63;
pub const FRAME_MAP_SIZE: usize =
    FRAME_HEADER_SIZE + FRAME_SLOTS * std::mem::size_of::<FrameMeta>() + FRAME_SLOTS * FRAME_SLOT_SIZE;

#[derive(Debug, Serialize, Deserialize, Clone)]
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

#[derive(Debug, Serialize)]
pub struct StateMessage {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub protocol: u32,
    pub version: &'static str,
    pub secure: bool,
    pub generation: u32,
    pub reason: String,
}

/// 共享帧头：写入端先写像素，再写 slot 元数据，最后发布 published_seq。
#[repr(C)]
pub struct FrameHeader {
    pub magic: u32,
    pub version: u32,
    pub session: u32,
    pub slots: u32,
    pub published_seq: u64,
    pub slot_size: u32,
    pub generation: u32,
    pub resize_serial: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FrameMeta {
    pub seq: u64,
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub pts_ms: u64,
    pub _reserved: u64,
}

pub const FRAME_META_SIZE: usize = std::mem::size_of::<FrameMeta>();
pub const FRAME_SLOT_BASE: usize = FRAME_HEADER_SIZE + FRAME_SLOTS * FRAME_META_SIZE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_streamer_constants() {
        assert_eq!(std::mem::size_of::<FrameHeader>(), 40);
        assert_eq!(FRAME_META_SIZE, 48);
        assert_eq!(
            FRAME_SLOT_BASE,
            FRAME_HEADER_SIZE + FRAME_SLOTS * FRAME_META_SIZE
        );
        assert_eq!(
            FRAME_MAP_SIZE,
            FRAME_SLOT_BASE + FRAME_SLOTS * FRAME_SLOT_SIZE
        );
    }

    #[test]
    fn input_event_wire_format_is_stable() {
        let ev: InputEvent = serde_json::from_str(
            r#"{"type":"key_down","key":"A","x":12,"y":34}"#,
        )
        .unwrap();
        assert_eq!(ev.kind, "key_down");
        assert_eq!(ev.key.as_deref(), Some("A"));
        assert_eq!(ev.x, Some(12));
    }
}
