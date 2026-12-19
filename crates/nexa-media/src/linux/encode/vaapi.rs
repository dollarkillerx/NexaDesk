//! Dynamic-loaded VA-API hardware encoder for Intel (`iHD`) and AMD (`radeonsi`) GPUs.
//!
//! Uses `vaapi_shim.c` (`dlopen("libva.so.2")` + `dlopen("libva-drm.so.2")`) with:
//! - Self-managed 4-slot IPPP DPB (`vaapi_headers::DpbTracker`) providing genuine
//!   Reference Frame Invalidation (`Recovery::RefInvalidated`) parity with NVENC/VideoToolbox.
//! - Packed Annex-B H.264 (High/Main/CB) & HEVC (Main 4:2:0 + Intel Gen11+ RExt 4:4:4) headers.
//! - Hardware VA-API VPP BGRA -> NV12/AYUV conversion & scaling (plus CPU fallback).
//! - Native `DRM_PRIME_2` DMA-BUF zero-copy import (`import_dmabuf_to_input`).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;

use nexa_wire::control::{Caps, Chroma, Codec, CodecCap, Mode};

use super::vaapi_headers::{
    DpbTracker, H264HeaderParams, HevcHeaderParams, pack_h264_pps, pack_h264_slice_header,
    pack_h264_sps, pack_hevc_pps, pack_hevc_slice_header, pack_hevc_sps, pack_hevc_vps,
};
use crate::{
    CapturedFrame, CpuFrame, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig,
    FrameId, MediaError, NativeImage, Recovery, Result, frame::BgraFrame,
};

const INITIAL_BS_CAP: usize = 4 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct NexaVaapiInfo {
    profile_idc: c_int,
    log2_ctb_size: c_int,
    is_low_power: c_int,
    packed_caps: u32,
    init_qp: c_int,
}

#[repr(C)]
struct NexaVaapiFrameArgs {
    is_idr: c_int,
    idr_pic_id: u16,
    frame_num: u16,
    poc: i32,
    recon_slot: u32,
    ref_slot: i32,
    ref_frame_num: u16,
    ref_poc: i32,
    vps_data: *const u8,
    vps_bytes: u32,
    vps_bits: u32,
    sps_data: *const u8,
    sps_bytes: u32,
    sps_bits: u32,
    pps_data: *const u8,
    pps_bytes: u32,
    pps_bits: u32,
    slice_data: *const u8,
    slice_bytes: u32,
    slice_bits: u32,
}

unsafe extern "C" {
    fn nexa_vaapi_available() -> c_int;
    fn nexa_vaapi_open(
        drm_device_path: *const c_char,
        codec: c_int,
        yuv444: c_int,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        out_vendor: *mut c_char,
        out_vendor_cap: usize,
        out_info: *mut NexaVaapiInfo,
        out_status: *mut c_int,
    ) -> *mut c_void;
    fn nexa_vaapi_encode_bgra(
        ptr: *mut c_void,
        bgra: *const u8,
        src_w: u32,
        src_h: u32,
        stride: u32,
        args: *const NexaVaapiFrameArgs,
        out_buf: *mut u8,
        out_cap: u32,
        out_len: *mut u32,
    ) -> c_int;
    fn nexa_vaapi_set_bitrate(ptr: *mut c_void, bitrate_bps: u32) -> c_int;
    fn nexa_vaapi_close(ptr: *mut c_void);
}

#[derive(Clone, Debug)]
pub struct VaapiNode {
    pub path: String,
    pub pci_slot: Option<String>,
    pub driver: Option<String>,
}

