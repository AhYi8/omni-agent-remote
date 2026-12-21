//! macOS CoreGraphics (CGEvent) keyboard & mouse input injection.
//!
//! Default modifier mapping (confirmed by user):
//!   - Meta / Win -> Command (kVK_Command = 0x37)
//!   - Alt        -> Option  (kVK_Option  = 0x3A)
//!   - Control    -> Control (kVK_Control = 0x3B)
//!   - Shift      -> Shift   (kVK_Shift   = 0x38)

use crate::InputEvent;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
type CGEventType = u32;
type CGMouseButton = u32;
type CGKeyCode = u16;
type CGEventFlags = u64;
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

const K_CG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;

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
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: CGScrollEventUnit,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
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
                    // Web delta_y > 0 means scroll down; macOS wheel1 < 0 scrolls down.
                    let dy = -ev.delta_y.unwrap_or(0);
                    let dx = -ev.delta_x.unwrap_or(0);
                    if dy != 0 || dx != 0 {
                        let ev_ref = unsafe {
                            CGEventCreateScrollWheelEvent(
                                self.source,
                                K_CG_SCROLL_EVENT_UNIT_PIXEL,
                                2,
                                dy * 10,
                                dx * 10,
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
                        if let Some(mask) = modifier_flag(name) {
                            if is_down {
                                self.flags |= mask;
                            } else {
                                self.flags &= !mask;
                            }
                        }
                        if let Some(vk) = map_key_code(name) {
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

/// Confirmed modifier mapping:
///   Meta/Win -> Command, Alt -> Option, Control -> Control, Shift -> Shift.
fn modifier_flag(name: &str) -> Option<CGEventFlags> {
    Some(match name {
        "Shift" => K_CG_EVENT_FLAG_MASK_SHIFT,
        "Control" => K_CG_EVENT_FLAG_MASK_CONTROL,
        "Alt" => K_CG_EVENT_FLAG_MASK_ALTERNATE,
        "Meta" => K_CG_EVENT_FLAG_MASK_COMMAND,
        _ => return None,
    })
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
}
