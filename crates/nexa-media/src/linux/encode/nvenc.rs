//! Dynamic-loaded NVIDIA NVENC encoder for Linux (`nvenc_shim.c`, DETAILED_DESIGN.md §6.5).
//!
//! Uses `dlopen` for `libcuda.so.1` and `libnvidia-encode.so.1` so one binary runs
//! cleanly on NVIDIA, Intel/AMD, and CPU-only hosts. Supports H.264 4:2:0, HEVC 4:2:0,
//! and HEVC 4:4:4 with hardware RGB->YUV conversion, dirty-row partial CUDA upload,
//! dynamic bitrate reconfiguration, and `NvEncInvalidateRefFrames` (RFI).

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::OnceLock;

use nexa_wire::control::{Caps, Chroma, Codec, CodecCap, Mode};

use crate::{
    CapturedFrame, CpuFrame, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig,
    FrameId, MediaError, NativeImage, Recovery, Result,
    frame::{BgraFrame, GpuSurfaceOps},
};

unsafe extern "C" {
    fn nexa_nvenc_available() -> i32;
    fn nexa_nvenc_open_pci(
        preferred_pci: *const c_char,
        strict_pci: i32,
        codec: i32,
        yuv444: i32,
        mode: i32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        out_rfi: *mut i32,
        out_status: *mut i32,
        out_pci_buf: *mut c_char,
        out_pci_cap: usize,
    ) -> *mut c_void;
    fn nexa_nvenc_encode_bgra(
        s: *mut c_void,
        bgra: *const u8,
        stride: u32,
        dirty_y: u32,
        dirty_h: u32,
        frame_id: u32,
        force_idr: i32,
        out_buf: *mut u8,
        out_cap: u32,
        out_len: *mut u32,
        out_key: *mut i32,
    ) -> i32;
    fn nexa_nvenc_encode_cuda_ptr(
        s: *mut c_void,
        src_dev_ptr: u64,
        src_pitch: u32,
        frame_id: u32,
        force_idr: i32,
        out_buf: *mut u8,
        out_cap: u32,
        out_len: *mut u32,
        out_key: *mut i32,
    ) -> i32;
    fn nexa_nvenc_set_bitrate(s: *mut c_void, bitrate_bps: u32) -> i32;
    fn nexa_nvenc_invalidate_ref(s: *mut c_void, first_lost: u32) -> i32;
    fn nexa_nvenc_close(s: *mut c_void);
}

/// Initial bitstream scratch buffer (4 MiB, enough for 4K 4:4:4 IDR).
const INITIAL_BS_CAP: usize = 4 * 1024 * 1024;

pub struct NvencEncoder {
    handle: *mut c_void,
    pci_bus_id: String,
    width: u32,
    height: u32,
    caps: EncoderCaps,
    force_idr: bool,
    recovery_pending: bool,
    /// Scratch BGRA buffer used only when scaling or converting `NativeImage::Cpu`.
    scratch_bgra: Vec<u8>,
    /// Reusable Annex-B output buffer passed to the C shim.
    bs_buf: Vec<u8>,
}

// SAFETY: `NexaNvenc` pushes/pops its dedicated CUDA context around every FFI call,
// and `&mut self` guarantees single-thread access per encoder instance.
unsafe impl Send for NvencEncoder {}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { nexa_nvenc_close(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn pci_slot_from_uevent(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(slot) = line.strip_prefix("PCI_SLOT_NAME=") {
            let s = slot.trim();
            if !s.is_empty() {
                return Some(s.to_owned());
            }
        }
    }
    None
}

fn wayland_compositor_main_device_pci() -> Option<String> {
    use wayland_client::{Connection, Dispatch, QueueHandle, protocol::wl_registry};
    use wayland_protocols::wp::linux_dmabuf::zv1::client::{
        zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
    };

    struct State {
        dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
        main_dev: Option<libc::dev_t>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
                && interface == "zwp_linux_dmabuf_v1"
                && version >= 4
                && state.dmabuf.is_none()
            {
                state.dmabuf = Some(registry.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(
                    name,
                    4,
                    qh,
                    (),
                ));
            }
        }
    }

    impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
            _: zwp_linux_dmabuf_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
            event: zwp_linux_dmabuf_feedback_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event
                && device.len() == std::mem::size_of::<libc::dev_t>()
            {
                let mut dev: libc::dev_t = 0;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        device.as_ptr(),
                        (&mut dev as *mut libc::dev_t).cast::<u8>(),
                        std::mem::size_of::<libc::dev_t>(),
                    );
                }
                state.main_dev = Some(dev);
            }
        }
    }

    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = State {
        dmabuf: None,
        main_dev: None,
    };
    queue.roundtrip(&mut state).ok()?;
    let dmabuf = state.dmabuf.as_ref()?;
    let feedback = dmabuf.get_default_feedback(&qh, ());
    queue.roundtrip(&mut state).ok()?;
    feedback.destroy();

    let dev = state.main_dev?;
    let major = libc::major(dev);
    let minor = libc::minor(dev);
    let uevent = std::path::PathBuf::from(format!("/sys/dev/char/{major}:{minor}/device/uevent"));
    pci_slot_from_uevent(&uevent)
}

/// Identifies the active Wayland compositor's DRM render GPU PCI slot:
/// 1. Explicit `NEXA_LINUX_RENDER_NODE` override (PCI slot or `/dev/dri/renderD*` path).
/// 2. Authoritative Wayland `zwp_linux_dmabuf_v1::get_default_feedback` `main_device`.
/// 3. Unambiguous single-GPU fallback (returns `Some` only when `/sys/class/drm/renderD*`
///    exposes a single GPU PCI slot; fails closed with `None` on ambiguous multi-GPU hosts).
pub fn primary_drm_render_pci() -> Option<String> {
    if let Ok(raw) = std::env::var("NEXA_LINUX_RENDER_NODE") {
        let s = raw.trim();
        if !s.is_empty() {
            if let Some(node) = s.strip_prefix("/dev/dri/") {
                let uevent = std::path::PathBuf::from(format!("/sys/class/drm/{node}/device/uevent"));
                return pci_slot_from_uevent(&uevent);
            }
            return Some(s.to_owned());
        }
    }

    if let Some(pci) = wayland_compositor_main_device_pci() {
        return Some(pci);
    }

    let mut nodes: Vec<_> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort_by_key(|e| e.file_name());
    let mut slots: Vec<String> = Vec::new();
    for entry in nodes {
        if let Some(slot) = pci_slot_from_uevent(&entry.path().join("device/uevent"))
            && !slots.iter().any(|existing| existing.eq_ignore_ascii_case(&slot))
        {
            slots.push(slot);
        }
    }
    if slots.len() == 1 {
        slots.into_iter().next()
    } else {
        None
    }
}

impl NvencEncoder {
    pub fn available() -> bool {
        unsafe { nexa_nvenc_available() != 0 }
    }

    pub fn pci_bus_id(&self) -> &str {
        &self.pci_bus_id
    }

    pub fn new(config: EncoderConfig) -> Result<Self> {
        let explicit = std::env::var("NEXA_NVENC_PCI")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(pci) = explicit {
            return Self::new_on_pci(config, Some(&pci), true);
        }
        let preferred = primary_drm_render_pci();
        Self::new_on_pci(config, preferred.as_deref(), false)
    }