/// Enumerates accessible `/dev/dri/renderD*` nodes eligible for VA-API encoding.
/// Honors `NEXA_VAAPI_DEVICE=/dev/dri/renderD128` override; skips proprietary `nvidia`
/// DRM nodes (handled natively by `NvencEncoder`).
pub fn candidate_vaapi_nodes() -> Vec<VaapiNode> {
    if let Ok(explicit) = std::env::var("NEXA_VAAPI_DEVICE") {
        let p = explicit.trim();
        if !p.is_empty() {
            return vec![VaapiNode {
                path: p.to_owned(),
                pci_slot: None,
                driver: None,
            }];
        }
    }
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();

    let mut nodes = Vec::new();
    for name in names {
        let dev_path = format!("/dev/dri/{name}");
        let uevent = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/uevent")).ok();
        let mut pci_slot = None;
        let mut driver = None;
        if let Some(text) = uevent {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("PCI_SLOT_NAME=") {
                    pci_slot = Some(v.trim().to_owned());
                } else if let Some(v) = line.strip_prefix("DRIVER=") {
                    driver = Some(v.trim().to_owned());
                }
            }
        }
        // Proprietary NVIDIA driver does not implement VA-API encode; NVENC handles it.
        if driver.as_deref() == Some("nvidia") {
            continue;
        }
        if std::fs::OpenOptions::new().read(true).open(&dev_path).is_ok() {
            nodes.push(VaapiNode {
                path: dev_path,
                pci_slot,
                driver,
            });
        }
    }
    nodes
}

pub struct VaapiEncoder {
    handle: *mut c_void,
    codec: Codec,
    yuv444: bool,
    width: u32,
    height: u32,
    fps: u32,
    info: NexaVaapiInfo,
    vendor: String,
    drm_node: String,
    pci_slot: Option<String>,
    dpb: DpbTracker,
    recovery_pending: bool,
    scratch_bgra: Vec<u8>,
    bs_buf: Vec<u8>,
}

