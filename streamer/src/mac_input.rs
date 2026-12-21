//! macOS CoreGraphics (CGEvent) keyboard & mouse input injection.
//!
//! Default modifier mapping (confirmed by user):
//!   - Meta / Win -> Command (kVK_Command = 0x37)
//!   - Alt        -> Option  (kVK_Option  = 0x3A)
//!   - Control    -> Control (kVK_Control = 0x3B)
//!   - Shift      -> Shift   (kVK_Shift   = 0x38)

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::time::{Duration, Instant};

pub type CGKeyCode = u16;
pub type CGEventFlags = u64;

pub const K_CG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
pub const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
pub const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;

/// Smooth pixel-unit wheel accumulator for macOS CGEvent scroll injection.
///
/// Browser wheel events arrive as:
///   - `delta_y`: already negated by `remote.js` (`< 0` = scroll down, `> 0` = scroll up)
///   - `delta_x`: raw browser `e.deltaX` (`> 0` = scroll right, `< 0` = scroll left)
///
/// macOS `CGEventCreateScrollWheelEvent2(..., kCGScrollEventUnitPixel, 2, wheel1, wheel2, 0)`
/// expects:
///   - `wheel1 < 0` to scroll down, `wheel1 > 0` to scroll up
///   - `wheel2 < 0` to scroll right, `wheel2 > 0` to scroll left
///
/// Scaling by `PIXEL_SCALE` (0.5) turns a standard 100px browser wheel notch into
/// ~50pt (~5 lines) instead of 1000pt, while fractional accumulation preserves small
/// trackpad deltas cleanly without dropping sub-pixel increments.
pub struct ScrollSmoother {
    acc_x: f64,
    acc_y: f64,
    last_at: Option<Instant>,
}

impl ScrollSmoother {
    pub const PIXEL_SCALE: f64 = 0.5;
    pub const MAX_STEP_PX: i32 = 240;
    const IDLE_RESET: Duration = Duration::from_millis(250);

    pub fn new() -> Self {
        Self {
            acc_x: 0.0,
            acc_y: 0.0,
            last_at: None,
        }
    }

    /// Feed a browser wheel delta `(delta_x, delta_y)` and return `(wheel1_y, wheel2_x)`
    /// in macOS pixel units ready for `CGEventCreateScrollWheelEvent2`.
    pub fn push(&mut self, delta_x: i32, delta_y: i32, now: Instant) -> (i32, i32) {
        if let Some(prev) = self.last_at {
            if now.saturating_duration_since(prev) > Self::IDLE_RESET {
                self.acc_x = 0.0;
                self.acc_y = 0.0;
            }
        }
        self.last_at = Some(now);

        // `delta_y` from remote.js already has macOS wheel1 sign (<0 down, >0 up).
        // `delta_x` from remote.js has >0 = right, while macOS wheel2 expects <0 = right.
        let sy = (delta_y as f64) * Self::PIXEL_SCALE;
        let sx = (-delta_x as f64) * Self::PIXEL_SCALE;

        // Instant direction reversal: discard leftover opposite-sign residue.
        if (sy > 0.0 && self.acc_y < 0.0) || (sy < 0.0 && self.acc_y > 0.0) {
            self.acc_y = 0.0;
        }
        if (sx > 0.0 && self.acc_x < 0.0) || (sx < 0.0 && self.acc_x > 0.0) {
            self.acc_x = 0.0;
        }

        self.acc_y += sy;
        self.acc_x += sx;

        let out_y = (self.acc_y.trunc() as i32).clamp(-Self::MAX_STEP_PX, Self::MAX_STEP_PX);
        let out_x = (self.acc_x.trunc() as i32).clamp(-Self::MAX_STEP_PX, Self::MAX_STEP_PX);
        self.acc_y -= self.acc_y.trunc();
        self.acc_x -= self.acc_x.trunc();

        (out_y, out_x)
    }
}

/// Target macOS modifier key for remapping.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MacModifier {
    Command,
    Option,
    Control,
    Shift,
}

impl MacModifier {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "command" | "cmd" | "meta" => Some(Self::Command),
            "option" | "opt" | "alt" => Some(Self::Option),
            "control" | "ctrl" => Some(Self::Control),
            "shift" => Some(Self::Shift),
            _ => None,
        }
    }

    pub fn vk(self) -> CGKeyCode {
        match self {
            Self::Command => 0x37,
            Self::Option => 0x3A,
            Self::Control => 0x3B,
            Self::Shift => 0x38,
        }
    }

    pub fn flag(self) -> CGEventFlags {
        match self {
            Self::Command => K_CG_EVENT_FLAG_MASK_COMMAND,
            Self::Option => K_CG_EVENT_FLAG_MASK_ALTERNATE,
            Self::Control => K_CG_EVENT_FLAG_MASK_CONTROL,
            Self::Shift => K_CG_EVENT_FLAG_MASK_SHIFT,
        }
    }
}

