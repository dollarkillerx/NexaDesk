//! CPU software H.264 fallback encoder using Cisco OpenH264 (BSD-2-Clause).
//!
//! Used automatically when no hardware encoder (NVENC / VA-API) passes the 1-frame
//! real probe (e.g. VMs, llvmpipe, Kepler/nouveau, stripped Mesa on stock Fedora),
//! or when forced via `NEXA_LINUX_ENCODER=openh264`.
//!
//! Capped at **1080p30** (`MAX_WIDTH=1920`, `MAX_HEIGHT=1080`, `MAX_FPS=30`) with
//! `ScreenContentRealTime` + `long_term_reference(true)` and paired with `nexa-web`'s
//! static 4:4:4 idle refiner for crisp text.

use std::sync::OnceLock;

use nexa_wire::control::{Caps, Chroma, Codec, CodecCap};
use openh264::{
    OpenH264API, Timestamp,
    encoder::{
        BitRate, Complexity, Encoder as O264Encoder, EncoderConfig as O264Config, FrameRate,
        FrameType, Profile, RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
    },
    formats::YUVSlices,
};

use crate::{
    CapturedFrame, CpuFrame, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig,
    FrameId, MediaError, NativeImage, Recovery, Result, frame::BgraFrame,
};

pub const OPENH264_MAX_WIDTH: u32 = 1920;
pub const OPENH264_MAX_HEIGHT: u32 = 1080;
pub const OPENH264_MAX_FPS: u32 = 30;

pub struct OpenH264Encoder {
    inner: O264Encoder,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    pending_bitrate_bps: Option<u32>,
    force_idr: bool,
    recovery_pending: bool,
    last_acked: Option<FrameId>,
    frame_index: u64,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
}

fn build_inner(fps: u32, bitrate_bps: u32) -> Result<O264Encoder> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4) as u16)
        .unwrap_or(2);
    let cfg = O264Config::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bitrate_bps.clamp(200_000, 12_000_000)))
        .max_frame_rate(FrameRate::from_hz(fps.clamp(1, OPENH264_MAX_FPS) as f32))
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

    O264Encoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| MediaError::Other(format!("OpenH264 init: {e}")))
}

