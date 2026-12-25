//! Input event schema and Windows enigo/Win32 keyboard & mouse injection.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone)]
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

#[cfg(target_os = "windows")]
mod imp {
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

    #[allow(dead_code)]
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

#[cfg(target_os = "windows")]
pub use imp::*;