/// Configurable browser -> macOS modifier key mapping.
/// Defaults to Win(Meta) -> Command, Alt -> Option, Ctrl(Control) -> Control.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ModifierMap {
    pub meta: MacModifier,
    pub alt: MacModifier,
    pub control: MacModifier,
}

impl Default for ModifierMap {
    fn default() -> Self {
        Self {
            meta: MacModifier::Command,
            alt: MacModifier::Option,
            control: MacModifier::Control,
        }
    }
}

impl ModifierMap {
    pub fn from_names(meta: &str, alt: &str, control: &str) -> Self {
        let def = Self::default();
        Self {
            meta: MacModifier::from_name(meta).unwrap_or(def.meta),
            alt: MacModifier::from_name(alt).unwrap_or(def.alt),
            control: MacModifier::from_name(control).unwrap_or(def.control),
        }
    }

    pub fn resolve_modifier(&self, web_key: &str) -> Option<MacModifier> {
        Some(match web_key {
            "Meta" => self.meta,
            "Alt" => self.alt,
            "Control" => self.control,
            "Shift" => MacModifier::Shift,
            _ => return None,
        })
    }

    pub fn resolve_key_code(&self, web_key: &str) -> Option<CGKeyCode> {
        if let Some(m) = self.resolve_modifier(web_key) {
            return Some(m.vk());
        }
        map_key_code(web_key)
    }
}

/// Confirmed default modifier mapping:
///   Meta/Win -> Command, Alt -> Option, Control -> Control, Shift -> Shift.
pub fn modifier_flag(name: &str) -> Option<CGEventFlags> {
    ModifierMap::default().resolve_modifier(name).map(|m| m.flag())
}

