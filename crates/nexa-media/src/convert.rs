//! BGRA screen pixels to the NV12 the encoders take (BT.709, video range), scaled to
//! the stream's size on the way. Used where the capturer hands over plain memory:
//! Windows' desktop duplication, for now.

use std::cell::RefCell;

use crate::CpuFrame;

/// Fixed-point weights sum to this.
const ONE: u32 = 1 << 14;

/// Contiguous area-averaging tap table for one axis: eliminates per-pixel `Vec`
/// allocations and enables caching across frames of the same `(sw, sh) -> (dw, dh)`.
struct FlatTaps {
    /// `(first_src_index, weights_offset, weights_len)` per destination coordinate.
    spans: Vec<(usize, usize, usize)>,
    weights: Vec<u32>,
}

/// Precomputed flat area-averaging (box-filter) resampling weights along one axis.
///
/// Using a single contiguous `weights` buffer with `(first_src, offset, len)` spans
/// avoids per-pixel `Vec` allocations and improves cache locality during downscaling.
impl FlatTaps {
    fn build(src: usize, dst: usize) -> Self {
        let scale = src as f64 / dst as f64;
        let mut spans = Vec::with_capacity(dst);
        let mut weights = Vec::with_capacity(dst * 3);
        for i in 0..dst {
            let (lo, hi) = (i as f64 * scale, ((i + 1) as f64 * scale).min(src as f64));
            let first = (lo.floor() as usize).min(src - 1);
            let last = (hi.ceil() as usize).clamp(first + 1, src);
            let start = weights.len();
            let mut sum = 0u32;
            let mut max_idx = start;
            let mut max_val = 0u32;
            for s in first..last {
                let covered = hi.min(s as f64 + 1.0) - lo.max(s as f64);
                let wgt = (covered.max(0.0) / (hi - lo) * f64::from(ONE)).round() as u32;
                sum += wgt;
                if wgt >= max_val {
                    max_val = wgt;
                    max_idx = weights.len();
                }
                weights.push(wgt);
            }
            // Rounding must not brighten or darken: the largest share takes the rest.
            if start < weights.len() {
                weights[max_idx] = (weights[max_idx] + ONE).saturating_sub(sum);
            }
            spans.push((first, start, weights.len() - start));
        }
        Self { spans, weights }
    }
}

/// Thread-local cached resample tables and reusable scratch buffers so downscaled frames
/// avoid ~31 MB of per-frame heap allocations and OS thread creation on both Windows and Linux.
#[derive(Default)]
struct ResampleCache {
    key: (usize, usize, usize, usize),
    xt: Option<FlatTaps>,
    yt: Option<FlatTaps>,
    rows: Vec<[u16; 3]>,
    row0: Vec<[u8; 3]>,
    row1: Vec<[u8; 3]>,
}

impl ResampleCache {
    fn prepare(&mut self, sw: usize, sh: usize, w: usize, h: usize) {
        let key = (sw, sh, w, h);
        if self.key != key || self.xt.is_none() || self.yt.is_none() {
            self.xt = Some(FlatTaps::build(sw, w));
            self.yt = Some(FlatTaps::build(sh, h));
            self.key = key;
        }
        let needed_rows = w * sh;
        if self.rows.len() != needed_rows {
            self.rows.resize(needed_rows, [0u16; 3]);
        }
        if self.row0.len() != w {
            self.row0.resize(w, [0u8; 3]);
            self.row1.resize(w, [0u8; 3]);
        }
    }

    /// Runs the horizontal pass into `self.rows` (8.8 fixed-point RGB), then fuses the
    /// vertical pass directly into two output rows at a time, invoking `emit_pair(cy, &row0, &row1)`
    /// to write NV12 or I420 directly without allocating an intermediate full-frame RGB buffer.
    #[allow(clippy::too_many_arguments)]
    fn resample_pairs(
        &mut self,
        src: &[u8],
        sw: usize,
        sh: usize,
        stride: usize,
        w: usize,
        h: usize,
        mut emit_pair: impl FnMut(usize, &[[u8; 3]], &[[u8; 3]]),
    ) {
        self.prepare(sw, sh, w, h);
        let xt = self.xt.as_ref().expect("prepared");
        let yt = self.yt.as_ref().expect("prepared");

        // Horizontal pass, one row per source row, in 8.8 fixed point (fits u16:
        // 255 * ONE >> 6 = 65280).
        for sy in 0..sh {
            let dst_row = &mut self.rows[sy * w..(sy + 1) * w];
            let Some(line) = src.get(sy * stride..sy * stride + sw * 4) else {
                dst_row.fill([0, 0, 0]);
                continue;
            };
            for (&(first, w_start, w_len), o) in xt.spans.iter().zip(dst_row.iter_mut()) {
                let mut acc = [0u32; 3];
                let wslice = &xt.weights[w_start..w_start + w_len];
                for (k, &wgt) in wslice.iter().enumerate() {
                    let base = (first + k) * 4;
                    acc[0] += u32::from(line[base + 2]) * wgt;
                    acc[1] += u32::from(line[base + 1]) * wgt;
                    acc[2] += u32::from(line[base]) * wgt;
                }
                *o = [(acc[0] >> 6) as u16, (acc[1] >> 6) as u16, (acc[2] >> 6) as u16];
            }
        }

        // Fused vertical pass: compute two consecutive output RGB rows and emit YUV directly.
        let compute_row = |dy: usize, out: &mut [[u8; 3]]| {
            let (first, w_start, w_len) = yt.spans[dy];
            let wslice = &yt.weights[w_start..w_start + w_len];
            for (dx, o) in out.iter_mut().enumerate() {
                let mut acc = [0u32; 3];
                for (k, &wgt) in wslice.iter().enumerate() {
                    let p = self.rows[(first + k) * w + dx];
                    acc[0] += u32::from(p[0]) * wgt;
                    acc[1] += u32::from(p[1]) * wgt;
                    acc[2] += u32::from(p[2]) * wgt;
                }
                *o = [
                    ((acc[0] + (1 << 21)) >> 22).min(255) as u8,
                    ((acc[1] + (1 << 21)) >> 22).min(255) as u8,
                    ((acc[2] + (1 << 21)) >> 22).min(255) as u8,
                ];
            }
        };

        for cy in 0..(h / 2) {
            compute_row(cy * 2, &mut self.row0);
            compute_row(cy * 2 + 1, &mut self.row1);
            emit_pair(cy, &self.row0, &self.row1);
        }
    }
}