    /// Opens NVENC on `preferred_pci`. When `strict_pci` is true (required for DMA-BUF
    /// zero-copy), fails if that exact GPU cannot open NVENC; when false (MemFd path on
    /// Optimus/llvmpipe hosts), falls back to the first NVENC-capable CUDA device sorted
    /// by PCI bus ID.
    pub fn new_on_pci(
        config: EncoderConfig,
        preferred_pci: Option<&str>,
        strict_pci: bool,
    ) -> Result<Self> {
        if !Self::available() {
            return Err(MediaError::Unsupported("NVENC driver/CUDA not available"));
        }
        let codec_id = match config.codec {
            Codec::H264 => 1,
            Codec::Hevc | Codec::Unknown => 2,
            Codec::Av1 => return Err(MediaError::Unsupported("NVENC AV1 not yet wired")),
        };
        let yuv444 = i32::from(config.chroma == Chroma::Yuv444);
        let mode_id = match config.mode {
            Mode::Office => 0,
            Mode::Balanced => 1,
            Mode::Game => 2,
        };
        let width = (config.width & !1).max(64);
        let height = (config.height & !1).max(64);
        let fps = config.fps.max(1);
        let bitrate = config.bitrate_bps.max(100_000);

        let c_pci = preferred_pci.and_then(|s| CString::new(s).ok());
        let pci_ptr = c_pci
            .as_ref()
            .map_or(std::ptr::null(), |s| s.as_ptr());

        let mut rfi = 0i32;
        let mut status = 0i32;
        let mut out_pci = [0 as c_char; 32];
        let handle = unsafe {
            nexa_nvenc_open_pci(
                pci_ptr,
                i32::from(strict_pci),
                codec_id,
                yuv444,
                mode_id,
                width,
                height,
                fps,
                bitrate,
                &mut rfi,
                &mut status,
                out_pci.as_mut_ptr(),
                out_pci.len(),
            )
        };
        if handle.is_null() {
            return Err(MediaError::Os {
                what: "nexa_nvenc_open_pci",
                status,
            });
        }
        let pci_bus_id = unsafe { CStr::from_ptr(out_pci.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Ok(Self {
            handle,
            pci_bus_id,
            width,
            height,
            caps: EncoderCaps {
                rfi: rfi != 0,
                ltr: false,
                dynamic_bitrate: true,
                hardware: true,
            },
            force_idr: true,
            recovery_pending: false,
            scratch_bgra: Vec::new(),
            bs_buf: vec![0u8; INITIAL_BS_CAP],
        })
    }
}

/// Area-average downscale (or bilinear scale) of BGRA into `dst` (width*height*4).
fn scale_bgra(src: &[u8], sw: u32, sh: u32, s_stride: u32, dst: &mut Vec<u8>, dw: u32, dh: u32) {
    dst.resize((dw * dh * 4) as usize, 0);
    let sx_ratio = sw as f64 / dw as f64;
    let sy_ratio = sh as f64 / dh as f64;
    for y in 0..dh {
        let y0 = ((y as f64) * sy_ratio).floor() as u32;
        let y1 = (((y + 1) as f64) * sy_ratio).ceil() as u32;
        let y1 = y1.clamp(y0 + 1, sh);
        let dst_row = (y * dw * 4) as usize;
        for x in 0..dw {
            let x0 = ((x as f64) * sx_ratio).floor() as u32;
            let x1 = (((x + 1) as f64) * sx_ratio).ceil() as u32;
            let x1 = x1.clamp(x0 + 1, sw);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut count = 0u32;
            for sy in y0..y1 {
                let row_off = (sy * s_stride) as usize;
                for sx in x0..x1 {
                    let p = row_off + (sx * 4) as usize;
                    if p + 2 < src.len() {
                        b += u32::from(src[p]);
                        g += u32::from(src[p + 1]);
                        r += u32::from(src[p + 2]);
                        count += 1;
                    }
                }
            }
            let c = count.max(1);
            let o = dst_row + (x * 4) as usize;
            dst[o] = (b / c) as u8;
            dst[o + 1] = (g / c) as u8;
            dst[o + 2] = (r / c) as u8;
            dst[o + 3] = 255;
        }
    }
}

/// Converts NV12 `CpuFrame` into BGRA (for synthetic test frames & demos).
fn nv12_to_bgra(cpu: &CpuFrame, dst: &mut Vec<u8>) {
    let w = cpu.width as usize;
    let h = cpu.height as usize;
    dst.resize(w * h * 4, 255);
    for y in 0..h {
        let uv_row = (y / 2) * w;
        for x in 0..w {
            let yv = f32::from(cpu.y.get(y * w + x).copied().unwrap_or(16)) - 16.0;
            let uv_idx = uv_row + (x & !1);
            let u = f32::from(cpu.uv.get(uv_idx).copied().unwrap_or(128)) - 128.0;
            let v = f32::from(cpu.uv.get(uv_idx + 1).copied().unwrap_or(128)) - 128.0;
            let r = (1.164 * yv + 1.793 * v).clamp(0.0, 255.0) as u8;
            let g = (1.164 * yv - 0.213 * u - 0.533 * v).clamp(0.0, 255.0) as u8;
            let b = (1.164 * yv + 2.112 * u).clamp(0.0, 255.0) as u8;
            let o = (y * w + x) * 4;
            dst[o] = b;
            dst[o + 1] = g;
            dst[o + 2] = r;
            dst[o + 3] = 255;
        }
    }
}

impl Encoder for NvencEncoder {
    fn caps(&self) -> EncoderCaps {
        self.caps
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        frame_id: FrameId,
        opts: EncodeOpts,
        out: &mut Vec<u8>,
    ) -> Result<EncodedMeta> {
        let force_idr = opts.force_key || self.force_idr || self.recovery_pending;

        // Zero-copy GPU-to-GPU path: if `NativeImage::Gpu` is an owned CUDA surface on this
        // exact PCI device with matching dimensions, encode directly from device memory
        // (dropping dirty-row partial upload on the GPU zero-copy path).
        if let NativeImage::Gpu(gpu) = &frame.image
            && let Some(cu) = gpu
                .as_any()
                .downcast_ref::<crate::linux::dmabuf::OwnedCudaSurface>()
            && cu.width() == self.width
            && cu.height() == self.height
            && (self.pci_bus_id.is_empty()
                || cu.pci_bus_id().eq_ignore_ascii_case(&self.pci_bus_id))
        {
            let mut out_len: u32 = 0;
            let mut out_key: i32 = 0;
            let rc = unsafe {
                nexa_nvenc_encode_cuda_ptr(
                    self.handle,
                    cu.dev_ptr(),
                    cu.pitch(),
                    frame_id,
                    i32::from(force_idr),
                    self.bs_buf.as_mut_ptr(),
                    self.bs_buf.len() as u32,
                    &mut out_len,
                    &mut out_key,
                )
            };
            if rc == -12 {
                self.bs_buf.resize((out_len as usize).saturating_add(1 << 20), 0);
                self.force_idr = true;
                return Err(MediaError::FrameDropped);
            }
            if rc != 0 {
                return Err(MediaError::Os {
                    what: "nexa_nvenc_encode_cuda_ptr",
                    status: rc,
                });
            }
            self.force_idr = false;
            out.clear();
            out.extend_from_slice(&self.bs_buf[..out_len as usize]);
            let recovery_point = std::mem::take(&mut self.recovery_pending) || out_key != 0;
            return Ok(EncodedMeta {
                frame_id,
                key: out_key != 0,
                recovery_point,
            });
        }

        // Keep an owned BGRA fallback alive if we had to read back a cross-GPU/scaled GPU surface.
        let gpu_readback: Option<std::sync::Arc<BgraFrame>> = match &frame.image {
            NativeImage::Gpu(gpu) => Some(gpu.readback_bgra()?),
            _ => None,
        };

        let (ptr, stride, dirty_y, dirty_h) = match (&frame.image, gpu_readback.as_ref()) {
            (NativeImage::Bgra(bgra), _) | (_, Some(bgra)) => {
                if bgra.width == self.width && bgra.height == self.height {
                    // Compute dirty-row bounding span for ultra-fast partial PCIe upload.
                    let (dy, dh) = if frame.dirty.is_empty() {
                        (0, self.height)
                    } else {
                        let mut min_y = self.height;
                        let mut max_y = 0u32;
                        for r in &frame.dirty {
                            min_y = min_y.min(r.y);
                            max_y = max_y.max(r.y.saturating_add(r.h));
                        }
                        min_y = min_y.min(self.height);
                        max_y = max_y.min(self.height);
                        if max_y > min_y {
                            (min_y, max_y - min_y)
                        } else {
                            (0, self.height)
                        }
                    };
                    (bgra.data.as_ptr(), bgra.stride, dy, dh)
                } else {
                    scale_bgra(
                        &bgra.data,
                        bgra.width,
                        bgra.height,
                        bgra.stride,
                        &mut self.scratch_bgra,
                        self.width,
                        self.height,
                    );
                    (self.scratch_bgra.as_ptr(), self.width * 4, 0, self.height)
                }
            }
            (NativeImage::Cpu(cpu), None) => {
                let mut tmp = Vec::new();
                nv12_to_bgra(cpu, &mut tmp);
                if cpu.width == self.width && cpu.height == self.height {
                    self.scratch_bgra = tmp;
                } else {
                    scale_bgra(
                        &tmp,
                        cpu.width,
                        cpu.height,
                        cpu.width * 4,
                        &mut self.scratch_bgra,
                        self.width,
                        self.height,
                    );
                }
                (self.scratch_bgra.as_ptr(), self.width * 4, 0, self.height)
            }
            (NativeImage::Gpu(_), None) => unreachable!("handled above"),
        };

        let force_idr_flag = i32::from(opts.force_key || self.force_idr);
        // Force full-frame upload on IDR or RFI recovery so GPU surface is always clean.
        let (dirty_y, dirty_h) = if force_idr_flag != 0 || self.recovery_pending {
            (0, self.height)
        } else {
            (dirty_y, dirty_h)
        };
        let mut out_len = 0u32;
        let mut out_key = 0i32;

        let rc = unsafe {
            nexa_nvenc_encode_bgra(
                self.handle,
                ptr,
                stride,
                dirty_y,
                dirty_h,
                frame_id,
                force_idr_flag,
                self.bs_buf.as_mut_ptr(),
                self.bs_buf.len() as u32,
                &mut out_len,
                &mut out_key,
            )
        };
        if rc == -12 && out_len > self.bs_buf.len() as u32 {
            // Output buffer too small for giant IDR: grow and force IDR on retry.
            self.bs_buf.resize((out_len as usize).saturating_add(1 << 20), 0);
            self.force_idr = true;
            return Err(MediaError::FrameDropped);
        }
        if rc != 0 {
            return Err(MediaError::Os {
                what: "nexa_nvenc_encode_bgra",
                status: rc,
            });
        }

        self.force_idr = false;
        out.clear();
        out.extend_from_slice(&self.bs_buf[..out_len as usize]);
        let recovery_point = std::mem::take(&mut self.recovery_pending) || out_key != 0;
        Ok(EncodedMeta {
            frame_id,
            key: out_key != 0,
            recovery_point,
        })
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        let rc = unsafe { nexa_nvenc_set_bitrate(self.handle, bps.max(100_000)) };
        if rc != 0 {
            return Err(MediaError::Os {
                what: "nexa_nvenc_set_bitrate",
                status: rc,
            });
        }
        Ok(())
    }

    fn invalidate_from(&mut self, first_lost: FrameId) -> Result<Recovery> {
        if self.caps.rfi {
            let rc = unsafe { nexa_nvenc_invalidate_ref(self.handle, first_lost) };
            if rc == 0 {
                self.recovery_pending = true;
                return Ok(Recovery::RefInvalidated);
            }
        }
        self.force_idr = true;
        self.recovery_pending = true;
        Ok(Recovery::Idr)
    }

    fn on_frame_acked(&mut self, _frame: FrameId) {}

    fn force_idr(&mut self) {
        self.force_idr = true;
    }
}

#[derive(Clone, Debug)]
pub struct NvencProbeResult {
    pub caps: Caps,
    pub selected_cuda_pci: Option<String>,
    pub skip_reason: Option<String>,
}

/// Real-frame NVENC capability probe returning codecs, selected CUDA PCI bus ID,
/// and exact skip reason if unavailable or failed.
pub fn probe_detailed() -> NvencProbeResult {
    static PROBED: OnceLock<NvencProbeResult> = OnceLock::new();
    PROBED
        .get_or_init(|| {
            let mut encode = Vec::new();
            let mut any_rfi = false;
            let mut selected_cuda_pci: Option<String> = None;
            let mut last_err: Option<String> = None;

            if !NvencEncoder::available() {
                return NvencProbeResult {
                    caps: Caps {
                        encode: Vec::new(),
                        decode: Vec::new(),
                        rfi: false,
                        ltr: false,
                        max_fps: 120,
                        max_streams: 0,
                    },
                    selected_cuda_pci: None,
                    skip_reason: Some(
                        "libcuda.so.1 / libnvidia-encode.so.1 not loadable (no proprietary NVIDIA driver)"
                            .into(),
                    ),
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
            let mut out = Vec::new();
            for (codec, chroma) in candidates {
                let cfg = EncoderConfig {
                    codec,
                    chroma,
                    mode: Mode::Office,
                    width: 256,
                    height: 256,
                    fps: 60,
                    bitrate_bps: 4_000_000,
                };
                match NvencEncoder::new(cfg) {
                    Ok(mut enc) => {
                        if selected_cuda_pci.is_none() && !enc.pci_bus_id().is_empty() {
                            selected_cuda_pci = Some(enc.pci_bus_id().to_owned());
                        }
                        if enc
                            .encode(&sample, 0, EncodeOpts { force_key: true }, &mut out)
                            .is_ok()
                            && !out.is_empty()
                        {
                            any_rfi |= enc.caps().rfi;
                            encode.push(CodecCap {
                                codec: codec as i32,
                                chroma: chroma as i32,
                                max_w: 4096,
                                max_h: 2304,
                            });
                        }
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }

            let skip_reason = if encode.is_empty() {
                Some(last_err.unwrap_or_else(|| {
                    "NVENC libraries loaded but 1-frame encode probe produced no supported codec"
                        .into()
                }))
            } else {
                None
            };

            NvencProbeResult {
                caps: Caps {
                    encode,
                    decode: Vec::new(),
                    rfi: any_rfi,
                    ltr: false,
                    max_fps: 120,
                    max_streams: 0,
                },
                selected_cuda_pci,
                skip_reason,
            }
        })
        .clone()
}

/// Real-frame capability probe (§3.5): tries encoding one real frame per codec/chroma.
pub fn probe_caps() -> Caps {
    probe_detailed().caps
}
