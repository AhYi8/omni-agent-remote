//! Pure-Rust BGRA -> NV12 / I420 converter with:
//! - Fast 1:1 native path (no scaling lookup, 2x2 averaged chroma)
//! - Crisp bilinear luma + 2x2 averaged chroma when downscaling
//! - Explicit destination plane stride/offset support (matching RustDesk
//!   `scrap::EncodeYuvFormat`)

#[inline(always)]
fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
}

#[inline(always)]
fn rgb_to_uv(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    (u, v)
}

/// Convert a BGRA frame (sw x sh, bytes_per_row = src_stride) into a
/// tightly-strided or padded NV12 buffer of size (dw x dh).
pub fn bgra_to_nv12_scaled(
    src: &[u8],
    src_stride: usize,
    sw: usize,
    sh: usize,
    dst: &mut Vec<u8>,
    dw: usize,
    dh: usize,
    y_stride: usize,
    uv_stride: usize,
    uv_offset: usize,
) -> bool {
    if sw == 0 || sh == 0 || dw < 2 || dh < 2 || src_stride < sw * 4 {
        return false;
    }
    if src.len() < src_stride * (sh - 1) + sw * 4 {
        return false;
    }
    let ys = y_stride.max(dw);
    let uvs = uv_stride.max(dw);
    let u_off = if uv_offset >= ys * dh { uv_offset } else { ys * dh };
    let total = u_off + uvs * (dh / 2);
    dst.resize(total, 0);

    // Fast crisp 1:1 native path (pixel-for-pixel luma, 2x2 averaged chroma).
    if sw == dw && sh == dh {
        let pairs_y = dh / 2;
        let pairs_x = dw / 2;
        for by in 0..pairs_y {
            let y0 = by * 2;
            let y1 = y0 + 1;
            let s0 = &src[y0 * src_stride..y0 * src_stride + sw * 4];
            let s1 = &src[y1 * src_stride..y1 * src_stride + sw * 4];
            let d0 = y0 * ys;
            let d1 = y1 * ys;
            let uv_row = u_off + by * uvs;
            for bx in 0..pairs_x {
                let x0 = bx * 2;
                let si = x0 * 4;
                let (b00, g00, r00) = (s0[si] as i32, s0[si + 1] as i32, s0[si + 2] as i32);
                let (b01, g01, r01) = (s0[si + 4] as i32, s0[si + 5] as i32, s0[si + 6] as i32);
                let (b10, g10, r10) = (s1[si] as i32, s1[si + 1] as i32, s1[si + 2] as i32);
                let (b11, g11, r11) = (s1[si + 4] as i32, s1[si + 5] as i32, s1[si + 6] as i32);
                dst[d0 + x0] = rgb_to_y(r00, g00, b00);
                dst[d0 + x0 + 1] = rgb_to_y(r01, g01, b01);
                dst[d1 + x0] = rgb_to_y(r10, g10, b10);
                dst[d1 + x0 + 1] = rgb_to_y(r11, g11, b11);
                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv(r_avg, g_avg, b_avg);
                dst[uv_row + x0] = u;
                dst[uv_row + x0 + 1] = v;
            }
        }
        return true;
    }

    // Bilinear scaling path (fixed-point 8-bit weights for sharp desktop text).
    let x_scale = ((sw.saturating_sub(1)) << 8) / dw.saturating_sub(1).max(1);
    let y_scale = ((sh.saturating_sub(1)) << 8) / dh.saturating_sub(1).max(1);
    let mut x_idx: Vec<(usize, usize, i32)> = Vec::with_capacity(dw);
    for x in 0..dw {
        let fx = x * x_scale;
        let x0 = (fx >> 8).min(sw - 1);
        let x1 = (x0 + 1).min(sw - 1);
        let wx = (fx & 0xFF) as i32;
        x_idx.push((x0 * 4, x1 * 4, wx));
    }

    let dh_uv = dh / 2;
    for y in 0..dh {
        let fy = y * y_scale;
        let y0 = (fy >> 8).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy & 0xFF) as i32;
        let iwy = 256 - wy;
        let r0 = &src[y0 * src_stride..y0 * src_stride + sw * 4];
        let r1 = &src[y1 * src_stride..y1 * src_stride + sw * 4];
        let y_row = y * ys;
        let do_uv = (y & 1) == 0 && (y / 2) < dh_uv;
        let uv_base = if do_uv { u_off + (y / 2) * uvs } else { 0 };
        for x in 0..dw {
            let (s0, s1, wx) = x_idx[x];
            let iwx = 256 - wx;
            let w00 = iwx * iwy;
            let w01 = wx * iwy;
            let w10 = iwx * wy;
            let w11 = wx * wy;
            let b = (r0[s0] as i32 * w00 + r0[s1] as i32 * w01 + r1[s0] as i32 * w10 + r1[s1] as i32 * w11 + 32768) >> 16;
            let g = (r0[s0 + 1] as i32 * w00 + r0[s1 + 1] as i32 * w01 + r1[s0 + 1] as i32 * w10 + r1[s1 + 1] as i32 * w11 + 32768) >> 16;
            let r = (r0[s0 + 2] as i32 * w00 + r0[s1 + 2] as i32 * w01 + r1[s0 + 2] as i32 * w10 + r1[s1 + 2] as i32 * w11 + 32768) >> 16;
            dst[y_row + x] = rgb_to_y(r, g, b);
            if do_uv && (x & 1) == 0 {
                let (u, v) = rgb_to_uv(r, g, b);
                dst[uv_base + x] = u;
                dst[uv_base + x + 1] = v;
            }
        }
    }
    true
}