thread_local! {
    static RESAMPLE_CACHE: RefCell<ResampleCache> = RefCell::new(ResampleCache::default());
}

/// How many threads share one 1:1 scalar conversion on non-AVX2 hosts.
fn workers(rows: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 4)
        .min(rows.max(1))
}

/// Converts `src` (BGRA rows of `stride` bytes, `sw` × `sh`) to NV12 at `dw` × `dh`
/// (both even). A different size is reached by area averaging; chroma averages each
/// 2×2 block of the result.
pub fn bgra_to_nv12(src: &[u8], sw: u32, sh: u32, stride: usize, dw: u32, dh: u32) -> CpuFrame {
    let mut frame = CpuFrame {
        width: 0,
        height: 0,
        y: Vec::new(),
        uv: Vec::new(),
    };
    bgra_to_nv12_into(src, sw, sh, stride, dw, dh, &mut frame);
    frame
}

/// Like [`bgra_to_nv12`], reusing `out`'s luma and chroma buffers when their size matches.
pub fn bgra_to_nv12_into(
    src: &[u8],
    sw: u32,
    sh: u32,
    stride: usize,
    dw: u32,
    dh: u32,
    out: &mut CpuFrame,
) {
    let (dw, dh) = (dw.max(2) & !1, dh.max(2) & !1);
    let (sw, sh) = (sw.max(1) as usize, sh.max(1) as usize);
    let (w, h) = (dw as usize, dh as usize);
    out.width = dw;
    out.height = dh;
    out.y.resize(w * h, 0);
    out.uv.resize(w * h / 2, 0);

    // Fast path: 1:1 BGRA -> NV12.
    if (sw, sh) == (w, h) && stride >= w * 4 && h >= 2 && src.len() >= (h - 1) * stride + w * 4 {
        let pairs = h / 2;
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // Run inline on the calling thread: AVX2 converts 1080p in ~0.5 ms on one
            // core, whereas spawning OS threads per frame costs ~2-3 ms on Windows due to
            // loader-lock DLL_THREAD_ATTACH/DETACH overhead and loses MMCSS priority.
            for p in 0..pairs {
                let row0 = p * 2;
                let s0 = &src[row0 * stride..row0 * stride + w * 4];
                let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
                let (y0, y1) = out.y[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
                let uvr = &mut out.uv[p * w..(p + 1) * w];
                // SAFETY: runtime checked AVX2 above; slice lengths are w*4, w, w, w.
                unsafe { convert_pair_avx2(s0, s1, y0, y1, uvr, w) };
            }
            return;
        }
        let band_pairs = pairs.div_ceil(workers(pairs));
        std::thread::scope(|scope| {
            for (band_idx, (y_chunk, uv_chunk)) in out
                .y
                .chunks_mut(band_pairs * 2 * w)
                .zip(out.uv.chunks_mut(band_pairs * w))
                .enumerate()
            {
                let start_pair = band_idx * band_pairs;
                scope.spawn(move || {
                    let count = uv_chunk.len() / w;
                    for p in 0..count {
                        let row0 = (start_pair + p) * 2;
                        let s0 = &src[row0 * stride..row0 * stride + w * 4];
                        let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
                        let (y0, y1) = y_chunk[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
                        let uvr = &mut uv_chunk[p * w..(p + 1) * w];
                        convert_pair_scalar(s0, s1, y0, y1, uvr, 0, w);
                    }
                });
            }
        });
        return;
    }

    if (sw, sh) != (w, h) {
        RESAMPLE_CACHE.with(|cell| {
            cell.borrow_mut()
                .resample_pairs(src, sw, sh, stride, w, h, |cy, r0, r1| {
                    let (y0, y1) = out.y[(cy * 2) * w..(cy * 2 + 2) * w].split_at_mut(w);
                    let uv_row = &mut out.uv[cy * w..(cy + 1) * w];
                    for cx in 0..(w / 2) {
                        let x0 = cx * 2;
                        let p00 = r0[x0];
                        let p01 = r0[x0 + 1];
                        let p10 = r1[x0];
                        let p11 = r1[x0 + 1];
                        y0[x0] = luma(i32::from(p00[0]), i32::from(p00[1]), i32::from(p00[2]));
                        y0[x0 + 1] = luma(i32::from(p01[0]), i32::from(p01[1]), i32::from(p01[2]));
                        y1[x0] = luma(i32::from(p10[0]), i32::from(p10[1]), i32::from(p10[2]));
                        y1[x0 + 1] = luma(i32::from(p11[0]), i32::from(p11[1]), i32::from(p11[2]));
                        let r = i32::from(p00[0])
                            + i32::from(p01[0])
                            + i32::from(p10[0])
                            + i32::from(p11[0]);
                        let g = i32::from(p00[1])
                            + i32::from(p01[1])
                            + i32::from(p10[1])
                            + i32::from(p11[1]);
                        let b = i32::from(p00[2])
                            + i32::from(p01[2])
                            + i32::from(p10[2])
                            + i32::from(p11[2]);
                        let (u, v) = chroma(r / 4, g / 4, b / 4);
                        uv_row[x0] = u;
                        uv_row[x0 + 1] = v;
                    }
                });
        });
        return;
    }

    let px = |x: usize, y: usize| -> (i32, i32, i32) {
        let i = y * stride + x * 4;
        match src.get(i..i + 3) {
            Some(p) => (i32::from(p[2]), i32::from(p[1]), i32::from(p[0])),
            None => (0, 0, 0),
        }
    };
    for dy in 0..h {
        let row = &mut out.y[dy * w..(dy + 1) * w];
        for (dx, dst) in row.iter_mut().enumerate() {
            let (r, g, b) = px(dx, dy);
            *dst = luma(r, g, b);
        }
    }
    for cy in 0..h / 2 {
        for cx in 0..w / 2 {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (ox, oy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (pr, pg, pb) = px(cx * 2 + ox, cy * 2 + oy);
                r += pr;
                g += pg;
                b += pb;
            }
            let (u, v) = chroma(r / 4, g / 4, b / 4);
            out.uv[cy * w + cx * 2] = u;
            out.uv[cy * w + cx * 2 + 1] = v;
        }
    }
}

/// Converts `src` (BGRA rows of `stride` bytes, `sw` × `sh`) directly into planar I420
/// (`y_out`, `u_out`, `v_out`) at `dw` × `dh` (both even), reusing existing allocations.
///
/// Uses the single-pass AVX2 fast path on 1:1 x86_64 frames (avoiding NV12 scratch copies
/// and UV deinterleaving) and area-averaging downscale when `(sw, sh) != (dw, dh)`.
#[allow(clippy::too_many_arguments)]
pub fn bgra_to_i420_into(
    src: &[u8],
    sw: u32,
    sh: u32,
    stride: usize,
    dw: u32,
    dh: u32,
    y_out: &mut Vec<u8>,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) {
    let (dw, dh) = (dw.max(2) & !1, dh.max(2) & !1);
    let (sw, sh) = (sw.max(1) as usize, sh.max(1) as usize);
    let (w, h) = (dw as usize, dh as usize);
    let cw = w / 2;
    let ch = h / 2;
    y_out.resize(w * h, 0);
    u_out.resize(cw * ch, 0);
    v_out.resize(cw * ch, 0);

    if (sw, sh) == (w, h) && stride >= w * 4 && h >= 2 && src.len() >= (h - 1) * stride + w * 4 {
        let pairs = h / 2;
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            for p in 0..pairs {
                let row0 = p * 2;
                let s0 = &src[row0 * stride..row0 * stride + w * 4];
                let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
                let (y0, y1) = y_out[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
                let ur = &mut u_out[p * cw..(p + 1) * cw];
                let vr = &mut v_out[p * cw..(p + 1) * cw];
                // SAFETY: runtime checked AVX2 above; slice lengths are w*4, w, w, w/2, w/2.
                unsafe { convert_pair_i420_avx2(s0, s1, y0, y1, ur, vr, w) };
            }
            return;
        }
        let band_pairs = pairs.div_ceil(workers(pairs));
        std::thread::scope(|scope| {
            for (band_idx, ((y_chunk, u_chunk), v_chunk)) in y_out
                .chunks_mut(band_pairs * 2 * w)
                .zip(u_out.chunks_mut(band_pairs * cw))
                .zip(v_out.chunks_mut(band_pairs * cw))
                .enumerate()
            {
                let start_pair = band_idx * band_pairs;
                scope.spawn(move || {
                    let count = u_chunk.len() / cw;
                    for p in 0..count {
                        let row0 = (start_pair + p) * 2;
                        let s0 = &src[row0 * stride..row0 * stride + w * 4];
                        let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
                        let (y0, y1) = y_chunk[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
                        let ur = &mut u_chunk[p * cw..(p + 1) * cw];
                        let vr = &mut v_chunk[p * cw..(p + 1) * cw];
                        convert_pair_i420_scalar(s0, s1, y0, y1, ur, vr, 0, w);
                    }
                });
            }
        });
        return;
    }

    if (sw, sh) != (w, h) {
        RESAMPLE_CACHE.with(|cell| {
            cell.borrow_mut()
                .resample_pairs(src, sw, sh, stride, w, h, |cy, r0, r1| {
                    let (y0, y1) = y_out[(cy * 2) * w..(cy * 2 + 2) * w].split_at_mut(w);
                    let u_row = &mut u_out[cy * cw..(cy + 1) * cw];
                    let v_row = &mut v_out[cy * cw..(cy + 1) * cw];
                    for cx in 0..cw {
                        let x0 = cx * 2;
                        let p00 = r0[x0];
                        let p01 = r0[x0 + 1];
                        let p10 = r1[x0];
                        let p11 = r1[x0 + 1];
                        y0[x0] = luma(i32::from(p00[0]), i32::from(p00[1]), i32::from(p00[2]));
                        y0[x0 + 1] = luma(i32::from(p01[0]), i32::from(p01[1]), i32::from(p01[2]));
                        y1[x0] = luma(i32::from(p10[0]), i32::from(p10[1]), i32::from(p10[2]));
                        y1[x0 + 1] = luma(i32::from(p11[0]), i32::from(p11[1]), i32::from(p11[2]));
                        let r = i32::from(p00[0])
                            + i32::from(p01[0])
                            + i32::from(p10[0])
                            + i32::from(p11[0]);
                        let g = i32::from(p00[1])
                            + i32::from(p01[1])
                            + i32::from(p10[1])
                            + i32::from(p11[1]);
                        let b = i32::from(p00[2])
                            + i32::from(p01[2])
                            + i32::from(p10[2])
                            + i32::from(p11[2]);
                        let (u, v) = chroma(r / 4, g / 4, b / 4);
                        u_row[cx] = u;
                        v_row[cx] = v;
                    }
                });
        });
        return;
    }

    let px = |x: usize, y: usize| -> (i32, i32, i32) {
        let i = y * stride + x * 4;
        match src.get(i..i + 3) {
            Some(p) => (i32::from(p[2]), i32::from(p[1]), i32::from(p[0])),
            None => (0, 0, 0),
        }
    };
    for dy in 0..h {
        let row = &mut y_out[dy * w..(dy + 1) * w];
        for (dx, dst) in row.iter_mut().enumerate() {
            let (r, g, b) = px(dx, dy);
            *dst = luma(r, g, b);
        }
    }
    for cy in 0..ch {
        for cx in 0..cw {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (ox, oy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (pr, pg, pb) = px(cx * 2 + ox, cy * 2 + oy);
                r += pr;
                g += pg;
                b += pb;
            }
            let (u, v) = chroma(r / 4, g / 4, b / 4);
            u_out[cy * cw + cx] = u;
            v_out[cy * cw + cx] = v;
        }
    }
}

/// Converts even-aligned BGRA row range `[row_start..row_end)` of a 1:1 `w × h` frame
/// directly into pre-allocated planar I420 buffers (`y_out`, `u_out`, `v_out`), leaving
/// all rows outside `[row_start..row_end)` untouched.
///
/// Returns `false` if the geometry or buffer sizes do not satisfy the 1:1 fast-path
/// preconditions (callers should fall back to [`bgra_to_i420_into`]).
#[allow(clippy::too_many_arguments)]
pub fn bgra_to_i420_rows_into(
    src: &[u8],
    w: u32,
    h: u32,
    stride: usize,
    row_start: usize,
    row_end: usize,
    y_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
) -> bool {
    let (w, h) = (w as usize, h as usize);
    if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return false;
    }
    let cw = w / 2;
    let ch = h / 2;
    let Some(row_bytes) = w.checked_mul(4) else {
        return false;
    };
    let Some(src_needed) = (h - 1)
        .checked_mul(stride)
        .and_then(|off| off.checked_add(row_bytes))
    else {
        return false;
    };
    let Some(y_needed) = w.checked_mul(h) else {
        return false;
    };
    let Some(uv_needed) = cw.checked_mul(ch) else {
        return false;
    };
    if stride < row_bytes
        || src.len() < src_needed
        || y_out.len() < y_needed
        || u_out.len() < uv_needed
        || v_out.len() < uv_needed
    {
        return false;
    }
    if row_start >= row_end || row_start >= h {
        return true;
    }
    let start_pair = (row_start & !1) / 2;
    let end_pair = (row_end.min(h).saturating_add(1).min(h) & !1) / 2;
    if start_pair >= end_pair {
        return true;
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        for p in start_pair..end_pair {
            let row0 = p * 2;
            let s0 = &src[row0 * stride..row0 * stride + w * 4];
            let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
            let (y0, y1) = y_out[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
            let ur = &mut u_out[p * cw..(p + 1) * cw];
            let vr = &mut v_out[p * cw..(p + 1) * cw];
            // SAFETY: runtime checked AVX2 above; slice lengths are w*4, w, w, w/2, w/2.
            unsafe { convert_pair_i420_avx2(s0, s1, y0, y1, ur, vr, w) };
        }
        return true;
    }
    for p in start_pair..end_pair {
        let row0 = p * 2;
        let s0 = &src[row0 * stride..row0 * stride + w * 4];
        let s1 = &src[(row0 + 1) * stride..(row0 + 1) * stride + w * 4];
        let (y0, y1) = y_out[(p * 2) * w..(p * 2 + 2) * w].split_at_mut(w);
        let ur = &mut u_out[p * cw..(p + 1) * cw];
        let vr = &mut v_out[p * cw..(p + 1) * cw];
        convert_pair_i420_scalar(s0, s1, y0, y1, ur, vr, 0, w);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn convert_pair_i420_scalar(
    s0: &[u8],
    s1: &[u8],
    y0: &mut [u8],
    y1: &mut [u8],
    ur: &mut [u8],
    vr: &mut [u8],
    start_x: usize,
    w: usize,
) {
    for cx in (start_x / 2)..(w / 2) {
        let x0 = cx * 2;
        let o0 = x0 * 4;
        let (b00, g00, r00) = (
            i32::from(s0[o0]),
            i32::from(s0[o0 + 1]),
            i32::from(s0[o0 + 2]),
        );
        let (b01, g01, r01) = (
            i32::from(s0[o0 + 4]),
            i32::from(s0[o0 + 5]),
            i32::from(s0[o0 + 6]),
        );
        let (b10, g10, r10) = (
            i32::from(s1[o0]),
            i32::from(s1[o0 + 1]),
            i32::from(s1[o0 + 2]),
        );
        let (b11, g11, r11) = (
            i32::from(s1[o0 + 4]),
            i32::from(s1[o0 + 5]),
            i32::from(s1[o0 + 6]),
        );
        y0[x0] = luma(r00, g00, b00);
        y0[x0 + 1] = luma(r01, g01, b01);
        y1[x0] = luma(r10, g10, b10);
        y1[x0 + 1] = luma(r11, g11, b11);
        let (u, v) = chroma(
            (r00 + r01 + r10 + r11) / 4,
            (g00 + g01 + g10 + g11) / 4,
            (b00 + b01 + b10 + b11) / 4,
        );
        ur[cx] = u;
        vr[cx] = v;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn convert_pair_i420_avx2(
    s0: &[u8],
    s1: &[u8],
    y0: &mut [u8],
    y1: &mut [u8],
    ur: &mut [u8],
    vr: &mut [u8],
    w: usize,
) {
    use std::arch::x86_64::*;

    let mask_00ff = _mm256_set1_epi32(0x00ff_00ff);
    let mask_ff = _mm256_set1_epi32(0x0000_00ff);
    let mask_ffff = _mm256_set1_epi32(0x0000_ffff);
    let c_ybr = _mm256_set1_epi32((47 << 16) | 16);
    let c_yg = _mm256_set1_epi32(157);
    let c_128 = _mm256_set1_epi32(128);
    let c_16 = _mm256_set1_epi32(16);
    let c_235 = _mm256_set1_epi32(235);
    let zero256 = _mm256_setzero_si256();

    let c_ur = _mm_set1_epi32(-26);
    let c_ug = _mm_set1_epi32(-87);
    let c_ub = _mm_set1_epi32(112);
    let c_vr = _mm_set1_epi32(112);
    let c_vg = _mm_set1_epi32(-102);
    let c_vb = _mm_set1_epi32(-10);
    let c128_128 = _mm_set1_epi32(128);
    let c16_128 = _mm_set1_epi32(16);
    let c240_128 = _mm_set1_epi32(240);
    let zero128 = _mm_setzero_si128();

    let mut x = 0usize;
    while x + 8 <= w {
        // SAFETY: x + 8 <= w guarantees 32 bytes in s0/s1, 8 bytes in y0/y1, and 4 bytes in ur/vr.
        unsafe {
            let p0 = _mm256_loadu_si256(s0.as_ptr().add(x * 4).cast());
            let p1 = _mm256_loadu_si256(s1.as_ptr().add(x * 4).cast());

            let br0 = _mm256_and_si256(p0, mask_00ff);
            let g0 = _mm256_and_si256(_mm256_srli_epi32(p0, 8), mask_ff);

            let br1 = _mm256_and_si256(p1, mask_00ff);
            let g1 = _mm256_and_si256(_mm256_srli_epi32(p1, 8), mask_ff);

            let l0 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_madd_epi16(br0, c_ybr),
                            _mm256_madd_epi16(g0, c_yg),
                        ),
                        c_128,
                    ),
                    8,
                ),
                c_16,
            );
            let l0 = _mm256_min_epi32(_mm256_max_epi32(l0, c_16), c_235);

            let l1 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_madd_epi16(br1, c_ybr),
                            _mm256_madd_epi16(g1, c_yg),
                        ),
                        c_128,
                    ),
                    8,
                ),
                c_16,
            );
            let l1 = _mm256_min_epi32(_mm256_max_epi32(l1, c_16), c_235);

            let p16_0 = _mm256_permute4x64_epi64(_mm256_packus_epi32(l0, zero256), 0b11_01_10_00);
            let p8_0 = _mm_packus_epi16(_mm256_castsi256_si128(p16_0), zero128);
            std::ptr::write_unaligned(
                y0.as_mut_ptr().add(x).cast::<i64>(),
                _mm_cvtsi128_si64(p8_0),
            );

            let p16_1 = _mm256_permute4x64_epi64(_mm256_packus_epi32(l1, zero256), 0b11_01_10_00);
            let p8_1 = _mm_packus_epi16(_mm256_castsi256_si128(p16_1), zero128);
            std::ptr::write_unaligned(
                y1.as_mut_ptr().add(x).cast::<i64>(),
                _mm_cvtsi128_si64(p8_1),
            );

            let brs = _mm256_add_epi16(br0, br1);
            let gs = _mm256_add_epi32(g0, g1);

            let bs = _mm256_and_si256(brs, mask_ffff);
            let rs = _mm256_srli_epi32(brs, 16);

            let rh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(rs, rs), 0b11_01_10_00);
            let gh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(gs, gs), 0b11_01_10_00);
            let bh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(bs, bs), 0b11_01_10_00);

            let ra = _mm_srli_epi32(_mm256_castsi256_si128(rh), 2);
            let ga = _mm_srli_epi32(_mm256_castsi256_si128(gh), 2);
            let ba = _mm_srli_epi32(_mm256_castsi256_si128(bh), 2);

            let u = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(c_ur, ra), _mm_mullo_epi32(c_ug, ga)),
                        _mm_add_epi32(_mm_mullo_epi32(c_ub, ba), c128_128),
                    ),
                    8,
                ),
                c128_128,
            );
            let u = _mm_min_epi32(_mm_max_epi32(u, c16_128), c240_128);

            let v = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(c_vr, ra), _mm_mullo_epi32(c_vg, ga)),
                        _mm_add_epi32(_mm_mullo_epi32(c_vb, ba), c128_128),
                    ),
                    8,
                ),
                c128_128,
            );
            let v = _mm_min_epi32(_mm_max_epi32(v, c16_128), c240_128);

            let u16 = _mm_packus_epi32(u, zero128);
            let u8 = _mm_packus_epi16(u16, zero128);
            std::ptr::write_unaligned(
                ur.as_mut_ptr().add(x / 2).cast::<i32>(),
                _mm_cvtsi128_si32(u8),
            );

            let v16 = _mm_packus_epi32(v, zero128);
            let v8 = _mm_packus_epi16(v16, zero128);
            std::ptr::write_unaligned(
                vr.as_mut_ptr().add(x / 2).cast::<i32>(),
                _mm_cvtsi128_si32(v8),
            );
        }
        x += 8;
    }
    if x < w {
        convert_pair_i420_scalar(s0, s1, y0, y1, ur, vr, x, w);
    }
}

