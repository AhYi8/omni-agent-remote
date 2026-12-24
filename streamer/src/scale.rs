//! Pure-Rust BGRA -> NV12 / I420 converter, bilinear YUV downscaler, and
//! still-frame quality polish state machine:
//! - Fast 1:1 native path for both NV12 and I420 (pixel-exact luma, 2x2 averaged chroma)
//! - Pixel-center-aligned bilinear luma + 2x2 averaged chroma when downscaling
//! - Explicit destination plane stride/offset support (matching RustDesk
//!   `scrap::EncodeYuvFormat`)
//! - `StillPolish`: triggers 2 short zero-motion refinement passes after screen
//!   motion stops so hardware encoders clear high-QP text artifacts.

use std::time::{Duration, Instant};

/// Wait after the last real/polish frame before emitting a still-frame refinement pass.
pub const STILL_POLISH_INTERVAL: Duration = Duration::from_millis(120);
/// Maximum refinement passes after motion stops (2 passes = ~240ms total, well
/// before the 1500ms idle power-save window).
pub const STILL_POLISH_MAX_PASSES: u8 = 2;

/// Platform-independent still-frame quality refinement scheduler (shared by Windows & macOS).
#[derive(Debug, Clone)]
pub struct StillPolish {
    has_frame: bool,
    passes_done: u8,
    last_emit: Instant,
}

impl StillPolish {
    pub fn new(now: Instant) -> Self {
        Self {
            has_frame: false,
            passes_done: STILL_POLISH_MAX_PASSES,
            last_emit: now,
        }
    }

    /// Record that a genuine new screen frame was encoded; arms refinement passes.
    pub fn on_real_frame(&mut self, now: Instant) {
        self.has_frame = true;
        self.passes_done = 0;
        self.last_emit = now;
    }

    /// Disarm refinement (e.g., encoder/capturer rebuilt and no frame encoded yet).
    pub fn reset(&mut self, now: Instant) {
        self.has_frame = false;
        self.passes_done = STILL_POLISH_MAX_PASSES;
        self.last_emit = now;
    }

    /// Returns true if a refinement pass should be emitted now.
    pub fn should_polish(&self, now: Instant) -> bool {
        self.has_frame
            && self.passes_done < STILL_POLISH_MAX_PASSES
            && now.saturating_duration_since(self.last_emit) >= STILL_POLISH_INTERVAL
    }

    /// Mark one refinement pass as emitted.
    pub fn mark_polished(&mut self, now: Instant) {
        self.passes_done = self.passes_done.saturating_add(1);
        self.last_emit = now;
    }
}

/// Frame-stall watchdog (shared logic, unit-tested off Windows).
/// Static screens legitimately emit nothing (DXGI/WGC report no new
/// frame, polish passes exhaust), so silence alone is not a stall:
/// only escalate when the viewer is connected AND (input arrived
/// recently OR capture keeps producing frames the encoder swallows).
/// Stage 1: repeat last frame + IDR nudge. Stage 2: rebuild encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallAction { None, Nudge, Rebuild }

#[derive(Debug, Clone)]
pub struct StallWatchdog {
    last_emit: Instant,
    nudged_at: Option<Instant>,
    rebuilds: u32,
}
impl StallWatchdog {
    pub fn new(now: Instant) -> Self { Self { last_emit: now, nudged_at: None, rebuilds: 0 } }
    pub fn on_emit(&mut self, now: Instant) { self.last_emit = now; self.nudged_at = None; self.rebuilds = 0; }
    pub fn reset(&mut self, now: Instant) { self.last_emit = now; self.nudged_at = None; }
    pub fn check(&mut self, now: Instant, connected: bool, expect_motion: bool) -> StallAction {
        if !connected || !expect_motion { return StallAction::None; }
        let silent = now.saturating_duration_since(self.last_emit);
        if silent < Duration::from_secs(3) { return StallAction::None; }
        match self.nudged_at {
            None => { self.nudged_at = Some(now); StallAction::Nudge }
            Some(t) if now.saturating_duration_since(t) >= Duration::from_secs(4)
                && self.rebuilds < 3 => {
                self.rebuilds += 1; self.nudged_at = Some(now);
                self.last_emit = now; StallAction::Rebuild
            }
            _ => StallAction::None,
        }
    }
}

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

