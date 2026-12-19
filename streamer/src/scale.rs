//! Pure-Rust BGRA -> NV12 / I420 converter with optional scaling and
//! explicit destination plane stride/offset support (matching RustDesk
//! `scrap::EncodeYuvFormat`).

/// Convert a BGRA frame (sw x sh, bytes_per_row = src_stride) into a
/// tightly-strided or padded NV12 buffer of size (dw x dh).
///
/// `y_stride` and `uv_stride` come from `encoder.yuvfmt().stride`.
/// `uv_offset` comes from `encoder.yuvfmt().u` (defaults to `y_stride * dh`
/// if `uv_offset == 0`).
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

    // BT.601 limited-range integer approximation:
    // Y  = ((66*R + 129*G + 25*B + 128) >> 8) + 16
    // Cb = ((-38*R - 74*G + 112*B + 128) >> 8) + 128
    // Cr = ((112*R - 94*G - 18*B + 128) >> 8) + 128
    let mut x_map: Vec<usize> = Vec::with_capacity(dw);
    for x in 0..dw {
        x_map.push(((x * sw) / dw) * 4);
    }

    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src[sy * src_stride..sy * src_stride + sw * 4];
        let drow = &mut dst[y * ys..y * ys + dw];
        let do_uv = (y & 1) == 0 && (y / 2) < (dh / 2);
        let uv_base = if do_uv { u_off + (y / 2) * uvs } else { 0 };
        for x in 0..dw {
            let si = x_map[x];
            let b = srow[si] as i32;
            let g = srow[si + 1] as i32;
            let r = srow[si + 2] as i32;
            let yy = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            drow[x] = yy.clamp(0, 255) as u8;
            if do_uv && (x & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                dst[uv_base + x] = u.clamp(0, 255) as u8;
                dst[uv_base + x + 1] = v.clamp(0, 255) as u8;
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

    let mut x_map: Vec<usize> = Vec::with_capacity(dw);
    for x in 0..dw {
        x_map.push(((x * sw) / dw) * 4);
    }

    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src[sy * src_stride..sy * src_stride + sw * 4];
        let drow = &mut dst[y * ys..y * ys + dw];
        let do_uv = (y & 1) == 0 && (y / 2) < (dh / 2);
        let u_base = if do_uv { u_off + (y / 2) * us } else { 0 };
        let v_base = if do_uv { v_off + (y / 2) * vs } else { 0 };
        for x in 0..dw {
            let si = x_map[x];
            let b = srow[si] as i32;
            let g = srow[si + 1] as i32;
            let r = srow[si + 2] as i32;
            let yy = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            drow[x] = yy.clamp(0, 255) as u8;
            if do_uv && (x & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let cx = x / 2;
                dst[u_base + cx] = u.clamp(0, 255) as u8;
                dst[v_base + cx] = v.clamp(0, 255) as u8;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_scales_and_respects_stride() {
        // 8x4 BGRA solid white (255,255,255,255)
        let src = vec![255u8; 8 * 4 * 4];
        let mut dst = Vec::new();
        assert!(bgra_to_nv12_scaled(&src, 32, 8, 4, &mut dst, 4, 2, 16, 16, 32));
        assert_eq!(dst.len(), 32 + 16);
        assert_eq!(dst[0], 235); // limited-range white Y
        assert_eq!(dst[32], 128); // neutral U
        assert_eq!(dst[33], 128); // neutral V
    }

    #[test]
    fn i420_scales_and_respects_stride() {
        let src = vec![0u8; 8 * 4 * 4];
        let mut dst = Vec::new();
        assert!(bgra_to_i420_scaled(&src, 32, 8, 4, &mut dst, 4, 2, 8, 4, 4, 16, 20));
        assert_eq!(dst.len(), 24);
        assert_eq!(dst[0], 16); // limited-range black Y
        assert_eq!(dst[16], 128);
        assert_eq!(dst[20], 128);
    }
}
