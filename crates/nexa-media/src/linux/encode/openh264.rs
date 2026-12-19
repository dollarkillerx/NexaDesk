//! CPU software H.264 fallback encoder using Cisco OpenH264 (BSD-2-Clause).
//!
//! Used automatically when no hardware encoder (NVENC / VA-API) passes the 1-frame
//! real probe (e.g. VMs, llvmpipe, Kepler/nouveau, stripped Mesa on stock Fedora),
//! or when forced via `NEXA_LINUX_ENCODER=openh264`.
//!
//! Capabilities (resolution, frame rate, bitrate ceiling) are determined dynamically
//! via [`crate::sw_probe`] benchmarking the real `fill_i420_from_bgra` + OpenH264
//! encode path, paired with `nexa-web`'s static 4:4:4 idle refiner for crisp text.

use std::{
    sync::OnceLock,
    time::Instant,
};

use nexa_wire::control::{Caps, Chroma, Codec, CodecCap};
use openh264::{
    OpenH264API, Timestamp,
    encoder::{
        BitRate, Complexity, Encoder as O264Encoder, EncoderConfig as O264Config, FrameRate,
        FrameType, Profile, QpRange, RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
    },
    formats::YUVSlices,
};
use openh264_sys2::{
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_FRAME_RATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo,
    SPATIAL_LAYER_0, SPATIAL_LAYER_ALL,
};

use crate::{
    CapturedFrame, CpuFrame, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig,
    FrameId, MediaError, NativeImage, Rect, Recovery, Result,
    frame::{BgraFrame, next_content_epoch},
    sw_probe::{RungTiming, SwEncodeProfile, SwProbeCoordinator, run_bottom_up_probe},
};

/// Conservative fallback dimensions used before a probe completes or as safe lower bounds.
pub const OPENH264_MAX_WIDTH: u32 = 1920;
pub const OPENH264_MAX_HEIGHT: u32 = 1080;
pub const OPENH264_MAX_FPS: u32 = 30;
/// Hard dimension limit enforced by the `openh264` crate's `Encoder::reinit` (Level 5.2).
const OPENH264_HARD_MAX_EDGE: u32 = 3840;
const OPENH264_HARD_MAX_MINOR: u32 = 2160;

pub struct OpenH264Encoder {
    inner: O264Encoder,
    width: u32,
    height: u32,
    fps: u32,
    effective_fps: u32,
    bitrate_bps: u32,
    max_bitrate_bps: u32,
    pending_bitrate_bps: Option<u32>,
    force_idr: bool,
    recovery_pending: bool,
    last_acked: Option<FrameId>,
    started_at: Instant,
    last_ts_ms: Option<u64>,
    initialized: bool,
    pending_fps: Option<u32>,
    /// True once `y_buf`/`u_buf`/`v_buf` holds a valid 1:1 `Bgra` conversion for this size.
    i420_valid: bool,
    /// Last converted 1:1 BGRA/GPU `content_epoch` (allows zero-cost repeat encoding).
    last_bgra_epoch: Option<u64>,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
}

/// OpenH264's internal `MAX_THREADS_NUM` is 4; requesting more creates no extra slices.
fn thread_count_for(_width: u32, _height: u32) -> u16 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4) as u16)
        .unwrap_or(2)
}

/// Chooses an explicit non-zero OpenH264 QP range.
///
/// Crucial: `openh264`'s `EncoderConfig::new()` defaults to `QpRange::new(0, 51)`.
/// Inside OpenH264 C++ (`encoder_ext.cpp`), `iMinQp <= 0` with `SCREEN_CONTENT_REAL_TIME`
/// silently overrides the range to `[MIN_SCREEN_QP=26, MAX_SCREEN_QP=35]`, leaving static
/// desktop text blurred even on fast links. Passing an explicit `min_qp >= 12` bypasses
/// that clamp so low-motion and 100 ms `IDLE_REFRESH` frames sharpen down to QP 12–18,
/// while keeping `max_qp` wide (`34–36`) lets OpenH264 rate control keep sudden large
/// click-triggered redraws and IDRs compact instead of exploding to 400 KB–2 MB.
pub(crate) fn qp_bounds_for(bitrate_bps: u32, width: u32, height: u32) -> (u8, u8) {
    let mp = (f64::from(width.max(16)) * f64::from(height.max(16))) / 1_000_000.0;
    let mbps_per_mp = (f64::from(bitrate_bps) / 1_000_000.0) / mp;
    // Keep `max_qp` at 36 across all starting bitrates so a later deep congestion cut
    // via in-place `SetOption` does not overshoot a slow link with frame-skipping off.
    if mbps_per_mp >= 1.0 {
        (12, 36)
    } else {
        (14, 36)
    }
}