/// Convert a BGRA frame into I420 (Y + U + V planes) with explicit strides/offsets.
pub fn bgra_to_i420_scaled(
    src: &[u8],
    src_stride: usize,
    sw: usize,
    sh: usize,
    dst: &mut Vec<u8>,
    dw: usize,
    dh: usize,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    u_offset: usize,
    v_offset: usize,
) -> bool {
    if sw == 0 || sh == 0 || dw < 2 || dh < 2 || src_stride < sw * 4 {
        return false;
    }
    if src.len() < src_stride * (sh - 1) + sw * 4 {
        return false;
    }
    let ys = y_stride.max(dw);
    let us = u_stride.max(dw / 2);
    let vs = v_stride.max(dw / 2);
    let u_off = if u_offset >= ys * dh { u_offset } else { ys * dh };
    let v_off = if v_offset >= u_off + us * (dh / 2) {
        v_offset
    } else {
        u_off + us * (dh / 2)
    };
    let total = v_off + vs * (dh / 2);
    dst.resize(total, 0);

    let x_scale = ((sw.saturating_sub(1)) << 8) / dw.saturating_sub(1).max(1);
    let y_scale = ((sh.saturating_sub(1)) << 8) / dh.saturating_sub(1).max(1);
    let mut x_idx: Vec<(usize, usize, i32)> = Vec::with_capacity(dw);
    for x in 0..dw {
        let fx = x * x_scale;
        let x0 = (fx >> 8).min(sw - 1);
        let x1 = (x0 + 1).min(sw - 1);
        let wx = (fx & 0xFF) as i32;
        x_idx.push((x0 * 4, x1 * 4, wx));
    }

    let dh_uv = dh / 2;
    for y in 0..dh {
        let fy = y * y_scale;
        let y0 = (fy >> 8).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy & 0xFF) as i32;
        let iwy = 256 - wy;
        let r0 = &src[y0 * src_stride..y0 * src_stride + sw * 4];
        let r1 = &src[y1 * src_stride..y1 * src_stride + sw * 4];
        let y_row = y * ys;
        let do_uv = (y & 1) == 0 && (y / 2) < dh_uv;
        let u_base = if do_uv { u_off + (y / 2) * us } else { 0 };
        let v_base = if do_uv { v_off + (y / 2) * vs } else { 0 };
        for x in 0..dw {
            let (s0, s1, wx) = x_idx[x];
            let iwx = 256 - wx;
            let w00 = iwx * iwy;
            let w01 = wx * iwy;
            let w10 = iwx * wy;
            let w11 = wx * wy;
            let b = (r0[s0] as i32 * w00 + r0[s1] as i32 * w01 + r1[s0] as i32 * w10 + r1[s1] as i32 * w11 + 32768) >> 16;
            let g = (r0[s0 + 1] as i32 * w00 + r0[s1 + 1] as i32 * w01 + r1[s0 + 1] as i32 * w10 + r1[s1 + 1] as i32 * w11 + 32768) >> 16;
            let r = (r0[s0 + 2] as i32 * w00 + r0[s1 + 2] as i32 * w01 + r1[s0 + 2] as i32 * w10 + r1[s1 + 2] as i32 * w11 + 32768) >> 16;
            dst[y_row + x] = rgb_to_y(r, g, b);
            if do_uv && (x & 1) == 0 {
                let (u, v) = rgb_to_uv(r, g, b);
                let cx = x / 2;
                dst[u_base + cx] = u;
                dst[v_base + cx] = v;
            }
        }
    }
    true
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

/// Compute aspect-preserving, even encoder dimensions capped at `max_width`
/// (0 = native resolution).
pub fn compute_enc_dims(real_w: usize, real_h: usize, max_w: usize) -> (usize, usize) {
    if max_w == 0 || real_w <= max_w {
        return ((real_w & !1).max(2), (real_h & !1).max(2));
    }
    let enc_w = (max_w & !1).max(2);
    let enc_h = (((real_h as u64 * enc_w as u64) / real_w.max(1) as u64) as usize & !1).max(2);
    (enc_w, enc_h)
}

/// Fast NV12 downscaler (nearest integer coordinate map).
/// Expects tightly-packed Y (sw*sh) + interleaved UV (sw*sh/2).
pub fn scale_nv12(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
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
pub fn scale_i420(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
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
    use super::*;

    #[test]
    fn nv12_native_and_scaled_respect_stride() {
        let src = vec![255u8; 8 * 4 * 4];
        let mut dst = Vec::new();
        assert!(bgra_to_nv12_scaled(&src, 32, 8, 4, &mut dst, 8, 4, 16, 16, 64));
        assert_eq!(dst.len(), 64 + 32);
        assert_eq!(dst[0], 235);
        assert_eq!(dst[64], 128);
        assert_eq!(dst[65], 128);
        assert!(bgra_to_nv12_scaled(&src, 32, 8, 4, &mut dst, 4, 2, 16, 16, 32));
        assert_eq!(dst.len(), 32 + 16);
        assert_eq!(dst[0], 235);
    }

    #[test]
    fn i420_scales_and_respects_stride() {
        let src = vec![0u8; 8 * 4 * 4];
        let mut dst = Vec::new();
        assert!(bgra_to_i420_scaled(&src, 32, 8, 4, &mut dst, 4, 2, 8, 4, 4, 16, 20));
        assert_eq!(dst.len(), 24);
        assert_eq!(dst[0], 16);
        assert_eq!(dst[16], 128);
        assert_eq!(dst[20], 128);
    }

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
    fn frame_hash_detects_change() {
        let mut a = vec![0u8; 4096];
        let b = a.clone();
        assert_eq!(sample_frame_hash(&a), sample_frame_hash(&b));
        a[2048] = 42;
        assert_ne!(sample_frame_hash(&a), sample_frame_hash(&b));
    }
}