#[inline(always)]
fn build_center_map(src_len: usize, dst_len: usize, stride_mul: usize) -> Vec<(usize, usize, i32)> {
    let mut map = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        // Pixel-center aligned fixed-point coordinate: ((i + 0.5) * src / dst - 0.5) * 256
        let num = ((2 * i + 1) as i64 * (src_len as i64) * 128) / (dst_len as i64) - 128;
        let clamped = num.clamp(0, ((src_len.saturating_sub(1)) as i64) * 256);
        let p0 = (clamped >> 8) as usize;
        let p1 = (p0 + 1).min(src_len.saturating_sub(1));
        let w = (clamped & 0xFF) as i32;
        map.push((p0 * stride_mul, p1 * stride_mul, w));
    }
    map
}

#[inline(always)]
fn sample_rgb(r0: &[u8], r1: &[u8], s0: usize, s1: usize, wx: i32, wy: i32) -> (i32, i32, i32) {
    let iwx = 256 - wx;
    let iwy = 256 - wy;
    let w00 = iwx * iwy;
    let w01 = wx * iwy;
    let w10 = iwx * wy;
    let w11 = wx * wy;
    let b = (r0[s0] as i32 * w00 + r0[s1] as i32 * w01 + r1[s0] as i32 * w10 + r1[s1] as i32 * w11 + 32768) >> 16;
    let g = (r0[s0 + 1] as i32 * w00 + r0[s1 + 1] as i32 * w01 + r1[s0 + 1] as i32 * w10 + r1[s1 + 1] as i32 * w11 + 32768) >> 16;
    let r = (r0[s0 + 2] as i32 * w00 + r0[s1 + 2] as i32 * w01 + r1[s0 + 2] as i32 * w10 + r1[s1 + 2] as i32 * w11 + 32768) >> 16;
    (r, g, b)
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

    // Center-aligned bilinear luma + 2x2 averaged chroma (reduces colored-text chroma aliasing).
    let x_idx = build_center_map(sw, dw, 4);
    let y_idx = build_center_map(sh, dh, 1);
    let pairs_y = dh / 2;
    let pairs_x = dw / 2;
    for by in 0..pairs_y {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let (sy0a, sy0b, wy0) = y_idx[dy0];
        let (sy1a, sy1b, wy1) = y_idx[dy1];
        let r0a = &src[sy0a * src_stride..sy0a * src_stride + sw * 4];
        let r0b = &src[sy0b * src_stride..sy0b * src_stride + sw * 4];
        let r1a = &src[sy1a * src_stride..sy1a * src_stride + sw * 4];
        let r1b = &src[sy1b * src_stride..sy1b * src_stride + sw * 4];
        let d0 = dy0 * ys;
        let d1 = dy1 * ys;
        let uv_base = u_off + by * uvs;
        for bx in 0..pairs_x {
            let dx0 = bx * 2;
            let (sx0a, sx0b, wx0) = x_idx[dx0];
            let (sx1a, sx1b, wx1) = x_idx[dx0 + 1];
            let (r00, g00, b00) = sample_rgb(r0a, r0b, sx0a, sx0b, wx0, wy0);
            let (r01, g01, b01) = sample_rgb(r0a, r0b, sx1a, sx1b, wx1, wy0);
            let (r10, g10, b10) = sample_rgb(r1a, r1b, sx0a, sx0b, wx0, wy1);
            let (r11, g11, b11) = sample_rgb(r1a, r1b, sx1a, sx1b, wx1, wy1);
            dst[d0 + dx0] = rgb_to_y(r00, g00, b00);
            dst[d0 + dx0 + 1] = rgb_to_y(r01, g01, b01);
            dst[d1 + dx0] = rgb_to_y(r10, g10, b10);
            dst[d1 + dx0 + 1] = rgb_to_y(r11, g11, b11);
            let (u, v) = rgb_to_uv(
                (r00 + r01 + r10 + r11 + 2) >> 2,
                (g00 + g01 + g10 + g11 + 2) >> 2,
                (b00 + b01 + b10 + b11 + 2) >> 2,
            );
            dst[uv_base + dx0] = u;
            dst[uv_base + dx0 + 1] = v;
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
            let u_row = u_off + by * us;
            let v_row = v_off + by * vs;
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
                let (u, v) = rgb_to_uv(
                    (r00 + r01 + r10 + r11 + 2) >> 2,
                    (g00 + g01 + g10 + g11 + 2) >> 2,
                    (b00 + b01 + b10 + b11 + 2) >> 2,
                );
                dst[u_row + bx] = u;
                dst[v_row + bx] = v;
            }
        }
        return true;
    }

    let x_idx = build_center_map(sw, dw, 4);
    let y_idx = build_center_map(sh, dh, 1);
    let pairs_y = dh / 2;
    let pairs_x = dw / 2;
    for by in 0..pairs_y {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let (sy0a, sy0b, wy0) = y_idx[dy0];
        let (sy1a, sy1b, wy1) = y_idx[dy1];
        let r0a = &src[sy0a * src_stride..sy0a * src_stride + sw * 4];
        let r0b = &src[sy0b * src_stride..sy0b * src_stride + sw * 4];
        let r1a = &src[sy1a * src_stride..sy1a * src_stride + sw * 4];
        let r1b = &src[sy1b * src_stride..sy1b * src_stride + sw * 4];
        let d0 = dy0 * ys;
        let d1 = dy1 * ys;
        let u_base = u_off + by * us;
        let v_base = v_off + by * vs;
        for bx in 0..pairs_x {
            let dx0 = bx * 2;
            let (sx0a, sx0b, wx0) = x_idx[dx0];
            let (sx1a, sx1b, wx1) = x_idx[dx0 + 1];
            let (r00, g00, b00) = sample_rgb(r0a, r0b, sx0a, sx0b, wx0, wy0);
            let (r01, g01, b01) = sample_rgb(r0a, r0b, sx1a, sx1b, wx1, wy0);
            let (r10, g10, b10) = sample_rgb(r1a, r1b, sx0a, sx0b, wx0, wy1);
            let (r11, g11, b11) = sample_rgb(r1a, r1b, sx1a, sx1b, wx1, wy1);
            dst[d0 + dx0] = rgb_to_y(r00, g00, b00);
            dst[d0 + dx0 + 1] = rgb_to_y(r01, g01, b01);
            dst[d1 + dx0] = rgb_to_y(r10, g10, b10);
            dst[d1 + dx0 + 1] = rgb_to_y(r11, g11, b11);
            let (u, v) = rgb_to_uv(
                (r00 + r01 + r10 + r11 + 2) >> 2,
                (g00 + g01 + g10 + g11 + 2) >> 2,
                (b00 + b01 + b10 + b11 + 2) >> 2,
            );
            dst[u_base + bx] = u;
            dst[v_base + bx] = v;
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

#[inline(always)]
fn bilinear_u8(v00: u8, v01: u8, v10: u8, v11: u8, wx: i32, wy: i32) -> u8 {
    let iwx = 256 - wx;
    let iwy = 256 - wy;
    let acc = v00 as i32 * (iwx * iwy)
        + v01 as i32 * (wx * iwy)
        + v10 as i32 * (iwx * wy)
        + v11 as i32 * (wx * wy)
        + 32768;
    (acc >> 16).clamp(0, 255) as u8
}

/// Bilinear NV12 downscaler (center-aligned).
/// Expects tightly-packed Y (sw*sh) + interleaved UV (sw*sh/2).
pub fn scale_nv12(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
    let sy_len = sw * sh;
    let dy_len = dw * dh;
    if src.len() < sy_len + sy_len / 2 || sw < 2 || sh < 2 || dw < 2 || dh < 2 {
        return false;
    }
    dst.resize(dy_len + dy_len / 2, 0);
    let x_map = build_center_map(sw, dw, 1);
    let y_map = build_center_map(sh, dh, 1);
    for (y, &(sy0, sy1, wy)) in y_map.iter().enumerate() {
        let r0 = &src[sy0 * sw..(sy0 + 1) * sw];
        let r1 = &src[sy1 * sw..(sy1 + 1) * sw];
        let dst_row = &mut dst[y * dw..(y + 1) * dw];
        for (x, &(sx0, sx1, wx)) in x_map.iter().enumerate() {
            dst_row[x] = bilinear_u8(r0[sx0], r0[sx1], r1[sx0], r1[sx1], wx, wy);
        }
    }
    let sh_uv = sh / 2;
    let dh_uv = dh / 2;
    let sw_uv = sw / 2;
    let dw_uv = dw / 2;
    let src_uv = &src[sy_len..];
    let dst_uv = &mut dst[dy_len..];
    let uvx = build_center_map(sw_uv, dw_uv, 2);
    let uvy = build_center_map(sh_uv, dh_uv, 1);
    for (y, &(sy0, sy1, wy)) in uvy.iter().enumerate() {
        let r0 = sy0 * sw;
        let r1 = sy1 * sw;
        let dr = y * dw;
        for (x, &(sx0, sx1, wx)) in uvx.iter().enumerate() {
            dst_uv[dr + x * 2] = bilinear_u8(
                src_uv[r0 + sx0],
                src_uv[r0 + sx1],
                src_uv[r1 + sx0],
                src_uv[r1 + sx1],
                wx,
                wy,
            );
            dst_uv[dr + x * 2 + 1] = bilinear_u8(
                src_uv[r0 + sx0 + 1],
                src_uv[r0 + sx1 + 1],
                src_uv[r1 + sx0 + 1],
                src_uv[r1 + sx1 + 1],
                wx,
                wy,
            );
        }
    }
    true
}

/// Bilinear I420 downscaler (center-aligned). Expects tightly-packed Y + U + V planes.
pub fn scale_i420(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) -> bool {
    let sy_len = sw * sh;
    let su_len = (sw / 2) * (sh / 2);
    let dy_len = dw * dh;
    let du_len = (dw / 2) * (dh / 2);
    if src.len() < sy_len + su_len * 2 || sw < 2 || sh < 2 || dw < 2 || dh < 2 {
        return false;
    }
    dst.resize(dy_len + du_len * 2, 0);
    let x_map = build_center_map(sw, dw, 1);
    let y_map = build_center_map(sh, dh, 1);
    for (y, &(sy0, sy1, wy)) in y_map.iter().enumerate() {
        let r0 = &src[sy0 * sw..(sy0 + 1) * sw];
        let r1 = &src[sy1 * sw..(sy1 + 1) * sw];
        let dr = &mut dst[y * dw..(y + 1) * dw];
        for (x, &(sx0, sx1, wx)) in x_map.iter().enumerate() {
            dr[x] = bilinear_u8(r0[sx0], r0[sx1], r1[sx0], r1[sx1], wx, wy);
        }
    }
    let (sh_uv, sw_uv, dh_uv, dw_uv) = (sh / 2, sw / 2, dh / 2, dw / 2);
    let uvx = build_center_map(sw_uv, dw_uv, 1);
    let uvy = build_center_map(sh_uv, dh_uv, 1);
    for plane in 0..2 {
        let s_off = sy_len + plane * su_len;
        let d_off = dy_len + plane * du_len;
        for (y, &(sy0, sy1, wy)) in uvy.iter().enumerate() {
            let r0 = s_off + sy0 * sw_uv;
            let r1 = s_off + sy1 * sw_uv;
            let dr = d_off + y * dw_uv;
            for (x, &(sx0, sx1, wx)) in uvx.iter().enumerate() {
                dst[dr + x] = bilinear_u8(
                    src[r0 + sx0],
                    src[r0 + sx1],
                    src[r1 + sx0],
                    src[r1 + sx1],
                    wx,
                    wy,
                );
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
    fn i420_native_and_scaled_respect_stride() {
        let src = vec![0u8; 8 * 4 * 4];
        let mut dst = Vec::new();
        assert!(bgra_to_i420_scaled(&src, 32, 8, 4, &mut dst, 8, 4, 8, 4, 4, 32, 40));
        assert_eq!(dst.len(), 48);
        assert_eq!(dst[0], 16);
        assert_eq!(dst[32], 128);
        assert_eq!(dst[40], 128);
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
    fn yuv_downscalers_produce_exact_size_and_blend() {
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
    fn still_polish_emits_two_passes_after_motion_stops() {
        let t0 = Instant::now();
        let mut sp = StillPolish::new(t0);
        // Initially disarmed until a real frame arrives.
        assert!(!sp.should_polish(t0 + Duration::from_secs(1)));
        sp.on_real_frame(t0);
        assert!(!sp.should_polish(t0 + Duration::from_millis(60)));
        assert!(sp.should_polish(t0 + STILL_POLISH_INTERVAL));
        sp.mark_polished(t0 + STILL_POLISH_INTERVAL);
        // Second pass waits another interval.
        assert!(!sp.should_polish(t0 + STILL_POLISH_INTERVAL + Duration::from_millis(50)));
        assert!(sp.should_polish(t0 + STILL_POLISH_INTERVAL * 2));
        sp.mark_polished(t0 + STILL_POLISH_INTERVAL * 2);
        // Stops after max passes (no endless bandwidth burn).
        assert!(!sp.should_polish(t0 + Duration::from_secs(5)));
        // New real frame re-arms.
        let t1 = t0 + Duration::from_secs(2);
        sp.on_real_frame(t1);
        assert!(sp.should_polish(t1 + STILL_POLISH_INTERVAL));
        // Reset disarms.
        sp.reset(t1);
        assert!(!sp.should_polish(t1 + Duration::from_secs(5)));
    }

    #[test]
    fn frame_hash_detects_change() {
        let mut a = vec![0u8; 4096];
        let b = a.clone();
        assert_eq!(sample_frame_hash(&a), sample_frame_hash(&b));
        a[2048] = 42;
        assert_ne!(sample_frame_hash(&a), sample_frame_hash(&b));
    }

    #[test]
    fn stall_watchdog_escalates_only_when_motion_expected() {
        let t0 = Instant::now();
        let mut wd = StallWatchdog::new(t0);
        // static screen, no input: silence is normal, never escalate
        assert_eq!(wd.check(t0 + Duration::from_secs(60), true, false), StallAction::None);
        // disconnected: never escalate
        assert_eq!(wd.check(t0 + Duration::from_secs(60), false, true), StallAction::None);
        // input recent but no frames for 3s: nudge, then rebuild after 4s more
        assert_eq!(wd.check(t0 + Duration::from_secs(3), true, true), StallAction::Nudge);
        assert_eq!(wd.check(t0 + Duration::from_secs(5), true, true), StallAction::None);
        assert_eq!(wd.check(t0 + Duration::from_secs(7), true, true), StallAction::Rebuild);
        // emit clears escalation
        wd.on_emit(t0 + Duration::from_secs(8));
        assert_eq!(wd.check(t0 + Duration::from_secs(9), true, true), StallAction::None);
    }
}
