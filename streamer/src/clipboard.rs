//! Lightweight Windows Unicode text clipboard reader/writer using raw
//! user32/kernel32 FFI (no extra crate dependencies).

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_TEXT_BYTES: usize = 64 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h_wnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> isize;
        fn SetClipboardData(u_format: u32, h_mem: isize) -> isize;
        fn GetClipboardSequenceNumber() -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> isize;
        fn GlobalFree(h_mem: isize) -> isize;
        fn GlobalLock(h_mem: isize) -> *mut c_void;
        fn GlobalUnlock(h_mem: isize) -> i32;
        fn GlobalSize(h_mem: isize) -> usize;
    }

    pub fn sequence_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn get_text() -> Option<String> {
        unsafe {
            if OpenClipboard(0) == 0 {
                return None;
            }
            let h = GetClipboardData(CF_UNICODETEXT);
            if h == 0 {
                let _ = CloseClipboard();
                return None;
            }
            let size_bytes = GlobalSize(h).min(MAX_TEXT_BYTES * 2);
            let ptr = GlobalLock(h) as *const u16;
            let result = if ptr.is_null() || size_bytes < 2 {
                None
            } else {
                let max_units = size_bytes / 2;
                let slice = std::slice::from_raw_parts(ptr, max_units);
                let len = slice.iter().position(|&c| c == 0).unwrap_or(max_units);
                if len == 0 {
                    None
                } else {
                    let s = String::from_utf16_lossy(&slice[..len]);
                    if s.len() <= MAX_TEXT_BYTES {
                        Some(s)
                    } else {
                        None
                    }
                }
            };
            let _ = GlobalUnlock(h);
            let _ = CloseClipboard();
            result
        }
    }

    pub fn set_text(text: &str) -> bool {
        if text.len() > MAX_TEXT_BYTES {
            return false;
        }
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = units.len() * 2;
        unsafe {
            if OpenClipboard(0) == 0 {
                return false;
            }
            let _ = EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if h == 0 {
                let _ = CloseClipboard();
                return false;
            }
            let ptr = GlobalLock(h) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(h);
                let _ = CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
            let _ = GlobalUnlock(h);
            let res = SetClipboardData(CF_UNICODETEXT, h);
            let _ = CloseClipboard();
            if res == 0 {
                let _ = GlobalFree(h);
                return false;
            }
            true
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{get_text, sequence_number, set_text};

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn sequence_number() -> u32 {
    0
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn get_text() -> Option<String> {
    None
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn set_text(_text: &str) -> bool {
    false
}