fn convert_pair_scalar(
    s0: &[u8],
    s1: &[u8],
    y0: &mut [u8],
    y1: &mut [u8],
    uvr: &mut [u8],
    start_x: usize,
    w: usize,
) {
    for cx in (start_x / 2)..(w / 2) {
        let x0 = cx * 2;
        let o0 = x0 * 4;
        let (b00, g00, r00) = (
            i32::from(s0[o0]),
            i32::from(s0[o0 + 1]),
            i32::from(s0[o0 + 2]),
        );
        let (b01, g01, r01) = (
            i32::from(s0[o0 + 4]),
            i32::from(s0[o0 + 5]),
            i32::from(s0[o0 + 6]),
        );
        let (b10, g10, r10) = (
            i32::from(s1[o0]),
            i32::from(s1[o0 + 1]),
            i32::from(s1[o0 + 2]),
        );
        let (b11, g11, r11) = (
            i32::from(s1[o0 + 4]),
            i32::from(s1[o0 + 5]),
            i32::from(s1[o0 + 6]),
        );
        y0[x0] = luma(r00, g00, b00);
        y0[x0 + 1] = luma(r01, g01, b01);
        y1[x0] = luma(r10, g10, b10);
        y1[x0 + 1] = luma(r11, g11, b11);
        let (u, v) = chroma(
            (r00 + r01 + r10 + r11) / 4,
            (g00 + g01 + g10 + g11) / 4,
            (b00 + b01 + b10 + b11) / 4,
        );
        uvr[x0] = u;
        uvr[x0 + 1] = v;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn convert_pair_avx2(
    s0: &[u8],
    s1: &[u8],
    y0: &mut [u8],
    y1: &mut [u8],
    uvr: &mut [u8],
    w: usize,
) {
    use std::arch::x86_64::*;

    let mask_00ff = _mm256_set1_epi32(0x00ff_00ff);
    let mask_ff = _mm256_set1_epi32(0x0000_00ff);
    let mask_ffff = _mm256_set1_epi32(0x0000_ffff);
    // Packed 16-bit weights for `_mm256_madd_epi16`: (B=16, R=47) and (G=157, 0).
    let c_ybr = _mm256_set1_epi32((47 << 16) | 16);
    let c_yg = _mm256_set1_epi32(157);
    let c_128 = _mm256_set1_epi32(128);
    let c_16 = _mm256_set1_epi32(16);
    let c_235 = _mm256_set1_epi32(235);
    let zero256 = _mm256_setzero_si256();

    let c_ur = _mm_set1_epi32(-26);
    let c_ug = _mm_set1_epi32(-87);
    let c_ub = _mm_set1_epi32(112);
    let c_vr = _mm_set1_epi32(112);
    let c_vg = _mm_set1_epi32(-102);
    let c_vb = _mm_set1_epi32(-10);
    let c128_128 = _mm_set1_epi32(128);
    let c16_128 = _mm_set1_epi32(16);
    let c240_128 = _mm_set1_epi32(240);
    let zero128 = _mm_setzero_si128();

    let mut x = 0usize;
    while x + 8 <= w {
        // SAFETY: x + 8 <= w guarantees 32 bytes in s0/s1 and 8 bytes in y0/y1/uvr.
        unsafe {
            let p0 = _mm256_loadu_si256(s0.as_ptr().add(x * 4).cast());
            let p1 = _mm256_loadu_si256(s1.as_ptr().add(x * 4).cast());

            // In little-endian BGRA, masking with 0x00ff_00ff yields 16-bit (B, R) pairs.
            let br0 = _mm256_and_si256(p0, mask_00ff);
            let g0 = _mm256_and_si256(_mm256_srli_epi32(p0, 8), mask_ff);

            let br1 = _mm256_and_si256(p1, mask_00ff);
            let g1 = _mm256_and_si256(_mm256_srli_epi32(p1, 8), mask_ff);

            // Luma via vpmaddwd: (16*B + 47*R) + (157*G) + 128.
            let l0 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_madd_epi16(br0, c_ybr),
                            _mm256_madd_epi16(g0, c_yg),
                        ),
                        c_128,
                    ),
                    8,
                ),
                c_16,
            );
            let l0 = _mm256_min_epi32(_mm256_max_epi32(l0, c_16), c_235);

            let l1 = _mm256_add_epi32(
                _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_madd_epi16(br1, c_ybr),
                            _mm256_madd_epi16(g1, c_yg),
                        ),
                        c_128,
                    ),
                    8,
                ),
                c_16,
            );
            let l1 = _mm256_min_epi32(_mm256_max_epi32(l1, c_16), c_235);

            // Pack 8 i32 luma values from each row to 8 u8 bytes.
            let p16_0 = _mm256_permute4x64_epi64(_mm256_packus_epi32(l0, zero256), 0b11_01_10_00);
            let p8_0 = _mm_packus_epi16(_mm256_castsi256_si128(p16_0), zero128);
            std::ptr::write_unaligned(
                y0.as_mut_ptr().add(x).cast::<i64>(),
                _mm_cvtsi128_si64(p8_0),
            );

            let p16_1 = _mm256_permute4x64_epi64(_mm256_packus_epi32(l1, zero256), 0b11_01_10_00);
            let p8_1 = _mm_packus_epi16(_mm256_castsi256_si128(p16_1), zero128);
            std::ptr::write_unaligned(
                y1.as_mut_ptr().add(x).cast::<i64>(),
                _mm_cvtsi128_si64(p8_1),
            );

            // 2x2 chroma average for 4 blocks: sum vertical pairs in 16-bit (max 510),
            // then sum adjacent pixels horizontally (max 1020) and shift >> 2.
            let brs = _mm256_add_epi16(br0, br1);
            let gs = _mm256_add_epi32(g0, g1);

            let bs = _mm256_and_si256(brs, mask_ffff);
            let rs = _mm256_srli_epi32(brs, 16);

            let rh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(rs, rs), 0b11_01_10_00);
            let gh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(gs, gs), 0b11_01_10_00);
            let bh = _mm256_permute4x64_epi64(_mm256_hadd_epi32(bs, bs), 0b11_01_10_00);

            let ra = _mm_srli_epi32(_mm256_castsi256_si128(rh), 2);
            let ga = _mm_srli_epi32(_mm256_castsi256_si128(gh), 2);
            let ba = _mm_srli_epi32(_mm256_castsi256_si128(bh), 2);

            let u = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(c_ur, ra), _mm_mullo_epi32(c_ug, ga)),
                        _mm_add_epi32(_mm_mullo_epi32(c_ub, ba), c128_128),
                    ),
                    8,
                ),
                c128_128,
            );
            let u = _mm_min_epi32(_mm_max_epi32(u, c16_128), c240_128);

            let v = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(c_vr, ra), _mm_mullo_epi32(c_vg, ga)),
                        _mm_add_epi32(_mm_mullo_epi32(c_vb, ba), c128_128),
                    ),
                    8,
                ),
                c128_128,
            );
            let v = _mm_min_epi32(_mm_max_epi32(v, c16_128), c240_128);

            // Interleave [u0, v0, u1, v1, u2, v2, u3, v3] -> 8 u8 bytes.
            let uv_lo = _mm_unpacklo_epi32(u, v);
            let uv_hi = _mm_unpackhi_epi32(u, v);
            let uv16 = _mm_packus_epi32(uv_lo, uv_hi);
            let uv8 = _mm_packus_epi16(uv16, zero128);
            std::ptr::write_unaligned(
                uvr.as_mut_ptr().add(x).cast::<i64>(),
                _mm_cvtsi128_si64(uv8),
            );
        }
        x += 8;
    }
    if x < w {
        convert_pair_scalar(s0, s1, y0, y1, uvr, x, w);
    }
}