// SAFETY: Each `VaapiEncoder` owns its private `VADisplay`/`VAContext` and `&mut self`
// enforces single-thread access per encoder instance.
unsafe impl Send for VaapiEncoder {}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { nexa_vaapi_close(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

impl VaapiEncoder {
    pub fn available() -> bool {
        unsafe { nexa_vaapi_available() != 0 }
    }

    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    pub fn drm_node(&self) -> &str {
        &self.drm_node
    }

    pub fn pci_slot(&self) -> Option<&str> {
        self.pci_slot.as_deref()
    }

    pub fn is_low_power(&self) -> bool {
        self.info.is_low_power != 0
    }

    pub fn new(config: EncoderConfig) -> Result<Self> {
        let nodes = candidate_vaapi_nodes();
        let mut last_err = MediaError::Unsupported("no accessible VA-API DRM render node found");
        for node in nodes {
            match Self::open_on_node(&node, config) {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub fn open_on_node(node: &VaapiNode, config: EncoderConfig) -> Result<Self> {
        if !Self::available() {
            return Err(MediaError::Unsupported(
                "libva.so.2 / libva-drm.so.2 not loadable",
            ));
        }
        let codec_id = match (config.codec, config.chroma) {
            (Codec::H264, Chroma::Yuv420) => 0,
            (Codec::Hevc, Chroma::Yuv420) | (Codec::Hevc, Chroma::Yuv444) => 1,
            _ => {
                return Err(MediaError::Unsupported(
                    "VA-API supports H.264 4:2:0, HEVC 4:2:0, and HEVC 4:4:4",
                ));
            }
        };
        let yuv444 = config.chroma == Chroma::Yuv444;
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = config.fps.clamp(1, 120);
        let bitrate = config.bitrate_bps.clamp(200_000, 100_000_000);

        let c_path = CString::new(node.path.as_str())
            .map_err(|_| MediaError::Other("invalid DRM device path".into()))?;
        let mut vendor_buf = [0 as c_char; 256];
        let mut info = NexaVaapiInfo::default();
        let mut status: c_int = 0;

        let handle = unsafe {
            nexa_vaapi_open(
                c_path.as_ptr(),
                codec_id,
                i32::from(yuv444),
                width,
                height,
                fps,
                bitrate,
                vendor_buf.as_mut_ptr(),
                vendor_buf.len(),
                &mut info,
                &mut status,
            )
        };
        if handle.is_null() {
            return Err(MediaError::Os {
                what: "nexa_vaapi_open",
                status,
            });
        }
        let vendor = unsafe { CStr::from_ptr(vendor_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        Ok(Self {
            handle,
            codec: config.codec,
            yuv444,
            width,
            height,
            fps,
            info,
            vendor,
            drm_node: node.path.clone(),
            pci_slot: node.pci_slot.clone(),
            dpb: DpbTracker::new(),
            recovery_pending: false,
            scratch_bgra: Vec::new(),
            bs_buf: vec![0u8; INITIAL_BS_CAP],
        })
    }

    fn cpu_nv12_to_scratch_bgra(&mut self, cpu: &CpuFrame) -> Result<(u32, u32, u32)> {
        let w = cpu.width as usize;
        let h = cpu.height as usize;
        if w == 0 || h == 0 || cpu.y.len() < w * h || cpu.uv.len() < w * (h / 2) {
            return Err(MediaError::Other("invalid CpuFrame NV12 geometry".into()));
        }
        let stride = w * 4;
        self.scratch_bgra.resize(stride * h, 0);
        for y in 0..h {
            let y_row = &cpu.y[y * w..(y + 1) * w];
            let uv_row = &cpu.uv[(y / 2) * w..(y / 2 + 1) * w];
            let out_row = &mut self.scratch_bgra[y * stride..(y + 1) * stride];
            for x in 0..w {
                let c = i32::from(y_row[x]) - 16;
                let d = i32::from(uv_row[x & !1]) - 128;
                let e = i32::from(uv_row[(x & !1) + 1]) - 128;
                let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
                let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
                let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
                let p = x * 4;
                out_row[p] = b;
                out_row[p + 1] = g;
                out_row[p + 2] = r;
                out_row[p + 3] = 255;
            }
        }
        Ok((cpu.width, cpu.height, stride as u32))
    }
}

impl Encoder for VaapiEncoder {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps {
            rfi: true,
            ltr: false,
            dynamic_bitrate: true,
            hardware: true,
        }
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        frame_id: FrameId,
        opts: EncodeOpts,
        out: &mut Vec<u8>,
    ) -> Result<EncodedMeta> {
        let plan = self.dpb.plan_frame(frame_id, opts.force_key);

        let (vps, sps, pps, slice) = if self.codec == Codec::H264 {
            let hp = H264HeaderParams {
                profile_idc: self.info.profile_idc as u8,
                level_idc: 41,
                width: self.width,
                height: self.height,
                fps: self.fps,
                cabac: self.info.profile_idc >= 77,
                transform_8x8: self.info.profile_idc == 100,
                init_qp: self.info.init_qp,
            };
            let sps = if plan.is_idr {
                pack_h264_sps(&hp)
            } else {
                (Vec::new(), 0)
            };
            let pps = if plan.is_idr {
                pack_h264_pps(&hp)
            } else {
                (Vec::new(), 0)
            };
            let sl = pack_h264_slice_header(&hp, &plan);
            ((Vec::new(), 0), sps, pps, sl)
        } else {
            let hp = HevcHeaderParams {
                width: self.width,
                height: self.height,
                fps: self.fps,
                yuv444: self.yuv444,
                level_idc: 120,
                init_qp: self.info.init_qp,
                log2_ctb_size: self.info.log2_ctb_size.clamp(4, 6) as u8,
            };
            let vps = if plan.is_idr {
                pack_hevc_vps(&hp)
            } else {
                (Vec::new(), 0)
            };
            let sps = if plan.is_idr {
                pack_hevc_sps(&hp)
            } else {
                (Vec::new(), 0)
            };
            let pps = if plan.is_idr {
                pack_hevc_pps(&hp)
            } else {
                (Vec::new(), 0)
            };
            let sl = pack_hevc_slice_header(&plan);
            (vps, sps, pps, sl)
        };

        let fargs = NexaVaapiFrameArgs {
            is_idr: i32::from(plan.is_idr),
            idr_pic_id: plan.idr_pic_id,
            frame_num: plan.frame_num,
            poc: plan.poc,
            recon_slot: plan.recon_slot as u32,
            ref_slot: plan.ref_slot.map(|s| s as i32).unwrap_or(-1),
            ref_frame_num: plan.ref_frame_num,
            ref_poc: plan.ref_poc,
            vps_data: vps.0.as_ptr(),
            vps_bytes: vps.0.len() as u32,
            vps_bits: vps.1 as u32,
            sps_data: sps.0.as_ptr(),
            sps_bytes: sps.0.len() as u32,
            sps_bits: sps.1 as u32,
            pps_data: pps.0.as_ptr(),
            pps_bytes: pps.0.len() as u32,
            pps_bits: pps.1 as u32,
            slice_data: slice.0.as_ptr(),
            slice_bytes: slice.0.len() as u32,
            slice_bits: slice.1 as u32,
        };

        let gpu_readback = match &frame.image {
            NativeImage::Gpu(gpu) => Some(gpu.readback_bgra()?),
            _ => None,
        };
        let (src_ptr, src_w, src_h, stride) = match (&frame.image, gpu_readback.as_ref()) {
            (NativeImage::Bgra(bgra), _) | (_, Some(bgra)) => {
                (bgra.data.as_ptr(), bgra.width, bgra.height, bgra.stride)
            }
            (NativeImage::Cpu(cpu), None) => {
                let (w, h, s) = self.cpu_nv12_to_scratch_bgra(cpu)?;
                (self.scratch_bgra.as_ptr(), w, h, s)
            }
            (NativeImage::Gpu(_), None) => unreachable!("readback handled above"),
        };

        let mut out_len: u32 = 0;
        let rc = unsafe {
            nexa_vaapi_encode_bgra(
                self.handle,
                src_ptr,
                src_w,
                src_h,
                stride,
                &fargs,
                self.bs_buf.as_mut_ptr(),
                self.bs_buf.len() as u32,
                &mut out_len,
            )
        };
        if rc == -100 {
            self.bs_buf.resize((out_len as usize).saturating_add(1 << 20), 0);
            self.dpb.force_idr();
            return Err(MediaError::FrameDropped);
        }
        if rc != 0 {
            return Err(MediaError::Os {
                what: "nexa_vaapi_encode_bgra",
                status: rc,
            });
        }

        out.clear();
        out.extend_from_slice(&self.bs_buf[..out_len as usize]);
        let recovery_point = std::mem::take(&mut self.recovery_pending) || plan.is_idr;
        Ok(EncodedMeta {
            frame_id,
            key: plan.is_idr,
            recovery_point,
        })
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let rc = unsafe { nexa_vaapi_set_bitrate(self.handle, bps.max(100_000)) };
        if rc != 0 {
            return Err(MediaError::Os {
                what: "nexa_vaapi_set_bitrate",
                status: rc,
            });
        }
        Ok(())
    }

    fn invalidate_from(&mut self, first_lost: FrameId) -> Result<Recovery> {
        let rec = self.dpb.invalidate_from(first_lost);
        self.recovery_pending = true;
        Ok(rec)
    }

    fn on_frame_acked(&mut self, _frame: FrameId) {}

    fn force_idr(&mut self) {
        self.dpb.force_idr();
    }
}

#[derive(Clone, Debug)]
pub struct VaapiProbeResult {
    pub caps: Caps,
    pub vendor: Option<String>,
    pub drm_node: Option<String>,
    pub pci_slot: Option<String>,
    pub skip_reason: Option<String>,
}

/// Real 1-frame VA-API capability probe across accessible non-NVIDIA `/dev/dri/renderD*` nodes.
pub fn probe_detailed() -> VaapiProbeResult {
    static PROBED: OnceLock<VaapiProbeResult> = OnceLock::new();
    PROBED
        .get_or_init(|| {
            if !VaapiEncoder::available() {
                return VaapiProbeResult {
                    caps: Caps {
                        encode: Vec::new(),
                        decode: Vec::new(),
                        rfi: false,
                        ltr: false,
                        max_fps: 60,
                        max_streams: 0,
                    },
                    vendor: None,
                    drm_node: None,
                    pci_slot: None,
                    skip_reason: Some("libva.so.2 / libva-drm.so.2 not loadable".into()),
                };
            }

            let nodes = candidate_vaapi_nodes();
            if nodes.is_empty() {
                return VaapiProbeResult {
                    caps: Caps {
                        encode: Vec::new(),
                        decode: Vec::new(),
                        rfi: false,
                        ltr: false,
                        max_fps: 60,
                        max_streams: 0,
                    },
                    vendor: None,
                    drm_node: None,
                    pci_slot: None,
                    skip_reason: Some("no accessible Intel/AMD /dev/dri/renderD* node".into()),
                };
            }

            let sample = CapturedFrame {
                image: NativeImage::Bgra(std::sync::Arc::new(BgraFrame::from_vec(
                    256,
                    256,
                    256 * 4,
                    1,
                    vec![0x80; 256 * 256 * 4],
                ))),
                captured_at: std::time::Instant::now(),
                dirty: Vec::new(),
            };
            let candidates = [
                (Codec::Hevc, Chroma::Yuv444),
                (Codec::Hevc, Chroma::Yuv420),
                (Codec::H264, Chroma::Yuv420),
            ];

            let mut encode = Vec::new();
            let mut vendor = None;
            let mut drm_node = None;
            let mut pci_slot = None;
            let mut last_err = None;
            let mut out = Vec::new();

            for node in &nodes {
                for (codec, chroma) in candidates {
                    if encode
                        .iter()
                        .any(|c: &CodecCap| c.codec == codec as i32 && c.chroma == chroma as i32)
                    {
                        continue;
                    }
                    let cfg = EncoderConfig {
                        codec,
                        chroma,
                        mode: Mode::Office,
                        width: 256,
                        height: 256,
                        fps: 60,
                        bitrate_bps: 4_000_000,
                    };
                    match VaapiEncoder::open_on_node(node, cfg) {
                        Ok(mut enc) => {
                            if vendor.is_none() && !enc.vendor().is_empty() {
                                vendor = Some(enc.vendor().to_owned());
                                drm_node = Some(enc.drm_node().to_owned());
                                pci_slot = enc.pci_slot().map(str::to_owned);
                            }
                            if enc
                                .encode(&sample, 0, EncodeOpts { force_key: true }, &mut out)
                                .is_ok()
                                && !out.is_empty()
                            {
                                encode.push(CodecCap {
                                    codec: codec as i32,
                                    chroma: chroma as i32,
                                    max_w: 3840,
                                    max_h: 2160,
                                });
                            }
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                        }
                    }
                }
                if !encode.is_empty() {
                    break;
                }
            }

            let skip_reason = if encode.is_empty() {
                Some(last_err.unwrap_or_else(|| {
                    "VA-API driver initialized but no H.264/HEVC encoder profile passed 1-frame probe"
                        .into()
                }))
            } else {
                None
            };

            let has_any = !encode.is_empty();
            VaapiProbeResult {
                caps: Caps {
                    encode,
                    decode: Vec::new(),
                    rfi: has_any,
                    ltr: false,
                    max_fps: 60,
                    max_streams: 0,
                },
                vendor,
                drm_node,
                pci_slot,
                skip_reason,
            }
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    /// Live hardware test on an Intel (`iHD`) or AMD (`radeonsi`) DRM render node:
    /// verifies 1-frame probe, multi-frame IPPP H.264 + HEVC 4:2:0 + HEVC 4:4:4 encoding,
    /// dynamic bitrate update, and self-managed DPB RFI (`Recovery::RefInvalidated`).
    #[test]
    #[ignore]
    fn live_vaapi_h264_hevc_and_rfi_encode() {
        let probe = probe_detailed();
        eprintln!("[live-vaapi] probe={probe:?}");
        assert!(
            !probe.caps.encode.is_empty(),
            "expected at least one VA-API codec to pass 1-frame probe: {:?}",
            probe.skip_reason
        );

        // Paint a colorful gradient + high-contrast vertical stripes so chroma 4:4:4 & decode
        // correctness are genuinely exercised (not just flat gray).
        let make_frame = |shift: u8| {
            let w = 1280usize;
            let h = 720usize;
            let mut buf = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let p = (y * w + x) * 4;
                    let stripe = if (x + usize::from(shift)) % 8 < 4 { 220u8 } else { 30u8 };
                    buf[p] = ((y * 255) / h) as u8; // B
                    buf[p + 1] = stripe; // G
                    buf[p + 2] = (((x + usize::from(shift) * 4) * 255) / w) as u8; // R
                    buf[p + 3] = 255;
                }
            }
            CapturedFrame {
                image: NativeImage::Bgra(Arc::new(BgraFrame::from_vec(
                    w as u32,
                    h as u32,
                    (w * 4) as u32,
                    1,
                    buf,
                ))),
                captured_at: Instant::now(),
                dirty: Vec::new(),
            }
        };

        for cap in &probe.caps.encode {
            let codec = Codec::try_from(cap.codec).unwrap();
            let chroma = Chroma::try_from(cap.chroma).unwrap();
            let cfg = EncoderConfig {
                codec,
                chroma,
                mode: Mode::Office,
                width: 1280,
                height: 720,
                fps: 60,
                bitrate_bps: 4_000_000,
            };
            let mut enc = VaapiEncoder::new(cfg).expect("open VaapiEncoder");
            let mut out = Vec::new();
            let mut stream_bytes = Vec::new();

            let t0 = Instant::now();
            let m1 = enc
                .encode(&make_frame(0), 1, EncodeOpts { force_key: true }, &mut out)
                .expect("encode IDR");
            assert!(m1.key);
            assert!(!out.is_empty());
            let idr_len = out.len();
            stream_bytes.extend_from_slice(&out);

            let m2 = enc
                .encode(&make_frame(2), 2, EncodeOpts::default(), &mut out)
                .expect("encode P frame 2");
            assert!(!m2.key);
            assert!(!out.is_empty());
            stream_bytes.extend_from_slice(&out);

            let m3 = enc
                .encode(&make_frame(4), 3, EncodeOpts::default(), &mut out)
                .expect("encode P frame 3");
            assert!(!m3.key);
            // Deliberately DO NOT feed frame 3 to the decoder (simulates packet loss on frame 3!)
            // so decoding stream_bytes genuinely proves frame 4 RFI references frame 2 cleanly!

            // Dynamic bitrate change + RFI invalidating frame 3 (frame 2 survives in DPB!)
            enc.set_bitrate(2_000_000).expect("set_bitrate");
            assert_eq!(enc.invalidate_from(3).unwrap(), Recovery::RefInvalidated);
            let m4 = enc
                .encode(&make_frame(6), 4, EncodeOpts::default(), &mut out)
                .expect("encode RFI recovery P frame 4");
            assert!(!m4.key, "RFI must recover without forcing IDR");
            assert!(m4.recovery_point);
            assert!(!out.is_empty());
            stream_bytes.extend_from_slice(&out);

            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "[live-vaapi] {codec:?} {chroma:?} (lp={}, vendor={}): 4 frames 720p in {elapsed_ms:.2} ms (IDR={idr_len} B, RFI_P={} B)",
                enc.is_low_power(),
                enc.vendor(),
                out.len()
            );

            // Real decode verification with ffmpeg (if available) on the loss-simulated
            // [frame 1 (IDR), frame 2 (P), <frame 3 dropped>, frame 4 (RFI P)] stream!
            if let Ok(mut child) = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-f",
                    if codec == Codec::H264 { "h264" } else { "hevc" },
                    "-i",
                    "pipe:0",
                    "-f",
                    "null",
                    "-",
                ])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&stream_bytes);
                }
                let res = child.wait_with_output().expect("wait ffmpeg");
                let err = String::from_utf8_lossy(&res.stderr);
                assert!(
                    res.status.success() && err.trim().is_empty(),
                    "ffmpeg decode failed for VA-API {codec:?} {chroma:?} (RFI stream): status={:?} stderr={err}",
                    res.status
                );
                eprintln!("[live-vaapi] ffmpeg decoded {codec:?} {chroma:?} RFI stream with 0 errors!");
            }
        }
    }
}