/// Maximum slice byte size used to unlock OpenH264's multi-threaded partition mode.
///
/// The `openh264` crate hardcodes `SM_SINGLE_SLICE` when `max_slice_len` is unset, which
/// causes OpenH264 C++ to run single-threaded even when `num_threads(N)` is configured.
/// Setting a generous slice size limit (`256 KiB`) switches OpenH264 into
/// `SM_SIZELIMITED_SLICE` + `THREAD_FULLY_FIRE_MODE`, partitioning the frame horizontally
/// across all `threads` workers with minimal NAL overhead.
const MULTI_THREAD_SLICE_BYTES: u32 = 256 * 1024;

fn build_inner(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    max_bitrate_bps: u32,
) -> Result<O264Encoder> {
    let threads = thread_count_for(width, height);
    let max_bps = max_bitrate_bps.max(200_000);
    let target_bps = bitrate_bps.clamp(200_000, max_bps);
    let (min_qp, max_qp) = qp_bounds_for(target_bps, width, height);
    let qp = QpRange::new(min_qp, max_qp);
    let mut cfg = O264Config::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Quality)
        .bitrate(BitRate::from_bps(target_bps))
        .max_frame_rate(FrameRate::from_hz(fps.clamp(1, 120) as f32))
        .qp(qp)
        .skip_frames(false)
        .adaptive_quantization(false)
        .background_detection(false)
        .long_term_reference(true)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .profile(Profile::Baseline)
        .complexity(Complexity::Low)
        .vui(VuiConfig::bt709())
        .num_threads(threads)
        .debug(false);
    if threads > 1 && width >= 640 && height >= 360 {
        cfg = cfg.max_slice_len(MULTI_THREAD_SLICE_BYTES);
    }

    O264Encoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| MediaError::Other(format!("OpenH264 init: {e}")))
}

