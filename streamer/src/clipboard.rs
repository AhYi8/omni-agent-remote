//! Lightweight Windows Unicode text clipboard reader/writer using raw
//! user32/kernel32 FFI (no extra crate dependencies).

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const MAX_TEXT_BYTES: usize = 64 * 1024;
    const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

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

    pub fn get_image_bmp() -> Option<Vec<u8>> {
        unsafe {
            if OpenClipboard(0) == 0 {
                return None;
            }
            let h = GetClipboardData(CF_DIB);
            if h == 0 {
                let _ = CloseClipboard();
                return None;
            }
            let size_bytes = GlobalSize(h);
            let result = if size_bytes < 40 || size_bytes > MAX_IMAGE_BYTES {
                None
            } else {
                let ptr = GlobalLock(h) as *const u8;
                let r = if ptr.is_null() {
                    None
                } else {
                    let dib = std::slice::from_raw_parts(ptr, size_bytes);
                    super::dib_to_bmp(dib)
                };
                let _ = GlobalUnlock(h);
                r
            };
            let _ = CloseClipboard();
            result
        }
    }

    pub fn set_image_dib(data: &[u8]) -> bool {
        let dib = if data.len() > 14 && &data[0..2] == b"BM" {
            &data[14..]
        } else {
            data
        };
        if dib.len() < 40 || dib.len() > MAX_IMAGE_BYTES {
            return false;
        }
        unsafe {
            if OpenClipboard(0) == 0 {
                return false;
            }
            let _ = EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, dib.len());
            if h == 0 {
                let _ = CloseClipboard();
                return false;
            }
            let ptr = GlobalLock(h) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(h);
                let _ = CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, dib.len());
            let _ = GlobalUnlock(h);
            let res = SetClipboardData(CF_DIB, h);
            let _ = CloseClipboard();
            if res == 0 {
                let _ = GlobalFree(h);
                return false;
            }
            true
        }
    }
}

/// Convert a Windows CF_DIB buffer into a complete BMP file by prepending
/// the 14-byte BITMAPFILEHEADER with accurate pixel data offset.
pub fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]) as usize;
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
    let palette_entries = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 && bit_count > 0 {
        1usize << bit_count
    } else {
        0
    };
    let mask_bytes = if bi_size == 40 && compression == 3 { 12 } else { 0 };
    let off_bits = 14 + bi_size + palette_entries * 4 + mask_bytes;
    let file_size = 14 + dib.len();
    if off_bits > file_size {
        return None;
    }
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(off_bits as u32).to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

#[cfg(target_os = "windows")]
pub use imp::{get_image_bmp, get_text, sequence_number, set_image_dib, set_text};

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn sequence_number() -> u32 {
    0
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn get_text() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/pbpaste")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn set_text(text: &str) -> bool {
    use std::io::Write;
    let Ok(mut child) = std::process::Command::new("/usr/bin/pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn sequence_number() -> u32 {
    0
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn get_text() -> Option<String> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn set_text(_text: &str) -> bool {
    false
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn get_image_bmp() -> Option<Vec<u8>> {
    None
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn set_image_dib(_data: &[u8]) -> bool {
    false
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn get_image_bmp() -> Option<Vec<u8>> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn set_image_dib(_data: &[u8]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_to_bmp_header_offsets() {
        let mut dib = vec![0u8; 40 + 4 * 4]; // 2x2 32-bit
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        let bmp = dib_to_bmp(&dib).unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes([bmp[2], bmp[3], bmp[4], bmp[5]]), (14 + dib.len()) as u32);
        assert_eq!(u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]), 54);
        assert_eq!(bmp.len(), 14 + dib.len());
    }
}