/// BT.709 video range, in fixed point (×256).
fn luma(r: i32, g: i32, b: i32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8
}

fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    (u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.repeat((w * h) as usize)
    }

    #[test]
    fn black_white_and_grey_land_on_the_video_range() {
        let black = bgra_to_nv12(&solid(4, 4, [0, 0, 0, 255]), 4, 4, 16, 4, 4);
        assert!(black.y.iter().all(|&y| y == 16));
        assert!(black.uv.iter().all(|&c| c == 128));
        let white = bgra_to_nv12(&solid(4, 4, [255; 4]), 4, 4, 16, 4, 4);
        assert!(white.y.iter().all(|&y| y == 235));
        assert!(white.uv.iter().all(|&c| (127..=129).contains(&c)));
    }

    #[test]
    fn colours_go_the_right_way() {
        // Pure blue: low luma, high U; pure red: high V.
        let blue = bgra_to_nv12(&solid(2, 2, [255, 0, 0, 255]), 2, 2, 8, 2, 2);
        assert!(blue.y[0] < 40 && blue.uv[0] > 200 && blue.uv[1] < 128);
        let red = bgra_to_nv12(&solid(2, 2, [0, 0, 255, 255]), 2, 2, 8, 2, 2);
        assert!(red.uv[1] > 200);
    }

    #[test]
    fn scales_to_the_stream_size_with_padded_rows() {
        // A 6×4 source whose rows are padded to 32 bytes, down to 2×2.
        let mut src = vec![0u8; 32 * 4];
        for y in 0..4 {
            for x in 0..6 {
                let v = if x < 3 { 0 } else { 255 };
                src[y * 32 + x * 4..y * 32 + x * 4 + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let f = bgra_to_nv12(&src, 6, 4, 32, 2, 2);
        assert_eq!((f.width, f.height, f.y.len(), f.uv.len()), (2, 2, 4, 2));
        assert_eq!(f.y[0], 16);
        assert_eq!(f.y[1], 235);
    }

    #[test]
    fn a_one_pixel_line_survives_shrinking_instead_of_vanishing() {
        // 2560 wide to 1920 (4:3): picking pixels drops every fourth column, so a thin
        // vertical line there disappeared; averaging keeps it as a lighter line.
        let (sw, sh, dw, dh) = (2560usize, 4usize, 1920u32, 4u32);
        let mut src = solid(sw as u32, sh as u32, [0, 0, 0, 255]);
        for line_x in [3usize, 7, 11] {
            for y in 0..sh {
                src[(y * sw + line_x) * 4..(y * sw + line_x) * 4 + 3].copy_from_slice(&[255; 3]);
            }
        }
        let f = bgra_to_nv12(&src, sw as u32, sh as u32, sw * 4, dw, dh);
        for line_x in [3usize, 7, 11] {
            let around = (line_x * 3 / 4).saturating_sub(1)..=(line_x * 3 / 4 + 1);
            let brightest = around.map(|x| f.y[x]).max().unwrap();
            assert!(brightest > 100, "line at {line_x}: {brightest}");
        }
    }

    #[test]
    fn averaging_keeps_the_overall_brightness() {
        // A fine checkerboard shrunk 3:2 is a flat mid grey, not stripes.
        let (sw, sh) = (30usize, 30usize);
        let mut src = vec![0u8; sw * sh * 4];
        for y in 0..sh {
            for x in 0..sw {
                let v = if (x + y) % 2 == 0 { 255 } else { 0 };
                src[(y * sw + x) * 4..(y * sw + x) * 4 + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let f = bgra_to_nv12(&src, sw as u32, sh as u32, sw * 4, 20, 20);
        let mid = luma(128, 128, 128);
        assert!(
            f.y.iter().all(|&y| y.abs_diff(mid) <= 24),
            "{:?}",
            &f.y[..20]
        );
        for (src, dst) in [(2560, 1920), (3840, 1920), (1366, 1280), (7, 3)] {
            let ft = FlatTaps::build(src, dst);
            for &(_, start, len) in &ft.spans {
                assert_eq!(ft.weights[start..start + len].iter().sum::<u32>(), ONE);
            }
        }
    }

    #[test]
    fn odd_sizes_round_down_to_even() {
        let f = bgra_to_nv12(&solid(5, 5, [0, 0, 0, 255]), 5, 5, 20, 5, 3);
        assert_eq!((f.width, f.height), (4, 2));
    }

    #[test]
    fn same_size_fast_path_and_buffer_reuse_match_scalar() {
        // Width 22 exercises two 8-pixel AVX2 chunks plus a 6-pixel scalar tail,
        // with row padding larger than width * 4.
        let (w, h, stride) = (22usize, 6usize, 104usize);
        let mut src = vec![0u8; h * stride];
        let mut s = 0x1234_5678_9abc_def0u64;
        for y in 0..h {
            for x in 0..(w * 4) {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
                src[y * stride + x] = (s >> 32) as u8;
            }
        }

        // Reference scalar output via `convert_pair_scalar`.
        let mut ref_y = vec![0u8; w * h];
        let mut ref_uv = vec![0u8; w * (h / 2)];
        for cy in 0..(h / 2) {
            let y0_idx = cy * 2;
            let (s0, s1) = (
                &src[y0_idx * stride..y0_idx * stride + w * 4],
                &src[(y0_idx + 1) * stride..(y0_idx + 1) * stride + w * 4],
            );
            let (y_rows, _) = ref_y[y0_idx * w..].split_at_mut(w * 2);
            let (y0, y1) = y_rows.split_at_mut(w);
            let uvr = &mut ref_uv[cy * w..(cy + 1) * w];
            convert_pair_scalar(s0, s1, y0, y1, uvr, 0, w);
        }

        let fresh = bgra_to_nv12(&src, w as u32, h as u32, stride, w as u32, h as u32);
        assert_eq!(fresh.y, ref_y);
        assert_eq!(fresh.uv, ref_uv);

        // Reuse an existing frame buffer without reallocating when dimensions match.
        let mut reused = CpuFrame {
            width: 0,
            height: 0,
            y: vec![0xaa; w * h],
            uv: vec![0x55; w * (h / 2)],
        };
        let y_ptr = reused.y.as_ptr();
        let uv_ptr = reused.uv.as_ptr();
        bgra_to_nv12_into(
            &src,
            w as u32,
            h as u32,
            stride,
            w as u32,
            h as u32,
            &mut reused,
        );
        assert_eq!(reused.y.as_ptr(), y_ptr);
        assert_eq!(reused.uv.as_ptr(), uv_ptr);
        assert_eq!(reused.y, ref_y);
        assert_eq!(reused.uv, ref_uv);

        // Planar I420 fast path must match NV12 bit-for-bit without reallocating buffers.
        let mut y_i420 = vec![0u8; w * h];
        let mut u_i420 = vec![0u8; (w / 2) * (h / 2)];
        let mut v_i420 = vec![0u8; (w / 2) * (h / 2)];
        let (yp, up, vp) = (y_i420.as_ptr(), u_i420.as_ptr(), v_i420.as_ptr());
        bgra_to_i420_into(
            &src,
            w as u32,
            h as u32,
            stride,
            w as u32,
            h as u32,
            &mut y_i420,
            &mut u_i420,
            &mut v_i420,
        );
        assert_eq!((y_i420.as_ptr(), u_i420.as_ptr(), v_i420.as_ptr()), (yp, up, vp));
        assert_eq!(y_i420, ref_y);
        let expected_u: Vec<u8> = ref_uv.iter().step_by(2).copied().collect();
        let expected_v: Vec<u8> = ref_uv.iter().skip(1).step_by(2).copied().collect();
        assert_eq!(u_i420, expected_u);
        assert_eq!(v_i420, expected_v);
    }

    #[test]
    fn dirty_rows_handles_overflow_stride_and_empty_odd_range() {
        let mut y = vec![0x55u8; 4];
        let mut u = vec![0x66u8; 1];
        let mut v = vec![0x77u8; 1];
        let src = vec![0xffu8; 16];
        // Overflowing stride must return false instead of panicking.
        assert!(!bgra_to_i420_rows_into(
            &src,
            2,
            2,
            usize::MAX,
            0,
            2,
            &mut y,
            &mut u,
            &mut v,
        ));
        // Empty odd range `[1, 1)` must succeed without modifying destination buffers.
        assert!(bgra_to_i420_rows_into(
            &src,
            2,
            2,
            8,
            1,
            1,
            &mut y,
            &mut u,
            &mut v,
        ));
        assert_eq!(y, vec![0x55u8; 4]);
        assert_eq!(u, vec![0x66u8; 1]);
        assert_eq!(v, vec![0x77u8; 1]);
    }
}