impl OpenH264Encoder {
    /// Creates an encoder bounded by the probed [`sw_profile()`].
    ///
    /// Rejects dimensions outside the realizable OpenH264 bounds instead of silently
    /// cropping or distorting aspect ratio, so the caller negotiates matching capture and
    /// input geometry before building the pipeline.
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let profile = sw_profile();
        let max_edge = profile.max_edge.min(OPENH264_HARD_MAX_EDGE);
        if config.width > max_edge
            || config.height > max_edge
            || config.width.min(config.height) > OPENH264_HARD_MAX_MINOR
        {
            return Err(MediaError::NeedsRebuild(format!(
                "OpenH264 dimensions {}x{} exceed realizable limit (max_edge={max_edge}, max_minor={OPENH264_HARD_MAX_MINOR})",
                config.width, config.height
            )));
        }
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = config.fps.clamp(1, profile.fps_for(width, height, 0));
        Self::new_with_limits(
            EncoderConfig {
                width,
                height,
                fps,
                ..config
            },
            profile.max_bitrate_bps,
        )
    }

    /// Creates an encoder at exact `(config.width, config.height)` without querying
    /// `sw_profile()` (used internally by the bottom-up capability probe).
    fn new_with_limits(config: EncoderConfig, max_bitrate_bps: u32) -> Result<Self> {
        if config.codec != Codec::H264 || config.chroma != Chroma::Yuv420 {
            return Err(MediaError::Unsupported(
                "OpenH264 software fallback supports H.264 4:2:0 only",
            ));
        }
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = config.fps.clamp(1, 120);
        let max_bps = max_bitrate_bps.max(200_000);
        let bitrate_bps = config.bitrate_bps.clamp(200_000, max_bps);

        let inner = build_inner(width, height, fps, bitrate_bps, max_bps)?;
        let y_len = (width as usize) * (height as usize);
        let uv_len = (width as usize / 2) * (height as usize / 2);

        Ok(Self {
            inner,
            width,
            height,
            fps,
            effective_fps: fps,
            bitrate_bps,
            max_bitrate_bps: max_bps,
            pending_bitrate_bps: None,
            force_idr: true,
            recovery_pending: false,
            last_acked: None,
            started_at: Instant::now(),
            last_ts_ms: None,
            initialized: false,
            pending_fps: None,
            i420_valid: false,
            last_bgra_epoch: None,
            y_buf: vec![16; y_len],
            u_buf: vec![128; uv_len],
            v_buf: vec![128; uv_len],
        })
    }

    /// Applies updated bitrate / frame rate to an already-initialized OpenH264 instance
    /// in place via `SetOption` without reinitializing or forcing a disruptive IDR.
    /// Falls back to reinitializing if `SetOption` rejects an update, returning any error
    /// and preserving pending values so failures are never silently dropped.
    fn apply_dynamic_params(&mut self, new_bps: Option<u32>, new_fps: Option<u32>) -> Result<()> {
        if !self.initialized {
            let target_bps = new_bps.unwrap_or(self.bitrate_bps);
            let target_fps = new_fps.unwrap_or(self.effective_fps);
            match build_inner(
                self.width,
                self.height,
                target_fps,
                target_bps,
                self.max_bitrate_bps,
            ) {
                Ok(rebuilt) => {
                    self.inner = rebuilt;
                    self.bitrate_bps = target_bps;
                    self.effective_fps = target_fps;
                    return Ok(());
                }
                Err(e) => {
                    self.pending_bitrate_bps = new_bps;
                    self.pending_fps = new_fps;
                    return Err(e);
                }
            }
        }

        let mut need_rebuild = false;
        // SAFETY: `self.initialized` is true, so `self.inner`'s underlying `ISVCEncoder`
        // has completed `InitializeExt`; option IDs and `SBitrateInfo` come directly from
        // `openh264-sys2`.
        unsafe {
            let raw = self.inner.raw_api();
            if let Some(fps) = new_fps {
                let mut f = fps.clamp(1, 120) as f32;
                if raw.set_option(
                    ENCODER_OPTION_FRAME_RATE,
                    (&mut f as *mut f32).cast(),
                ) == 0
                {
                    self.effective_fps = fps.clamp(1, 120);
                } else {
                    need_rebuild = true;
                }
            }
            if let Some(bps) = new_bps {
                let clamped = bps.clamp(200_000, self.max_bitrate_bps).min(i32::MAX as u32) as i32;
                // OpenH264 enforces `target_bitrate <= max_bitrate` on every `SetOption` call:
                // raise `MAX_BITRATE` first when stepping up, and lower `BITRATE` first when
                // stepping down, so both directions apply in place without triggering a rebuild.
                let order = if clamped as u32 >= self.bitrate_bps {
                    [ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_BITRATE]
                } else {
                    [ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE]
                };
                let mut ok = true;
                for option in order {
                    for layer in [SPATIAL_LAYER_0, SPATIAL_LAYER_ALL] {
                        let mut info = SBitrateInfo {
                            iLayer: layer,
                            iBitrate: clamped,
                        };
                        if raw.set_option(
                            option,
                            (&mut info as *mut SBitrateInfo).cast(),
                        ) != 0
                        {
                            ok = false;
                        }
                    }
                }
                if ok {
                    self.bitrate_bps = clamped as u32;
                } else {
                    need_rebuild = true;
                }
            }
        }

        if need_rebuild {
            let target_bps = new_bps.unwrap_or(self.bitrate_bps);
            let target_fps = new_fps.unwrap_or(self.effective_fps);
            match build_inner(
                self.width,
                self.height,
                target_fps,
                target_bps,
                self.max_bitrate_bps,
            ) {
                Ok(rebuilt) => {
                    self.inner = rebuilt;
                    self.bitrate_bps = target_bps;
                    self.effective_fps = target_fps;
                    self.force_idr = true;
                }
                Err(e) => {
                    if let Some(bps) = new_bps
                        && bps != self.bitrate_bps
                    {
                        self.pending_bitrate_bps = Some(bps);
                    }
                    if let Some(fps) = new_fps
                        && fps != self.effective_fps
                    {
                        self.pending_fps = Some(fps);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn fill_i420_from_bgra(
        &mut self,
        src: &BgraFrame,
        dirty: &[Rect],
        force_full: bool,
    ) -> Result<()> {
        let sw = src.width as usize;
        let sh = src.height as usize;
        let stride = src.stride as usize;
        if sw == 0 || sh == 0 || stride < sw * 4 || src.data.len() < sh.saturating_mul(stride) {
            self.i420_valid = false;
            self.last_bgra_epoch = None;
            return Err(MediaError::Other("invalid BGRA frame geometry".into()));
        }

        let is_one_to_one = src.width == self.width && src.height == self.height;

        // 1. Exact same content_epoch on a 1:1 frame (e.g. IDLE_REFRESH repeats):
        //    skip BGRA -> I420 conversion completely and reuse the cached planar buffers.
        if self.i420_valid
            && is_one_to_one
            && src.content_epoch != 0
            && self.last_bgra_epoch == Some(src.content_epoch)
        {
            return Ok(());
        }

        // 2. Contiguous 1:1 frame with bounded damage rectangles: convert only the
        //    even-aligned dirty row bands into the existing planar I420 buffers.
        if self.i420_valid && is_one_to_one && !force_full && !dirty.is_empty() {
            let bands = merge_dirty_row_bands(dirty, self.height);
            let dirty_rows: usize = bands.iter().map(|(y0, y1)| y1 - y0).sum();
            if !bands.is_empty() && dirty_rows * 4 < (self.height as usize) * 3 {
                let mut ok = true;
                for (y0, y1) in bands {
                    if !crate::convert::bgra_to_i420_rows_into(
                        &src.data,
                        self.width,
                        self.height,
                        stride,
                        y0,
                        y1,
                        &mut self.y_buf,
                        &mut self.u_buf,
                        &mut self.v_buf,
                    ) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    self.last_bgra_epoch = (src.content_epoch != 0).then_some(src.content_epoch);
                    return Ok(());
                }
            }
        }

        // 3. Full conversion (single-pass AVX2 on 1:1 frames, area-averaging downscale
        //    when `sw != dw || sh != dh` so 1 px text strokes stay crisp).
        crate::convert::bgra_to_i420_into(
            &src.data,
            src.width,
            src.height,
            stride,
            self.width,
            self.height,
            &mut self.y_buf,
            &mut self.u_buf,
            &mut self.v_buf,
        );
        self.i420_valid = is_one_to_one;
        self.last_bgra_epoch = if is_one_to_one && src.content_epoch != 0 {
            Some(src.content_epoch)
        } else {
            None
        };
        Ok(())
    }

    fn fill_i420_from_cpu_nv12(&mut self, cpu: &CpuFrame) -> Result<()> {
        let sw = cpu.width as usize;
        let sh = cpu.height as usize;
        let dw = self.width as usize;
        let dh = self.height as usize;
        if sw == 0 || sh == 0 || cpu.y.len() < sw * sh || cpu.uv.len() < sw * (sh / 2) {
            return Err(MediaError::Other("invalid CpuFrame NV12 geometry".into()));
        }
        for y in 0..dh {
            let sy = if sh == dh { y } else { (y * sh) / dh };
            let src_row = &cpu.y[sy * sw..(sy + 1) * sw];
            let dst_row = &mut self.y_buf[y * dw..(y + 1) * dw];
            if sw == dw {
                dst_row.copy_from_slice(src_row);
            } else {
                for x in 0..dw {
                    dst_row[x] = src_row[(x * sw) / dw];
                }
            }
        }
        let uv_w = dw / 2;
        let uv_h = dh / 2;
        let src_uv_w = sw / 2;
        let src_uv_h = sh / 2;
        for cy in 0..uv_h {
            let sy = if src_uv_h == uv_h {
                cy
            } else {
                (cy * src_uv_h) / uv_h
            };
            let src_row = &cpu.uv[sy * sw..(sy + 1) * sw];
            let u_row = &mut self.u_buf[cy * uv_w..(cy + 1) * uv_w];
            let v_row = &mut self.v_buf[cy * uv_w..(cy + 1) * uv_w];
            for cx in 0..uv_w {
                let sx = if src_uv_w == uv_w {
                    cx
                } else {
                    (cx * src_uv_w) / uv_w
                };
                u_row[cx] = src_row[sx * 2];
                v_row[cx] = src_row[sx * 2 + 1];
            }
        }
        Ok(())
    }
}

impl Encoder for OpenH264Encoder {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps {
            rfi: false,
            ltr: true,
            dynamic_bitrate: true,
            hardware: false,
        }
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        frame_id: FrameId,
        opts: EncodeOpts,
        out: &mut Vec<u8>,
    ) -> Result<EncodedMeta> {
        let pending_bps = self.pending_bitrate_bps.take();
        let pending_fps = self.pending_fps.take();
        if pending_bps.is_some() || pending_fps.is_some() {
            self.apply_dynamic_params(pending_bps, pending_fps)?;
        }

        let force_key = opts.force_key || self.force_idr;
        match &frame.image {
            NativeImage::Bgra(bgra) => self.fill_i420_from_bgra(bgra, &frame.dirty, force_key)?,
            NativeImage::Gpu(gpu) => {
                // Check content_epoch BEFORE paying for a GPU -> CPU readback on repeat frames.
                let epoch = gpu.content_epoch();
                let same_epoch = self.i420_valid
                    && epoch != 0
                    && self.last_bgra_epoch == Some(epoch)
                    && gpu.width() == self.width
                    && gpu.height() == self.height;
                if !same_epoch {
                    let bgra = gpu.readback_bgra()?;
                    self.fill_i420_from_bgra(&bgra, &frame.dirty, force_key)?;
                }
            }
            NativeImage::Cpu(cpu) => {
                self.i420_valid = false;
                self.last_bgra_epoch = None;
                self.fill_i420_from_cpu_nv12(cpu)?;
            }
        }

        if force_key {
            self.inner.force_intra_frame();
        }

        let w = self.width as usize;
        let h = self.height as usize;
        let slices = YUVSlices::new(
            (&self.y_buf, &self.u_buf, &self.v_buf),
            (w, h),
            (w, w / 2, w / 2),
        );

        // Strictly monotonic encoder submit clock (never feeds `captured_at`, since
        // idle-refresh REPEAT and recovery frames reuse the original capture timestamp).
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        let ts_ms = match self.last_ts_ms {
            Some(prev) => elapsed_ms.max(prev.saturating_add(1)),
            None => elapsed_ms,
        };
        self.last_ts_ms = Some(ts_ms);

        let bs = self
            .inner
            .encode_at(&slices, Timestamp::from_millis(ts_ms))
            .map_err(|e| MediaError::Other(format!("OpenH264 encode: {e}")))?;
        self.initialized = true;

        let is_key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        out.clear();
        bs.write_vec(out);
        if out.is_empty() {
            return Err(MediaError::FrameDropped);
        }

        self.force_idr = false;
        let recovery_point = std::mem::take(&mut self.recovery_pending) || is_key;
        Ok(EncodedMeta {
            frame_id,
            key: is_key,
            recovery_point,
        })
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let clamped = bps.clamp(200_000, self.max_bitrate_bps);
        self.pending_bitrate_bps = (clamped != self.bitrate_bps).then_some(clamped);
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) {
        let clamped = fps.clamp(1, self.fps.max(1));
        self.pending_fps = (clamped != self.effective_fps).then_some(clamped);
    }

    fn invalidate_from(&mut self, _first_lost: FrameId) -> Result<Recovery> {
        self.force_idr = true;
        self.recovery_pending = true;
        Ok(Recovery::Idr)
    }

    fn on_frame_acked(&mut self, frame: FrameId) {
        self.last_acked = Some(frame);
    }

    fn force_idr(&mut self) {
        self.force_idr = true;
    }
}

fn probe_coordinator() -> &'static SwProbeCoordinator {
    static COORD: OnceLock<SwProbeCoordinator> = OnceLock::new();
    COORD.get_or_init(SwProbeCoordinator::new)
}

/// Benchmarks one `(w, h)` rung through the real Linux software path
/// (`fill_i420_from_bgra` + `OpenH264Encoder::encode`).
fn bench_rung_openh264(w: u32, h: u32, frame_a: &[u8], frame_b: &[u8]) -> Option<RungTiming> {
    let cfg = EncoderConfig {
        codec: Codec::H264,
        chroma: Chroma::Yuv420,
        mode: nexa_wire::control::Mode::Office,
        width: w,
        height: h,
        fps: 30,
        bitrate_bps: 12_000_000,
    };
    let mut enc = OpenH264Encoder::new_with_limits(cfg, 35_000_000).ok()?;
    let mk = |bytes: &[u8]| CapturedFrame {
        image: NativeImage::Bgra(std::sync::Arc::new(BgraFrame::from_vec(
            w,
            h,
            w * 4,
            next_content_epoch(),
            bytes.to_vec(),
        ))),
        captured_at: Instant::now(),
        dirty: Vec::new(),
    };
    let fa = mk(frame_a);
    let fb = mk(frame_b);
    let mut out = Vec::with_capacity(256 * 1024);

    // 1 warmup IDR (initializes OpenH264 thread pool and internal buffers).
    enc.encode(&fa, 0, EncodeOpts { force_key: true }, &mut out).ok()?;
    if out.is_empty() {
        return None;
    }

    // 5 timed P-frames with shifted UI motion; take the true median so borderline timings
    // (e.g. ~8.9 ms near the 9.0 ms 60 fps threshold) stay stable across restarts.
    let mut p_ms = [0.0f64; 5];
    for (i, slot) in p_ms.iter_mut().enumerate() {
        let f = if i % 2 == 0 { &fb } else { &fa };
        let t0 = Instant::now();
        enc.encode(f, (i + 1) as u32, EncodeOpts { force_key: false }, &mut out)
            .ok()?;
        *slot = t0.elapsed().as_secs_f64() * 1000.0;
    }
    p_ms.sort_by(f64::total_cmp);
    let median_p_ms = p_ms[2];

    // 1 timed IDR using `fa` (different epoch from `i = 4`'s `fb`) so the timed IDR always
    // measures real BGRA -> I420 conversion + IDR encode rather than hitting the epoch cache.
    let t0 = Instant::now();
    enc.encode(&fa, 6, EncodeOpts { force_key: true }, &mut out).ok()?;
    let idr_ms = t0.elapsed().as_secs_f64() * 1000.0;

    Some(RungTiming { idr_ms, median_p_ms })
}

/// Merges `dirty` rectangles into sorted, non-overlapping, even-aligned `[y0, y1)` row
/// bands clamped to `height & !1`.
pub(crate) fn merge_dirty_row_bands(dirty: &[Rect], height: u32) -> Vec<(usize, usize)> {
    let h = height & !1;
    if h < 2 || dirty.is_empty() {
        return Vec::new();
    }
    let mut bands: Vec<(usize, usize)> = dirty
        .iter()
        .filter(|r| r.w > 0 && r.h > 0 && r.y < h)
        .filter_map(|r| {
            let y0 = (r.y.min(h) & !1) as usize;
            let y1 = (r.y.saturating_add(r.h).saturating_add(1).min(h) & !1) as usize;
            (y1 > y0).then_some((y0, y1))
        })
        .collect();
    if bands.is_empty() {
        return bands;
    }
    bands.sort_unstable_by_key(|b| b.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(bands.len());
    for (y0, y1) in bands {
        if let Some(last) = merged.last_mut()
            && y0 <= last.1
        {
            last.1 = last.1.max(y1);
        } else {
            merged.push((y0, y1));
        }
    }
    merged
}

/// Returns the probed Linux OpenH264 [`SwEncodeProfile`], running the bottom-up
/// micro-benchmark once on demand (lazily skipped on hosts that use NVENC or VA-API).
pub fn sw_profile() -> SwEncodeProfile {
    probe_coordinator().get_or_probe_sync(|| run_bottom_up_probe(bench_rung_openh264))
}

/// Real bottom-up OpenH264 capability probe driven by [`sw_profile()`].
pub fn probe_caps() -> Caps {
    let profile = sw_profile();
    let mut encode = Vec::new();
    // If at least one rung passed (or an explicit override was set), advertise H.264 4:2:0
    // within OpenH264's realizable edge and minor-axis bounds while host `Builder::build`
    // enforces `max_pixels`.
    if !profile.probed_rungs.is_empty() || profile.override_applied.is_some() {
        let max_edge = profile.max_edge.min(OPENH264_HARD_MAX_EDGE);
        let max_h = max_edge.min(OPENH264_HARD_MAX_MINOR);
        encode.push(CodecCap {
            codec: Codec::H264 as i32,
            chroma: Chroma::Yuv420 as i32,
            max_w: max_edge,
            max_h,
        });
    }
    let ltr = !encode.is_empty();
    Caps {
        encode,
        decode: Vec::new(),
        rfi: false,
        ltr,
        max_fps: profile.caps_max_fps(),
        max_streams: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    fn test_frame(w: u32, h: u32, fill: u8) -> CapturedFrame {
        CapturedFrame {
            image: NativeImage::Bgra(Arc::new(BgraFrame::from_vec(
                w,
                h,
                w * 4,
                next_content_epoch(),
                vec![fill; (w * h * 4) as usize],
            ))),
            captured_at: Instant::now(),
            dirty: Vec::new(),
        }
    }

    #[test]
    fn openh264_encodes_bgra_key_and_delta_frames_into_annex_b() {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: 128,
            height: 96,
            fps: 30,
            bitrate_bps: 1_500_000,
        };
        let mut enc = OpenH264Encoder::new(cfg).expect("init openh264");
        assert!(!enc.caps().hardware);
        assert!(enc.caps().ltr);

        let mut out = Vec::new();
        let m0 = enc
            .encode(&test_frame(128, 96, 0x40), 1, EncodeOpts { force_key: true }, &mut out)
            .expect("encode frame 1");
        assert!(m0.key);
        assert!(m0.recovery_point);
        assert!(
            out.starts_with(&[0, 0, 0, 1]) || out.starts_with(&[0, 0, 1]),
            "expected Annex-B start code"
        );

        let m1 = enc
            .encode(&test_frame(128, 96, 0x80), 2, EncodeOpts { force_key: false }, &mut out)
            .expect("encode frame 2");
        assert!(!out.is_empty());
        assert_eq!(m1.frame_id, 2);

        // Loss recovery triggers an IDR recovery point on next frame.
        assert_eq!(enc.invalidate_from(2).unwrap(), Recovery::Idr);
        let m2 = enc
            .encode(&test_frame(128, 96, 0x90), 3, EncodeOpts { force_key: false }, &mut out)
            .expect("encode recovery frame 3");
        assert!(m2.key);
        assert!(m2.recovery_point);
    }

    #[test]
    fn openh264_rejects_hevc_and_yuv444() {
        let hevc = EncoderConfig {
            codec: Codec::Hevc,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: 128,
            height: 96,
            fps: 30,
            bitrate_bps: 1_500_000,
        };
        assert!(matches!(
            OpenH264Encoder::new(hevc),
            Err(MediaError::Unsupported(_))
        ));

        let yuv444 = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv444,
            ..hevc
        };
        assert!(matches!(
            OpenH264Encoder::new(yuv444),
            Err(MediaError::Unsupported(_))
        ));
    }

    #[test]
    fn openh264_probe_caps_matches_probed_sw_profile_with_ltr() {
        let profile = sw_profile();
        eprintln!("linux openh264 sw_profile: {}", profile.summary());
        assert!(profile.probed);
        assert!(!profile.probed_rungs.is_empty());

        let caps = probe_caps();
        assert_eq!(caps.encode.len(), 1);
        assert_eq!(caps.encode[0].codec, Codec::H264 as i32);
        assert_eq!(caps.encode[0].chroma, Chroma::Yuv420 as i32);
        assert_eq!(caps.encode[0].max_w, profile.max_edge.min(OPENH264_HARD_MAX_EDGE));
        assert_eq!(
            caps.encode[0].max_h,
            profile.max_edge.min(OPENH264_HARD_MAX_EDGE).min(OPENH264_HARD_MAX_MINOR)
        );
        // Oversized minor edge (e.g. 2560x2304) must be rejected instead of silently cropped.
        let oversized = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: crate::Mode::Balanced,
            width: 2560,
            height: 2304,
            fps: 30,
            bitrate_bps: 8_000_000,
        };
        assert!(matches!(
            OpenH264Encoder::new(oversized),
            Err(MediaError::NeedsRebuild(_))
        ));
        assert!(caps.ltr);
        assert_eq!(caps.max_fps, profile.caps_max_fps());
    }

    #[test]
    fn openh264_qp_range_avoids_min_screen_qp_blur_clamp() {
        // Explicit min_qp <= 14 bypasses OpenH264's MIN_SCREEN_QP (26) blur clamp while
        // wide max_qp (34-36) lets RC bound large click-redraw / IDR frame sizes.
        assert_eq!(qp_bounds_for(8_000_000, 1462, 974), (12, 36));
        assert_eq!(qp_bounds_for(11_060_000, 2560, 1440), (12, 36));
        assert_eq!(qp_bounds_for(1_000_000, 1920, 1080), (14, 36));
    }

    #[test]
    fn openh264_dynamic_bitrate_and_fps_update_in_place_without_idr() {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: 640,
            height: 360,
            fps: 30,
            bitrate_bps: 4_000_000,
        };
        let mut enc = OpenH264Encoder::new_with_limits(cfg, 20_000_000).expect("init");
        let mut out = Vec::new();
        let m0 = enc
            .encode(&test_frame(640, 360, 0x20), 1, EncodeOpts { force_key: true }, &mut out)
            .expect("idr");
        assert!(m0.key);

        // Large upward bitrate shift (+150%) and FPS change must apply in place with no IDR.
        enc.set_bitrate(10_000_000).unwrap();
        enc.set_fps(20);
        let m1 = enc
            .encode(&test_frame(640, 360, 0x24), 2, EncodeOpts { force_key: false }, &mut out)
            .expect("p-frame after upward bitrate/fps update");
        assert!(!m1.key, "in-place bitrate/fps update must not trigger a disruptive IDR");
        assert_eq!(enc.bitrate_bps, 10_000_000);
        assert_eq!(enc.effective_fps, 20);

        // Superseded pending update while idle (6M then back to current 10M; fps 15 then back to 20)
        // must clear pending so the next frame keeps 10M and 20 fps.
        enc.set_bitrate(6_000_000).unwrap();
        enc.set_bitrate(10_000_000).unwrap();
        enc.set_fps(15);
        enc.set_fps(20);
        let m2 = enc
            .encode(&test_frame(640, 360, 0x28), 3, EncodeOpts { force_key: false }, &mut out)
            .expect("p-frame after superseded pending update");
        assert!(!m2.key);
        assert_eq!(enc.bitrate_bps, 10_000_000);
        assert_eq!(enc.effective_fps, 20);

        // Deep downward bitrate cut (10M -> 1M) and FPS round-trip back to 30 must also stay in place.
        enc.set_bitrate(1_000_000).unwrap();
        enc.set_fps(30);
        let m3 = enc
            .encode(&test_frame(640, 360, 0x2C), 4, EncodeOpts { force_key: false }, &mut out)
            .expect("p-frame after downward bitrate/fps round-trip");
        assert!(!m3.key, "downward bitrate/fps update must not trigger IDR");
        assert_eq!(enc.bitrate_bps, 1_000_000);
        assert_eq!(enc.effective_fps, 30);
    }

    #[test]
    fn openh264_downscale_preserves_one_pixel_stroke() {
        // 192 -> 128 (2:3 ratio, same as 1920 -> 1280): nearest-neighbor drops column 2,
        // whereas area-averaging keeps a visible bright luma stroke.
        let (sw, sh, dw, dh) = (192u32, 64u32, 128u32, 64u32);
        let mut bgra = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh as usize {
            let p = (y * sw as usize + 2) * 4;
            bgra[p..p + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
        let cfg = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: dw,
            height: dh,
            fps: 30,
            bitrate_bps: 2_000_000,
        };
        let mut enc = OpenH264Encoder::new_with_limits(cfg, 12_000_000).expect("init");
        let src = BgraFrame::from_vec(sw, sh, sw * 4, next_content_epoch(), bgra);
        enc.fill_i420_from_bgra(&src, &[], true).expect("fill");
        let row_max = *enc.y_buf[..dw as usize].iter().max().unwrap();
        assert!(
            row_max > 60,
            "1 px stroke vanished during downscale (row_max={row_max})"
        );
    }

    #[test]
    fn merge_dirty_row_bands_aligns_clamps_and_merges() {
        assert!(merge_dirty_row_bands(&[], 1080).is_empty());
        let bands = merge_dirty_row_bands(
            &[
                Rect { x: 0, y: 11, w: 40, h: 5 },    // [10, 16)
                Rect { x: 0, y: 16, w: 40, h: 3 },    // [16, 20) -> merges with [10, 16) -> [10, 20)
                Rect { x: 0, y: 3, w: 10, h: 2 },     // [2, 6)
                Rect { x: 0, y: 1075, w: 10, h: 99 }, // clamped to [1074, 1080)
                Rect { x: 0, y: u32::MAX, w: 10, h: 10 }, // out of bounds -> ignored
            ],
            1080,
        );
        assert_eq!(bands, vec![(2, 6), (10, 20), (1074, 1080)]);
    }

    #[test]
    fn openh264_dirty_rows_match_full_conversion_and_repeat_epoch_skips_conversion() {
        let (w, h) = (128u32, 96u32);
        let cfg = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: w,
            height: h,
            fps: 30,
            bitrate_bps: 2_000_000,
        };
        let mut enc_dirty = OpenH264Encoder::new_with_limits(cfg, 12_000_000).expect("init dirty");
        let mut enc_full = OpenH264Encoder::new_with_limits(cfg, 12_000_000).expect("init full");

        let mut base = vec![0x20u8; (w * h * 4) as usize];
        let f0 = BgraFrame::from_vec(w, h, w * 4, next_content_epoch(), base.clone());
        enc_dirty.fill_i420_from_bgra(&f0, &[], true).unwrap();
        enc_full.fill_i420_from_bgra(&f0, &[], true).unwrap();

        // Mutate rows 21..31 only and feed via dirty rect vs full conversion.
        for y in 21..31usize {
            for x in 0..w as usize {
                let o = (y * w as usize + x) * 4;
                base[o] = 0x10;
                base[o + 1] = 0xd0;
                base[o + 2] = 0xe0;
                base[o + 3] = 0xff;
            }
        }
        let f1 = BgraFrame::from_vec(w, h, w * 4, next_content_epoch(), base);
        let dirty = [Rect { x: 0, y: 21, w, h: 10 }];
        enc_dirty.fill_i420_from_bgra(&f1, &dirty, false).unwrap();
        enc_full.fill_i420_from_bgra(&f1, &[], true).unwrap();
        assert_eq!(enc_dirty.y_buf, enc_full.y_buf);
        assert_eq!(enc_dirty.u_buf, enc_full.u_buf);
        assert_eq!(enc_dirty.v_buf, enc_full.v_buf);

        // Repeat with the exact same content_epoch skips conversion completely (even if
        // we place a sentinel in y_buf to prove the fast path did not overwrite it).
        enc_dirty.y_buf[0] = 0xab;
        enc_dirty.fill_i420_from_bgra(&f1, &[], true).unwrap();
        assert_eq!(
            enc_dirty.y_buf[0], 0xab,
            "identical content_epoch should reuse cached I420 buffers"
        );
    }

    #[test]
    fn openh264_multithreaded_720p_encodes_annex_b_idr_and_p() {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            chroma: Chroma::Yuv420,
            mode: nexa_wire::control::Mode::Office,
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_bps: 8_000_000,
        };
        let mut enc = OpenH264Encoder::new_with_limits(cfg, 20_000_000).expect("init 720p");
        let mut out = Vec::new();
        let m0 = enc
            .encode(&test_frame(1280, 720, 0x30), 1, EncodeOpts { force_key: true }, &mut out)
            .expect("encode 720p idr");
        assert!(m0.key);
        assert!(out.starts_with(&[0, 0, 0, 1]) || out.starts_with(&[0, 0, 1]));

        let m1 = enc
            .encode(&test_frame(1280, 720, 0x60), 2, EncodeOpts { force_key: false }, &mut out)
            .expect("encode 720p p");
        assert_eq!(m1.frame_id, 2);
        assert!(!out.is_empty());
    }
}
