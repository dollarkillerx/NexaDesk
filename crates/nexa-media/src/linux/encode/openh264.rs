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

use crate::{
    CapturedFrame, CpuFrame, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig,
    FrameId, MediaError, NativeImage, Recovery, Result,
    frame::BgraFrame,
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
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
}

fn thread_count_for(width: u32, height: u32) -> u16 {
    let max_threads = if u64::from(width) * u64::from(height) > 1920 * 1080 {
        8
    } else {
        4
    };
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, max_threads) as u16)
        .unwrap_or(2)
}

/// Chooses an explicit non-zero OpenH264 QP range based on bitrate density.
///
/// Crucial: `openh264`'s `EncoderConfig::new()` defaults to `QpRange::new(0, 51)`.
/// Inside OpenH264 C++ (`encoder_ext.cpp`), `iMinQp <= 0` with `SCREEN_CONTENT_REAL_TIME`
/// silently overrides the range to `[MIN_SCREEN_QP=26, MAX_SCREEN_QP=35]`, and the first
/// IDR starts at QP 28 — leaving static desktop text severely blurred even on 20 Mbit/s links.
/// Passing an explicit `min_qp >= 12` (`GOM_MIN_QP_MODE`) bypasses that clamp and caps the
/// first IDR QP at `max_qp` so text and thin UI strokes stay razor-sharp.
pub(crate) fn qp_bounds_for(bitrate_bps: u32, width: u32, height: u32) -> (u8, u8) {
    let mp = (f64::from(width.max(16)) * f64::from(height.max(16))) / 1_000_000.0;
    let mbps_per_mp = (f64::from(bitrate_bps) / 1_000_000.0) / mp;
    if mbps_per_mp >= 3.0 {
        (12, 20)
    } else if mbps_per_mp >= 1.8 {
        (12, 24)
    } else if mbps_per_mp >= 1.0 {
        (14, 29)
    } else {
        (16, 36)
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
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let profile = sw_profile();
        let max_edge = profile.max_edge.min(OPENH264_HARD_MAX_EDGE);
        let mut width = (config.width.min(max_edge) & !1).max(16);
        let mut height = (config.height.min(max_edge) & !1).max(16);
        if width.min(height) > OPENH264_HARD_MAX_MINOR {
            if width <= height {
                width = OPENH264_HARD_MAX_MINOR;
            } else {
                height = OPENH264_HARD_MAX_MINOR;
            }
        }
        let fps = config.fps.clamp(1, profile.max_fps.max(1));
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
            y_buf: vec![16; y_len],
            u_buf: vec![128; uv_len],
            v_buf: vec![128; uv_len],
        })
    }

    fn fill_i420_from_bgra(&mut self, src: &BgraFrame) -> Result<()> {
        let sw = src.width as usize;
        let sh = src.height as usize;
        let stride = src.stride as usize;
        if sw == 0 || sh == 0 || stride < sw * 4 || src.data.len() < sh.saturating_mul(stride) {
            return Err(MediaError::Other("invalid BGRA frame geometry".into()));
        }

        // Convert BGRA directly into planar I420 (single-pass AVX2 on 1:1 frames,
        // area-averaging downscale when `sw != dw || sh != dh` so 1 px text strokes stay crisp).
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
        if let Some(new_bps) = self.pending_bitrate_bps.take() {
            // Reinitialize encoder only on meaningful bitrate shifts (>= 25%).
            if (i64::from(new_bps) - i64::from(self.bitrate_bps)).abs() * 4
                >= i64::from(self.bitrate_bps)
                && let Ok(rebuilt) = build_inner(
                    self.width,
                    self.height,
                    self.effective_fps,
                    new_bps,
                    self.max_bitrate_bps,
                )
            {
                self.inner = rebuilt;
                self.bitrate_bps = new_bps;
                self.force_idr = true;
            }
        }

        match &frame.image {
            NativeImage::Bgra(bgra) => self.fill_i420_from_bgra(bgra)?,
            NativeImage::Gpu(gpu) => {
                let bgra = gpu.readback_bgra()?;
                self.fill_i420_from_bgra(&bgra)?;
            }
            NativeImage::Cpu(cpu) => self.fill_i420_from_cpu_nv12(cpu)?,
        }

        if opts.force_key || self.force_idr {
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
        self.pending_bitrate_bps = Some(bps.clamp(200_000, self.max_bitrate_bps));
        Ok(())
    }

    fn set_fps(&mut self, fps: u32) {
        let clamped = fps.clamp(1, self.fps.max(1));
        if clamped != self.effective_fps {
            self.effective_fps = clamped;
            // Re-apply bitrate at the new effective frame rate when the shift is substantial
            // so OpenH264 CBR allocates full bits-per-frame at the throttled FPS.
            self.pending_bitrate_bps = Some(self.bitrate_bps);
        }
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
    let mk = |bytes: &[u8], generation: u64| CapturedFrame {
        image: NativeImage::Bgra(std::sync::Arc::new(BgraFrame::from_vec(
            w,
            h,
            w * 4,
            generation,
            bytes.to_vec(),
        ))),
        captured_at: Instant::now(),
        dirty: Vec::new(),
    };
    let fa = mk(frame_a, 1);
    let fb = mk(frame_b, 2);
    let mut out = Vec::with_capacity(256 * 1024);

    // 1 warmup IDR (initializes OpenH264 thread pool and internal buffers).
    enc.encode(&fa, 0, EncodeOpts { force_key: true }, &mut out).ok()?;
    if out.is_empty() {
        return None;
    }

    // 2 timed P-frames with shifted UI motion.
    let mut p_ms = [0.0f64; 2];
    for (i, f) in [&fb, &fa].iter().enumerate() {
        let t0 = Instant::now();
        enc.encode(f, (i + 1) as u32, EncodeOpts { force_key: false }, &mut out)
            .ok()?;
        p_ms[i] = t0.elapsed().as_secs_f64() * 1000.0;
    }
    let median_p_ms = p_ms[0].min(p_ms[1]) * 0.5 + p_ms[0].max(p_ms[1]) * 0.5;

    // 1 timed IDR.
    let t0 = Instant::now();
    enc.encode(&fb, 3, EncodeOpts { force_key: true }, &mut out).ok()?;
    let idr_ms = t0.elapsed().as_secs_f64() * 1000.0;

    Some(RungTiming { idr_ms, median_p_ms })
}

/// Returns the probed Linux OpenH264 [`SwEncodeProfile`], running the bottom-up
/// micro-benchmark once on demand (lazily skipped on hosts that use NVENC or VA-API).
pub fn sw_profile() -> SwEncodeProfile {
    probe_coordinator().get_or_probe_sync(|| run_bottom_up_probe(bench_rung_openh264))
}

/// Triggers an asynchronous re-probe at most once if the initial startup probe landed
/// on Tier C/D and sustained idle headroom is later observed.
pub fn maybe_reprobe_async() -> bool {
    probe_coordinator().maybe_reprobe_async(|| run_bottom_up_probe(bench_rung_openh264))
}

/// Real bottom-up OpenH264 capability probe driven by [`sw_profile()`].
pub fn probe_caps() -> Caps {
    let profile = sw_profile();
    let mut encode = Vec::new();
    // If at least one rung passed (or an explicit override was set), advertise H.264 4:2:0
    // using `max_edge x max_edge` on the wire while host `Builder::build` enforces `max_pixels`.
    if !profile.probed_rungs.is_empty() || profile.override_applied.is_some() {
        let max_edge = profile.max_edge.min(OPENH264_HARD_MAX_EDGE);
        encode.push(CodecCap {
            codec: Codec::H264 as i32,
            chroma: Chroma::Yuv420 as i32,
            max_w: max_edge,
            max_h: max_edge,
        });
    }
    let ltr = !encode.is_empty();
    Caps {
        encode,
        decode: Vec::new(),
        rfi: false,
        ltr,
        max_fps: profile.max_fps,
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
                1,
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
        assert_eq!(caps.encode[0].max_h, profile.max_edge.min(OPENH264_HARD_MAX_EDGE));
        assert!(caps.ltr);
        assert_eq!(caps.max_fps, profile.max_fps);
    }

    #[test]
    fn openh264_qp_range_avoids_min_screen_qp_blur_clamp() {
        // High-bitrate desktop links must stay well below OpenH264's MIN_SCREEN_QP (26).
        assert_eq!(qp_bounds_for(8_000_000, 1462, 974), (12, 20));
        assert_eq!(qp_bounds_for(4_500_000, 1920, 1080), (12, 24));
        assert_eq!(qp_bounds_for(1_000_000, 1920, 1080), (16, 36));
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
        let src = BgraFrame::from_vec(sw, sh, sw * 4, 1, bgra);
        enc.fill_i420_from_bgra(&src).expect("fill");
        let row_max = *enc.y_buf[..dw as usize].iter().max().unwrap();
        assert!(
            row_max > 60,
            "1 px stroke vanished during downscale (row_max={row_max})"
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
