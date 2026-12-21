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

/// Encode top-down 32-bit RGBA pixels into a complete 32-bit BGRA bottom-up BMP file.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn rgba_to_bmp(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let px_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if rgba.len() < px_bytes || px_bytes > 8 * 1024 * 1024 {
        return None;
    }
    let mut dib = vec![0u8; 40 + px_bytes];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(w as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(h as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(px_bytes as u32).to_le_bytes());
    let row_bytes = (w as usize) * 4;
    for y in 0..(h as usize) {
        let src_row = (h as usize - 1 - y) * row_bytes;
        let dst_row = 40 + y * row_bytes;
        for x in 0..(w as usize) {
            let s = src_row + x * 4;
            let d = dst_row + x * 4;
            dib[d] = rgba[s + 2];     // B
            dib[d + 1] = rgba[s + 1]; // G
            dib[d + 2] = rgba[s];     // R
            dib[d + 3] = rgba[s + 3]; // A
        }
    }
    dib_to_bmp(&dib)
}

/// Decode a Windows CF_DIB or full BMP (24-bit BGR or 32-bit BGRA, top-down or bottom-up)
/// into top-down premultiplied 32-bit RGBA suitable for CoreGraphics / NSPasteboard.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn dib_to_rgba(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let (dib, pixel_off_in_dib) = if data.len() > 14 && &data[0..2] == b"BM" {
        let off = u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
        let dib = &data[14..];
        let p_off = off.checked_sub(14)?;
        (dib, p_off)
    } else {
        if data.len() < 40 {
            return None;
        }
        let bi_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let compression = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
        let mask_bytes = if bi_size == 40 && compression == 3 { 12 } else { 0 };
        (data, bi_size + mask_bytes)
    };
    if dib.len() < 40 || pixel_off_in_dib > dib.len() {
        return None;
    }
    let raw_w = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let raw_h = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    if raw_w <= 0 || raw_h == 0 || (compression != 0 && compression != 3) {
        return None;
    }
    let w = raw_w as usize;
    let h = raw_h.unsigned_abs() as usize;
    let top_down = raw_h < 0;
    if w > 4096 || h > 4096 {
        return None;
    }
    let out_len = w.checked_mul(h)?.checked_mul(4)?;
    if out_len > 16 * 1024 * 1024 {
        return None;
    }
    let src = &dib[pixel_off_in_dib..];
    let mut rgba = vec![0u8; out_len];
    match bpp {
        32 => {
            let src_stride = w * 4;
            if src.len() < src_stride * h {
                return None;
            }
            for y in 0..h {
                let sy = if top_down { y } else { h - 1 - y };
                let srow = sy * src_stride;
                let drow = y * w * 4;
                for x in 0..w {
                    let s = srow + x * 4;
                    let d = drow + x * 4;
                    let b = src[s] as u16;
                    let g = src[s + 1] as u16;
                    let r = src[s + 2] as u16;
                    let a = src[s + 3] as u16;
                    // Premultiply for CGBitmapContext kCGImageAlphaPremultipliedLast.
                    rgba[d] = ((r * a + 127) / 255) as u8;
                    rgba[d + 1] = ((g * a + 127) / 255) as u8;
                    rgba[d + 2] = ((b * a + 127) / 255) as u8;
                    rgba[d + 3] = a as u8;
                }
            }
        }
        24 => {
            let src_stride = (w * 3 + 3) & !3;
            if src.len() < src_stride * h {
                return None;
            }
            for y in 0..h {
                let sy = if top_down { y } else { h - 1 - y };
                let srow = sy * src_stride;
                let drow = y * w * 4;
                for x in 0..w {
                    let s = srow + x * 3;
                    let d = drow + x * 4;
                    rgba[d] = src[s + 2];
                    rgba[d + 1] = src[s + 1];
                    rgba[d + 2] = src[s];
                    rgba[d + 3] = 255;
                }
            }
        }
        _ => return None,
    }
    Some((w as u32, h as u32, rgba))
}

#[cfg(target_os = "windows")]
pub use imp::{get_image_bmp, get_text, sequence_number, set_image_dib, set_text};

#[cfg(target_os = "macos")]
mod mac_imp {
    const MAX_TEXT_BYTES: usize = 64 * 1024;
    // Keep slightly under 8 MiB BMP cap so 14+40 header + pixels fit cleanly.
    const MAX_RGBA_BYTES: usize = 7 * 1024 * 1024;

    extern "C" {
        fn mac_clipboard_change_count() -> u32;
        fn mac_clipboard_get_text(out_buf: *mut u8, out_cap: i32) -> i32;
        fn mac_clipboard_set_text(utf8_ptr: *const u8, utf8_len: i32) -> i32;
        fn mac_clipboard_get_image_rgba(
            out_w: *mut u32,
            out_h: *mut u32,
            out_buf: *mut u8,
            out_cap: i32,
        ) -> i32;
        fn mac_clipboard_set_image_rgba(
            w: u32,
            h: u32,
            rgba_ptr: *const u8,
            rgba_len: i32,
        ) -> i32;
    }

    pub fn sequence_number() -> u32 {
        unsafe { mac_clipboard_change_count() }
    }

    pub fn get_text() -> Option<String> {
        let mut buf = vec![0u8; MAX_TEXT_BYTES];
        let n = unsafe { mac_clipboard_get_text(buf.as_mut_ptr(), buf.len() as i32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        String::from_utf8(buf).ok()
    }

    pub fn set_text(text: &str) -> bool {
        if text.len() > MAX_TEXT_BYTES {
            return false;
        }
        unsafe { mac_clipboard_set_text(text.as_ptr(), text.len() as i32) != 0 }
    }

    pub fn get_image_bmp() -> Option<Vec<u8>> {
        let mut buf = vec![0u8; MAX_RGBA_BYTES];
        let mut w: u32 = 0;
        let mut h: u32 = 0;
        let n = unsafe {
            mac_clipboard_get_image_rgba(&mut w, &mut h, buf.as_mut_ptr(), buf.len() as i32)
        };
        if n <= 0 || w == 0 || h == 0 {
            return None;
        }
        super::rgba_to_bmp(w, h, &buf[..n as usize])
    }

    pub fn set_image_dib(data: &[u8]) -> bool {
        let Some((w, h, rgba)) = super::dib_to_rgba(data) else {
            return false;
        };
        unsafe { mac_clipboard_set_image_rgba(w, h, rgba.as_ptr(), rgba.len() as i32) != 0 }
    }
}

#[cfg(target_os = "macos")]
pub use mac_imp::{get_image_bmp, get_text, sequence_number, set_image_dib, set_text};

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

    #[test]
    fn rgba_bmp_dib_roundtrip() {
        let src_rgba: Vec<u8> = vec![
            255, 0, 0, 255,   0, 255, 0, 255,
            0, 0, 255, 255,   100, 150, 200, 255,
        ];
        let bmp = rgba_to_bmp(2, 2, &src_rgba).unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        // Decode with full BMP header
        let (w1, h1, out1) = dib_to_rgba(&bmp).unwrap();
        assert_eq!((w1, h1), (2, 2));
        assert_eq!(out1, src_rgba);
        // Decode from raw CF_DIB (no 14-byte BM header, like remote.js sends)
        let (w2, h2, out2) = dib_to_rgba(&bmp[14..]).unwrap();
        assert_eq!((w2, h2), (2, 2));
        assert_eq!(out2, src_rgba);
    }
}