/// Map Web KeyboardEvent.key to macOS Carbon Virtual KeyCode (ANSI US layout).
pub fn map_key_code(name: &str) -> Option<CGKeyCode> {
    Some(match name {
        "Escape" => 0x35,
        "Tab" => 0x30,
        "Enter" => 0x24,
        "Backspace" => 0x33,
        "Delete" => 0x75, // forward delete
        "Home" => 0x73,
        "End" => 0x77,
        "PageUp" => 0x74,
        "PageDown" => 0x79,
        "ArrowUp" => 0x7E,
        "ArrowDown" => 0x7D,
        "ArrowLeft" => 0x7B,
        "ArrowRight" => 0x7C,
        "Shift" => 0x38,
        "Control" => 0x3B,
        "Alt" => 0x3A,
        "Meta" => 0x37, // Win/Meta -> Command
        "CapsLock" => 0x39,
        " " | "Space" => 0x31,
        "F1" => 0x7A,
        "F2" => 0x78,
        "F3" => 0x63,
        "F4" => 0x76,
        "F5" => 0x60,
        "F6" => 0x61,
        "F7" => 0x62,
        "F8" => 0x64,
        "F9" => 0x65,
        "F10" => 0x6D,
        "F11" => 0x67,
        "F12" => 0x6F,
        "a" | "A" => 0x00,
        "s" | "S" => 0x01,
        "d" | "D" => 0x02,
        "f" | "F" => 0x03,
        "h" | "H" => 0x04,
        "g" | "G" => 0x05,
        "z" | "Z" => 0x06,
        "x" | "X" => 0x07,
        "c" | "C" => 0x08,
        "v" | "V" => 0x09,
        "b" | "B" => 0x0B,
        "q" | "Q" => 0x0C,
        "w" | "W" => 0x0D,
        "e" | "E" => 0x0E,
        "r" | "R" => 0x0F,
        "y" | "Y" => 0x10,
        "t" | "T" => 0x11,
        "1" | "!" => 0x12,
        "2" | "@" => 0x13,
        "3" | "#" => 0x14,
        "4" | "$" => 0x15,
        "6" | "^" => 0x16,
        "5" | "%" => 0x17,
        "=" | "+" => 0x18,
        "9" | "(" => 0x19,
        "7" | "&" => 0x1A,
        "-" | "_" => 0x1B,
        "8" | "*" => 0x1C,
        "0" | ")" => 0x1D,
        "]" | "}" => 0x1E,
        "o" | "O" => 0x1F,
        "u" | "U" => 0x20,
        "[" | "{" => 0x21,
        "i" | "I" => 0x22,
        "p" | "P" => 0x23,
        "l" | "L" => 0x25,
        "j" | "J" => 0x26,
        "'" | "\"" => 0x27,
        "k" | "K" => 0x28,
        ";" | ":" => 0x29,
        "\\" | "|" => 0x2A,
        "," | "<" => 0x2B,
        "/" | "?" => 0x2C,
        "n" | "N" => 0x2D,
        "m" | "M" => 0x2E,
        "." | ">" => 0x2F,
        "`" | "~" => 0x32,
        _ => return None,
    })
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::InputEvent;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *mut c_void;
    type CGEventType = u32;
    type CGMouseButton = u32;
    type CGEventTapLocation = u32;
    type CGScrollEventUnit = u32;

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: CGEventType = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: CGEventType = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: CGEventType = 4;
    const K_CG_EVENT_MOUSE_MOVED: CGEventType = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: CGEventType = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: CGEventType = 7;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: CGEventType = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: CGEventType = 27;

    const K_CG_MOUSE_BUTTON_LEFT: CGMouseButton = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: CGMouseButton = 1;
    const K_CG_MOUSE_BUTTON_CENTER: CGMouseButton = 2;

    const K_CG_HID_EVENT_TAP: CGEventTapLocation = 0;
    const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
    const K_CG_SCROLL_EVENT_UNIT_PIXEL: CGScrollEventUnit = 0;

    extern "C" {
        fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
        fn CGEventCreateMouseEvent(
            source: CGEventSourceRef,
            mouse_type: CGEventType,
            mouse_cursor_position: CGPoint,
            mouse_button: CGMouseButton,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: CGKeyCode,
            key_down: bool,
        ) -> CGEventRef;
        // Non-variadic macOS 10.13+ API (safe under arm64 calling convention).
        fn CGEventCreateScrollWheelEvent2(
            source: CGEventSourceRef,
            units: CGScrollEventUnit,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
        fn CGEventPost(tap: CGEventTapLocation, event: CGEventRef);
        fn CFRelease(cf: *const c_void);
    }

    static LEFT_DOWN: AtomicBool = AtomicBool::new(false);
    static RIGHT_DOWN: AtomicBool = AtomicBool::new(false);
    static MIDDLE_DOWN: AtomicBool = AtomicBool::new(false);

    pub struct MacInput {
        source: CGEventSourceRef,
        flags: CGEventFlags,
        last_x: f64,
        last_y: f64,
        scroll: ScrollSmoother,
        mod_map: ModifierMap,
    }

    unsafe impl Send for MacInput {}

    impl Drop for MacInput {
        fn drop(&mut self) {
            self.release_modifiers();
            if !self.source.is_null() {
                unsafe { CFRelease(self.source) };
                self.source = std::ptr::null_mut();
            }
        }
    }

    impl MacInput {
        pub fn new() -> Self {
            let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
            Self {
                source,
                flags: 0,
                last_x: 0.0,
                last_y: 0.0,
                scroll: ScrollSmoother::new(),
                mod_map: ModifierMap::default(),
            }
        }

        pub fn set_modifier_map(&mut self, map: ModifierMap) {
            if self.mod_map != map {
                self.release_modifiers();
                self.mod_map = map;
            }
        }

        pub fn release_modifiers(&mut self) {
            for (vk, mask) in [
                (0x3B, K_CG_EVENT_FLAG_MASK_CONTROL),
                (0x38, K_CG_EVENT_FLAG_MASK_SHIFT),
                (0x3A, K_CG_EVENT_FLAG_MASK_ALTERNATE),
                (0x37, K_CG_EVENT_FLAG_MASK_COMMAND),
            ] {
                self.flags &= !mask;
                self.post_key(vk, false);
            }
            LEFT_DOWN.store(false, Ordering::Relaxed);
            RIGHT_DOWN.store(false, Ordering::Relaxed);
            MIDDLE_DOWN.store(false, Ordering::Relaxed);
        }

        /// Lock macOS screen via Control + Command + Q.
        pub fn lock_workstation(&mut self) {
            self.post_key_with_flags(
                0x0C,
                true,
                K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_COMMAND,
            );
            self.post_key_with_flags(
                0x0C,
                false,
                K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_COMMAND,
            );
        }

        pub fn apply_with_offset(&mut self, events: &[InputEvent], ox: f64, oy: f64) {
            for ev in events {
                match ev.kind.as_str() {
                    "move" => {
                        if let (Some(x), Some(y)) = (ev.x, ev.y) {
                            self.last_x = ox + x as f64;
                            self.last_y = oy + y as f64;
                            let (ev_type, btn) = if LEFT_DOWN.load(Ordering::Relaxed) {
                                (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
                            } else if RIGHT_DOWN.load(Ordering::Relaxed) {
                                (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
                            } else if MIDDLE_DOWN.load(Ordering::Relaxed) {
                                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
                            } else {
                                (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
                            };
                            self.post_mouse(ev_type, btn, self.last_x, self.last_y);
                        }
                    }
                    "down" | "up" => {
                        if let (Some(x), Some(y)) = (ev.x, ev.y) {
                            self.last_x = ox + x as f64;
                            self.last_y = oy + y as f64;
                        }
                        let is_down = ev.kind == "down";
                        let (ev_type, btn) = match ev.button.as_deref() {
                            Some("right") => {
                                RIGHT_DOWN.store(is_down, Ordering::Relaxed);
                                (
                                    if is_down {
                                        K_CG_EVENT_RIGHT_MOUSE_DOWN
                                    } else {
                                        K_CG_EVENT_RIGHT_MOUSE_UP
                                    },
                                    K_CG_MOUSE_BUTTON_RIGHT,
                                )
                            }
                            Some("middle") => {
                                MIDDLE_DOWN.store(is_down, Ordering::Relaxed);
                                (
                                    if is_down {
                                        K_CG_EVENT_OTHER_MOUSE_DOWN
                                    } else {
                                        K_CG_EVENT_OTHER_MOUSE_UP
                                    },
                                    K_CG_MOUSE_BUTTON_CENTER,
                                )
                            }
                            _ => {
                                LEFT_DOWN.store(is_down, Ordering::Relaxed);
                                (
                                    if is_down {
                                        K_CG_EVENT_LEFT_MOUSE_DOWN
                                    } else {
                                        K_CG_EVENT_LEFT_MOUSE_UP
                                    },
                                    K_CG_MOUSE_BUTTON_LEFT,
                                )
                            }
                        };
                        self.post_mouse(ev_type, btn, self.last_x, self.last_y);
                    }
                    "wheel" => {
                        if let (Some(x), Some(y)) = (ev.x, ev.y) {
                            self.last_x = ox + x as f64;
                            self.last_y = oy + y as f64;
                            self.post_mouse(
                                K_CG_EVENT_MOUSE_MOVED,
                                K_CG_MOUSE_BUTTON_LEFT,
                                self.last_x,
                                self.last_y,
                            );
                        }
                        let (wheel1, wheel2) = self.scroll.push(
                            ev.delta_x.unwrap_or(0),
                            ev.delta_y.unwrap_or(0),
                            Instant::now(),
                        );
                        if wheel1 != 0 || wheel2 != 0 {
                            let ev_ref = unsafe {
                                CGEventCreateScrollWheelEvent2(
                                    self.source,
                                    K_CG_SCROLL_EVENT_UNIT_PIXEL,
                                    2,
                                    wheel1,
                                    wheel2,
                                    0,
                                )
                            };
                            if !ev_ref.is_null() {
                                unsafe {
                                    CGEventSetFlags(ev_ref, self.flags);
                                    CGEventPost(K_CG_HID_EVENT_TAP, ev_ref);
                                    CFRelease(ev_ref);
                                }
                            }
                        }
                    }
                    "key_down" | "key_up" => {
                        let is_down = ev.kind == "key_down";
                        if let Some(name) = ev.key.as_deref() {
                            if let Some(m) = self.mod_map.resolve_modifier(name) {
                                let mask = m.flag();
                                if is_down {
                                    self.flags |= mask;
                                } else {
                                    self.flags &= !mask;
                                }
                            }
                            if let Some(vk) = self.mod_map.resolve_key_code(name) {
                                self.post_key(vk, is_down);
                            } else if name.chars().count() == 1 && is_down {
                                self.post_unicode(name);
                            }
                        }
                    }
                    "text" => {
                        if let Some(t) = &ev.text {
                            let filtered: String = t.chars().filter(|&c| c != '\r').collect();
                            for (i, part) in filtered.split('\n').enumerate() {
                                if i > 0 {
                                    self.post_key(0x24, true);
                                    self.post_key(0x24, false);
                                }
                                if !part.is_empty() {
                                    self.post_unicode(part);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        fn post_mouse(&self, ev_type: CGEventType, btn: CGMouseButton, x: f64, y: f64) {
            let pt = CGPoint { x, y };
            let ev = unsafe { CGEventCreateMouseEvent(self.source, ev_type, pt, btn) };
            if !ev.is_null() {
                unsafe {
                    CGEventSetFlags(ev, self.flags);
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
        }

        fn post_key(&self, vk: CGKeyCode, key_down: bool) {
            self.post_key_with_flags(vk, key_down, self.flags);
        }

        fn post_key_with_flags(&self, vk: CGKeyCode, key_down: bool, flags: CGEventFlags) {
            let ev = unsafe { CGEventCreateKeyboardEvent(self.source, vk, key_down) };
            if !ev.is_null() {
                unsafe {
                    CGEventSetFlags(ev, flags);
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
        }

        fn post_unicode(&self, s: &str) {
            let utf16: Vec<u16> = s.encode_utf16().collect();
            if utf16.is_empty() {
                return;
            }
            // Chunk at 20 UTF-16 code units (safe limit for CGEventKeyboardSetUnicodeString).
            for chunk in utf16.chunks(20) {
                let down = unsafe { CGEventCreateKeyboardEvent(self.source, 0, true) };
                if !down.is_null() {
                    unsafe {
                        CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                        CGEventPost(K_CG_HID_EVENT_TAP, down);
                        CFRelease(down);
                    }
                }
                let up = unsafe { CGEventCreateKeyboardEvent(self.source, 0, false) };
                if !up.is_null() {
                    unsafe {
                        CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                        CGEventPost(K_CG_HID_EVENT_TAP, up);
                        CFRelease(up);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::MacInput;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_mapping_matches_spec() {
        assert_eq!(map_key_code("Meta"), Some(0x37)); // Command
        assert_eq!(map_key_code("Alt"), Some(0x3A)); // Option
        assert_eq!(map_key_code("Control"), Some(0x3B)); // Control
        assert_eq!(map_key_code("Shift"), Some(0x38)); // Shift
        assert_eq!(modifier_flag("Meta"), Some(K_CG_EVENT_FLAG_MASK_COMMAND));
        assert_eq!(modifier_flag("Alt"), Some(K_CG_EVENT_FLAG_MASK_ALTERNATE));
        assert_eq!(modifier_flag("Control"), Some(K_CG_EVENT_FLAG_MASK_CONTROL));
    }

    #[test]
    fn custom_modifier_remapping_works_and_falls_back() {
        // Swap Win(Meta) <-> Ctrl(Control), keep Alt -> Option
        let m = ModifierMap::from_names("control", "option", "command");
        assert_eq!(m.resolve_key_code("Meta"), Some(0x3B));
        assert_eq!(m.resolve_key_code("Control"), Some(0x37));
        assert_eq!(m.resolve_key_code("Alt"), Some(0x3A));
        assert_eq!(m.resolve_modifier("Control").unwrap().flag(), K_CG_EVENT_FLAG_MASK_COMMAND);
        assert_eq!(m.resolve_modifier("Meta").unwrap().flag(), K_CG_EVENT_FLAG_MASK_CONTROL);
        // Invalid values fall back to default
        let fb = ModifierMap::from_names("invalid", "", "nope");
        assert_eq!(fb, ModifierMap::default());
    }

    #[test]
    fn scroll_smoother_scales_accumulates_and_preserves_direction() {
        let mut s = ScrollSmoother::new();
        let t0 = Instant::now();
        // Browser scroll down: e.deltaY=+100 -> remote.js delta_y=-100 -> wheel1=-50 (scroll down)
        assert_eq!(s.push(0, -100, t0), (-50, 0));
        // Trackpad micro-deltas: 1px * 0.5 = 0.5 -> first tick 0, second tick -1
        assert_eq!(s.push(0, -1, t0 + Duration::from_millis(16)), (0, 0));
        assert_eq!(s.push(0, -1, t0 + Duration::from_millis(32)), (-1, 0));
        // Horizontal scroll right: e.deltaX=+40 -> remote.js delta_x=+40 -> wheel2=-20
        assert_eq!(s.push(40, 0, t0 + Duration::from_millis(48)), (0, -20));
        // Direction reversal clears opposite residue immediately
        assert_eq!(s.push(0, -1, t0 + Duration::from_millis(64)), (0, 0));
        assert_eq!(s.push(0, 2, t0 + Duration::from_millis(80)), (1, 0));
        // Idle gap resets leftover fractional accumulator
        assert_eq!(s.push(0, -1, t0 + Duration::from_millis(96)), (0, 0));
        assert_eq!(s.push(0, -1, t0 + Duration::from_millis(500)), (0, 0));
        // Extreme burst is clamped to MAX_STEP_PX
        assert_eq!(s.push(0, -2000, t0 + Duration::from_millis(516)), (-240, 0));
    }
}