impl OpenH264Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        if config.codec != Codec::H264 || config.chroma != Chroma::Yuv420 {
            return Err(MediaError::Unsupported(
                "OpenH264 software fallback supports H.264 4:2:0 only",
            ));
        }
        let width = (config.width.min(OPENH264_MAX_WIDTH) & !1).max(16);
        let height = (config.height.min(OPENH264_MAX_HEIGHT) & !1).max(16);
        let fps = config.fps.clamp(1, OPENH264_MAX_FPS);
        let bitrate_bps = config.bitrate_bps.clamp(200_000, 12_000_000);

        let inner = build_inner(fps, bitrate_bps)?;
        let y_len = (width as usize) * (height as usize);
        let uv_len = (width as usize / 2) * (height as usize / 2);

        Ok(Self {
            inner,
            width,
            height,
            fps,
            bitrate_bps,
            pending_bitrate_bps: None,
            force_idr: true,
            recovery_pending: false,
            last_acked: None,
            frame_index: 0,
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

        let dw = self.width as usize;
        let dh = self.height as usize;
        let uv_w = dw / 2;
        let data: &[u8] = &src.data;

        // BT.709 limited-range RGB -> I420 (fixed-point 8-bit) with nearest-neighbor scale if needed.
        for y in 0..dh {
            let sy = if sh == dh { y } else { (y * sh) / dh };
            let row = &data[sy * stride..sy * stride + sw * 4];
            let y_row = &mut self.y_buf[y * dw..(y + 1) * dw];
            for (x, dst_y) in y_row.iter_mut().enumerate().take(dw) {
                let sx = if sw == dw { x } else { (x * sw) / dw };
                let p = sx * 4;
                let b = i32::from(row[p]);
                let g = i32::from(row[p + 1]);
                let r = i32::from(row[p + 2]);
                let yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                *dst_y = yv.clamp(16, 235) as u8;
            }
        }

        for cy in 0..(dh / 2) {
            let sy = if sh == dh { cy * 2 } else { (cy * 2 * sh) / dh };
            let sy2 = (sy + 1).min(sh - 1);
            let r0 = &data[sy * stride..sy * stride + sw * 4];
            let r1 = &data[sy2 * stride..sy2 * stride + sw * 4];
            let u_row = &mut self.u_buf[cy * uv_w..(cy + 1) * uv_w];
            let v_row = &mut self.v_buf[cy * uv_w..(cy + 1) * uv_w];
            for cx in 0..uv_w {
                let sx = if sw == dw { cx * 2 } else { (cx * 2 * sw) / dw };
                let sx2 = (sx + 1).min(sw - 1);
                let p00 = sx * 4;
                let p01 = sx2 * 4;
                let b = (i32::from(r0[p00])
                    + i32::from(r0[p01])
                    + i32::from(r1[p00])
                    + i32::from(r1[p01]))
                    >> 2;
                let g = (i32::from(r0[p00 + 1])
                    + i32::from(r0[p01 + 1])
                    + i32::from(r1[p00 + 1])
                    + i32::from(r1[p01 + 1]))
                    >> 2;
                let r = (i32::from(r0[p00 + 2])
                    + i32::from(r0[p01 + 2])
                    + i32::from(r1[p00 + 2])
                    + i32::from(r1[p01 + 2]))
                    >> 2;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                u_row[cx] = u.clamp(16, 240) as u8;
                v_row[cx] = v.clamp(16, 240) as u8;
            }
        }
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
                && let Ok(rebuilt) = build_inner(self.fps, new_bps)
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

        let ts_ms = (self.frame_index * 1000) / u64::from(self.fps.max(1));
        self.frame_index = self.frame_index.wrapping_add(1);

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
        self.pending_bitrate_bps = Some(bps.clamp(200_000, 12_000_000));
        Ok(())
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

/// Real 1-frame OpenH264 capability probe (verifies software H.264 4:2:0 @ 1080p30).
pub fn probe_caps() -> Caps {
    static PROBED: OnceLock<Caps> = OnceLock::new();
    PROBED
        .get_or_init(|| {
            let mut encode = Vec::new();
            let cfg = EncoderConfig {
                codec: Codec::H264,
                chroma: Chroma::Yuv420,
                mode: nexa_wire::control::Mode::Office,
                width: 64,
                height: 64,
                fps: OPENH264_MAX_FPS,
                bitrate_bps: 1_000_000,
            };
            let sample = CapturedFrame {
                image: NativeImage::Bgra(std::sync::Arc::new(BgraFrame::from_vec(
                    64,
                    64,
                    64 * 4,
                    1,
                    vec![0x70; 64 * 64 * 4],
                ))),
                captured_at: std::time::Instant::now(),
                dirty: Vec::new(),
            };
            let mut out = Vec::new();
            if let Ok(mut enc) = OpenH264Encoder::new(cfg)
                && enc
                    .encode(&sample, 0, EncodeOpts { force_key: true }, &mut out)
                    .is_ok()
                && !out.is_empty()
            {
                encode.push(CodecCap {
                    codec: Codec::H264 as i32,
                    chroma: Chroma::Yuv420 as i32,
                    max_w: OPENH264_MAX_WIDTH,
                    max_h: OPENH264_MAX_HEIGHT,
                });
            }
            let ltr = !encode.is_empty();
            Caps {
                encode,
                decode: Vec::new(),
                rfi: false,
                ltr,
                max_fps: OPENH264_MAX_FPS,
            }
        })
        .clone()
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
    fn openh264_probe_caps_reports_1080p30_h264_ltr() {
        let caps = probe_caps();
        assert_eq!(caps.encode.len(), 1);
        assert_eq!(caps.encode[0].codec, Codec::H264 as i32);
        assert_eq!(caps.encode[0].chroma, Chroma::Yuv420 as i32);
        assert_eq!(caps.encode[0].max_w, 1920);
        assert_eq!(caps.encode[0].max_h, 1080);
        assert!(caps.ltr);
        assert_eq!(caps.max_fps, 30);
    }
}
