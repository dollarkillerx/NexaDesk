//! Safe in-callback Linux DMA-BUF zero-copy import (`SPA_META_SyncTimeline` + headless
//! `EGL_PLATFORM_DEVICE_EXT` / `cuGraphicsEGLRegisterImage`) and owned pooled GPU surfaces.
//!
//! Hard safety invariants:
//! - Borrowed PipeWire `pw_buffer` DMA-BUF fds NEVER escape PipeWire's `process` callback
//!   and NEVER cross `Fanout`.
//! - On NVIDIA proprietary drivers, `SPA_META_SyncTimeline` is **mandatory** and the
//!   compositor's DRM render node PCI bus ID MUST match the selected CUDA device PCI bus ID
//!   (Optimus hybrid-GPU mismatches lock cleanly to `FramePool` MemFd once at startup).
//! - Any first-frame import failure locks permanently to `FramePool` MemFd for the process
//!   lifetime — zero runtime thrashing.

use std::any::Any;
use std::ffi::{CString, c_char, c_int, c_void};
use std::sync::{Arc, Mutex};

use super::encode::EncoderKind;
use crate::{
    MediaError, Result,
    frame::{BgraFrame, GpuSurfaceBackend, GpuSurfaceOps},
};

const MAX_GPU_POOL_SLOTS: usize = 4;
const SYNCOBJ_WAIT_TIMEOUT_NS: u64 = 50_000_000; // 50 ms bounded wait

unsafe extern "C" {
    fn nexa_syncobj_timeline_wait(
        drm_fd: c_int,
        syncobj_fd: c_int,
        point: u64,
        timeout_ns: u64,
    ) -> c_int;
    fn nexa_syncobj_timeline_signal(drm_fd: c_int, syncobj_fd: c_int, point: u64) -> c_int;

    fn nexa_egl_cuda_open(
        pci_bus_id: *const c_char,
        drm_render_path: *const c_char,
    ) -> *mut c_void;
    fn nexa_egl_cuda_drm_fd(ptr: *mut c_void) -> c_int;
    fn nexa_egl_cuda_query_modifiers(
        ptr: *mut c_void,
        drm_fourcc: u32,
        out_mods: *mut u64,
        max_mods: c_int,
    ) -> c_int;
    fn nexa_egl_cuda_alloc_bgra(
        ptr: *mut c_void,
        width: u32,
        height: u32,
        out_dev_ptr: *mut u64,
        out_pitch: *mut u32,
    ) -> c_int;
    fn nexa_egl_cuda_free_bgra(ptr: *mut c_void, dev_ptr: u64);
    fn nexa_egl_cuda_import_copy(
        ptr: *mut c_void,
        dmabuf_fd: c_int,
        drm_fourcc: u32,
        width: u32,
        height: u32,
        src_pitch: u32,
        src_offset: u32,
        modifier: u64,
        dst_dev_ptr: u64,
        dst_pitch: u32,
    ) -> c_int;
    fn nexa_egl_cuda_download_bgra(
        ptr: *mut c_void,
        src_dev_ptr: u64,
        src_pitch: u32,
        width: u32,
        height: u32,
        dst_host: *mut u8,
        dst_stride: u32,
    ) -> c_int;
    fn nexa_egl_cuda_close(ptr: *mut c_void);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DmaBufDecision {
    AllowGpuZeroCopy {
        require_sync_timeline: bool,
    },
    LockToMemFd {
        reason: String,
    },
}

/// Pure policy check deciding whether a PipeWire stream may use in-callback DMA-BUF
/// GPU zero-copy or MUST lock to `FramePool` MemFd.
pub fn decide_dmabuf_mode(
    encoder: EncoderKind,
    render_node_pci: Option<&str>,
    selected_cuda_pci: Option<&str>,
    has_sync_timeline: bool,
    disabled_by_env: bool,
) -> DmaBufDecision {
    if disabled_by_env {
        return DmaBufDecision::LockToMemFd {
            reason: "disabled by NEXA_LINUX_ZEROCOPY=0".into(),
        };
    }

    match encoder {
        EncoderKind::OpenH264 => DmaBufDecision::LockToMemFd {
            reason: "software OpenH264 encoder uses CPU FramePool MemFd".into(),
        },
        EncoderKind::Nvenc => {
            let (Some(rpci), Some(cpci)) = (render_node_pci, selected_cuda_pci) else {
                return DmaBufDecision::LockToMemFd {
                    reason: "NVIDIA DMA-BUF zero-copy requires known compositor render PCI and CUDA PCI IDs".into(),
                };
            };
            if !rpci.eq_ignore_ascii_case(cpci) {
                return DmaBufDecision::LockToMemFd {
                    reason: format!(
                        "Optimus/hybrid-GPU mismatch (compositor render PCI {rpci} != CUDA PCI {cpci}); locked to FramePool MemFd"
                    ),
                };
            }
            if !has_sync_timeline {
                return DmaBufDecision::LockToMemFd {
                    reason: "NVIDIA proprietary driver requires SPA_META_SyncTimeline on DMA-BUF streams; locked to FramePool MemFd".into(),
                };
            }
            DmaBufDecision::AllowGpuZeroCopy {
                require_sync_timeline: true,
            }
        }
        EncoderKind::Vaapi => {
            // Mesa / Intel iHD VA-API accepts implicit DMA-BUF sync as well as SyncTimeline.
            DmaBufDecision::AllowGpuZeroCopy {
                require_sync_timeline: false,
            }
        }
    }
}

/// Optional explicit sync timeline fds & points attached to a PipeWire `pw_buffer`.
#[derive(Clone, Copy, Debug)]
pub struct SyncTimelineInfo {
    pub acquire_fd: i32,
    pub acquire_point: u64,
    pub release_fd: i32,
    pub release_point: u64,
}

struct EglCudaShared {
    handle: *mut c_void,
    pci_bus_id: String,
    pool: Mutex<Vec<PooledCudaSlot>>,
}

struct PooledCudaSlot {
    dev_ptr: u64,
    pitch: u32,
    width: u32,
    height: u32,
}

// SAFETY: CUDA primary context is pushed/popped around every FFI call, and pool mutations
// are guarded by `Mutex`.
unsafe impl Send for EglCudaShared {}
unsafe impl Sync for EglCudaShared {}

impl Drop for EglCudaShared {
    fn drop(&mut self) {
        let slots = std::mem::take(&mut *self.pool.lock().unwrap_or_else(|e| e.into_inner()));
        for s in slots {
            unsafe { nexa_egl_cuda_free_bgra(self.handle, s.dev_ptr) };
        }
        if !self.handle.is_null() {
            unsafe { nexa_egl_cuda_close(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Owned, refcounted CUDA BGRA device surface copied synchronously inside PipeWire's
/// `process` callback. Safe to carry across `Fanout` to multiple viewers and idle refiners;
/// returns its device allocation to the bounded pool on drop.
pub struct OwnedCudaSurface {
    ctx: Arc<EglCudaShared>,
    dev_ptr: u64,
    pitch: u32,
    width: u32,
    height: u32,
    content_epoch: u64,
}

impl OwnedCudaSurface {
    pub fn dev_ptr(&self) -> u64 {
        self.dev_ptr
    }

    pub fn pitch(&self) -> u32 {
        self.pitch
    }

    pub fn pci_bus_id(&self) -> &str {
        &self.ctx.pci_bus_id
    }
}

impl Drop for OwnedCudaSurface {
    fn drop(&mut self) {
        if self.dev_ptr == 0 {
            return;
        }
        let mut pool = self.ctx.pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_GPU_POOL_SLOTS {
            pool.push(PooledCudaSlot {
                dev_ptr: self.dev_ptr,
                pitch: self.pitch,
                width: self.width,
                height: self.height,
            });
        } else {
            drop(pool);
            unsafe { nexa_egl_cuda_free_bgra(self.ctx.handle, self.dev_ptr) };
        }
        self.dev_ptr = 0;
    }
}

impl GpuSurfaceOps for OwnedCudaSurface {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn content_epoch(&self) -> u64 {
        self.content_epoch
    }

    fn backend(&self) -> GpuSurfaceBackend {
        GpuSurfaceBackend::Cuda
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn readback_bgra(&self) -> Result<Arc<BgraFrame>> {
        let stride = self
            .width
            .checked_mul(4)
            .ok_or_else(|| MediaError::Other("GPU readback stride overflow".into()))?;
        let total = (stride as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| MediaError::Other("GPU readback size overflow".into()))?;
        let mut host = vec![0u8; total];
        let rc = unsafe {
            nexa_egl_cuda_download_bgra(
                self.ctx.handle,
                self.dev_ptr,
                self.pitch,
                self.width,
                self.height,
                host.as_mut_ptr(),
                stride,
            )
        };
        if rc != 0 {
            return Err(MediaError::Os {
                what: "nexa_egl_cuda_download_bgra",
                status: rc,
            });
        }
        Ok(Arc::new(BgraFrame::from_vec(
            self.width,
            self.height,
            stride,
            self.content_epoch,
            host,
        )))
    }
}

/// In-callback synchronous EGL-CUDA DMA-BUF importer bound strictly to one GPU PCI bus ID.
pub struct EglCudaImporter {
    ctx: Arc<EglCudaShared>,
}

impl EglCudaImporter {
    pub fn open(pci_bus_id: &str, drm_render_path: &str) -> Result<Self> {
        let c_pci = CString::new(pci_bus_id)
            .map_err(|_| MediaError::Other("invalid PCI bus ID".into()))?;
        let c_drm = CString::new(drm_render_path)
            .map_err(|_| MediaError::Other("invalid DRM render path".into()))?;
        let handle = unsafe { nexa_egl_cuda_open(c_pci.as_ptr(), c_drm.as_ptr()) };
        if handle.is_null() {
            return Err(MediaError::Unsupported(
                "headless EGL_PLATFORM_DEVICE_EXT + CUDA interop unavailable for this PCI device",
            ));
        }
        Ok(Self {
            ctx: Arc::new(EglCudaShared {
                handle,
                pci_bus_id: pci_bus_id.to_owned(),
                pool: Mutex::new(Vec::with_capacity(MAX_GPU_POOL_SLOTS)),
            }),
        })
    }

    /// Queries DRM format modifiers supported by this headless EGLDisplay for `drm_fourcc`.
    /// Always ensures `DRM_FORMAT_MOD_LINEAR` (0) is present as a safe fallback.
    pub fn query_modifiers(&self, drm_fourcc: u32) -> Vec<u64> {
        let mut buf = [0u64; 64];
        let n = unsafe {
            nexa_egl_cuda_query_modifiers(
                self.ctx.handle,
                drm_fourcc,
                buf.as_mut_ptr(),
                buf.len() as c_int,
            )
        };
        let mut mods: Vec<u64> = if n > 0 {
            buf[..(n as usize).min(buf.len())].to_vec()
        } else {
            Vec::new()
        };
        if !mods.contains(&0u64) {
            mods.push(0u64); // DRM_FORMAT_MOD_LINEAR
        }
        mods
    }

    /// Signals a PipeWire `SPA_META_SyncTimeline` release point directly (e.g. when discarding
    /// an in-flight DMA-BUF frame after locking the stream back to MemFd).
    pub fn signal_release(&self, tl: SyncTimelineInfo) {
        let drm_fd = unsafe { nexa_egl_cuda_drm_fd(self.ctx.handle) };
        if drm_fd >= 0 && tl.release_fd >= 0 {
            let _ = unsafe { nexa_syncobj_timeline_signal(drm_fd, tl.release_fd, tl.release_point) };
        }
    }

    fn acquire_slot(&self, width: u32, height: u32) -> Result<(u64, u32)> {
        {
            let mut pool = self.ctx.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = pool
                .iter()
                .position(|s| s.width == width && s.height == height)
            {
                let slot = pool.swap_remove(pos);
                return Ok((slot.dev_ptr, slot.pitch));
            }
        }
        let mut dev_ptr: u64 = 0;
        let mut pitch: u32 = 0;
        let rc = unsafe {
            nexa_egl_cuda_alloc_bgra(self.ctx.handle, width, height, &mut dev_ptr, &mut pitch)
        };
        if rc != 0 || dev_ptr == 0 {
            return Err(MediaError::Os {
                what: "nexa_egl_cuda_alloc_bgra",
                status: rc,
            });
        }
        Ok((dev_ptr, pitch))
    }

    /// Synchronously imports `dmabuf_fd`, waits acquire syncobj if provided, copies GPU->GPU
    /// into an owned pooled [`OwnedCudaSurface`], unregisters/destroys EGLImage, and signals
    /// release syncobj before returning so `pw_buffer` can be immediately requeued.
    #[allow(clippy::too_many_arguments)]
    pub fn import_in_callback(
        &self,
        dmabuf_fd: i32,
        drm_fourcc: u32,
        width: u32,
        height: u32,
        src_pitch: u32,
        src_offset: u32,
        modifier: u64,
        content_epoch: u64,
        timeline: Option<SyncTimelineInfo>,
    ) -> Result<Arc<dyn GpuSurfaceOps>> {
        struct SyncReleaseGuard {
            drm_fd: i32,
            timeline: Option<SyncTimelineInfo>,
        }
        impl Drop for SyncReleaseGuard {
            fn drop(&mut self) {
                if let Some(tl) = self.timeline
                    && self.drm_fd >= 0
                    && tl.release_fd >= 0
                {
                    let _ = unsafe {
                        nexa_syncobj_timeline_signal(self.drm_fd, tl.release_fd, tl.release_point)
                    };
                }
            }
        }

        let drm_fd = unsafe { nexa_egl_cuda_drm_fd(self.ctx.handle) };
        // Always signal the release timeline point before returning (even if acquire wait,
        // allocation, or EGL/CUDA import fails) so the compositor producer never stalls.
        let _release_guard = SyncReleaseGuard { drm_fd, timeline };

        if let Some(tl) = timeline
            && drm_fd >= 0
            && tl.acquire_fd >= 0
        {
            let wrc = unsafe {
                nexa_syncobj_timeline_wait(
                    drm_fd,
                    tl.acquire_fd,
                    tl.acquire_point,
                    SYNCOBJ_WAIT_TIMEOUT_NS,
                )
            };
            if wrc != 0 {
                return Err(MediaError::Os {
                    what: "nexa_syncobj_timeline_wait",
                    status: wrc,
                });
            }
        }

        let (dev_ptr, pitch) = self.acquire_slot(width, height)?;
        let rc = unsafe {
            nexa_egl_cuda_import_copy(
                self.ctx.handle,
                dmabuf_fd,
                drm_fourcc,
                width,
                height,
                src_pitch,
                src_offset,
                modifier,
                dev_ptr,
                pitch,
            )
        };

        if rc != 0 {
            unsafe { nexa_egl_cuda_free_bgra(self.ctx.handle, dev_ptr) };
            return Err(MediaError::Os {
                what: "nexa_egl_cuda_import_copy",
                status: rc,
            });
        }

        Ok(Arc::new(OwnedCudaSurface {
            ctx: Arc::clone(&self.ctx),
            dev_ptr,
            pitch,
            width,
            height,
            content_epoch,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_requires_same_pci_and_sync_timeline() {
        // Optimus hybrid mismatch (e.g. Hawk Intel i915 0000:00:02.0 + RTX 0000:85:00.0) -> LockToMemFd
        let optimus = decide_dmabuf_mode(
            EncoderKind::Nvenc,
            Some("0000:00:02.0"),
            Some("0000:85:00.0"),
            true,
            false,
        );
        assert!(matches!(optimus, DmaBufDecision::LockToMemFd { .. }));

        // Same PCI, missing SPA_META_SyncTimeline -> LockToMemFd (mandatory on NVIDIA)
        let no_sync = decide_dmabuf_mode(
            EncoderKind::Nvenc,
            Some("0000:85:00.0"),
            Some("0000:85:00.0"),
            false,
            false,
        );
        assert!(matches!(no_sync, DmaBufDecision::LockToMemFd { .. }));

        // Same PCI + SPA_META_SyncTimeline -> AllowGpuZeroCopy
        let ok = decide_dmabuf_mode(
            EncoderKind::Nvenc,
            Some("0000:85:00.0"),
            Some("0000:85:00.0"),
            true,
            false,
        );
        assert_eq!(
            ok,
            DmaBufDecision::AllowGpuZeroCopy {
                require_sync_timeline: true
            }
        );
    }

    #[test]
    fn vaapi_allows_implicit_sync_and_openh264_locks_to_memfd() {
        let va = decide_dmabuf_mode(
            EncoderKind::Vaapi,
            Some("0000:00:02.0"),
            None,
            false,
            false,
        );
        assert_eq!(
            va,
            DmaBufDecision::AllowGpuZeroCopy {
                require_sync_timeline: false
            }
        );

        let sw = decide_dmabuf_mode(
            EncoderKind::OpenH264,
            Some("0000:00:02.0"),
            None,
            true,
            false,
        );
        assert!(matches!(sw, DmaBufDecision::LockToMemFd { .. }));
    }

    /// Live single-GPU NVIDIA RTX DMA-BUF zero-copy test:
    /// 1. Opens real NVIDIA DRM render node (`/dev/dri/renderD129`, PCI `0000:85:00.0`).
    /// 2. Allocates a real NVIDIA DMA-BUF via `dlopen("libgbm.so.1")` (`GBM_FORMAT_XRGB8888`),
    ///    paints a deterministic checkerboard pattern, and exports its DMA-BUF fd.
    /// 3. Runs `EglCudaImporter::import_in_callback()` (`EGL_PLATFORM_DEVICE_EXT` +
    ///    `eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT)` + `cuGraphicsEGLRegisterImage` +
    ///    GPU->GPU `cuMemcpy2D` into an owned pooled `OwnedCudaSurface`).
    /// 4. Verifies 1-shot D->H `readback_bgra()` matches the checkerboard pixels exactly.
    /// 5. Encodes `NativeImage::Gpu` directly via `NvencEncoder` zero-copy `CUdeviceptr`
    ///    for HEVC 4:4:4 and H.264 4:2:0 and validates both streams with `ffmpeg -v error`.
    #[test]
    #[ignore]
    fn live_nvidia_egl_cuda_zerocopy_and_nvenc() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::process::Command;
        use std::ptr;
        use std::time::Instant;

        use nexa_wire::control::{Chroma, Codec, Mode};

        use crate::linux::encode::NvencEncoder;
        use crate::{CapturedFrame, EncodeOpts, Encoder, EncoderConfig, NativeImage};

        let drm_path = std::env::var("NEXA_TEST_NV_DRM")
            .unwrap_or_else(|_| "/dev/dri/renderD129".to_owned());
        let pci = std::env::var("NEXA_TEST_NV_PCI")
            .unwrap_or_else(|_| "0000:85:00.0".to_owned());

        let importer = EglCudaImporter::open(&pci, &drm_path)
            .expect("EglCudaImporter::open on NVIDIA RTX");
        eprintln!("[live-dmabuf] EglCudaImporter opened cleanly for {pci} ({drm_path})");

        // Allocate a real linear NVIDIA DMA-BUF via libgbm.so.1 on the NVIDIA render node.
        type PfnGbmCreateDevice = unsafe extern "C" fn(c_int) -> *mut c_void;
        type PfnGbmDeviceDestroy = unsafe extern "C" fn(*mut c_void);
        type PfnGbmBoCreate =
            unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
        type PfnGbmBoDestroy = unsafe extern "C" fn(*mut c_void);
        type PfnGbmBoGetFd = unsafe extern "C" fn(*mut c_void) -> c_int;
        type PfnGbmBoGetStride = unsafe extern "C" fn(*mut c_void) -> u32;
        type PfnGbmBoGetModifier = unsafe extern "C" fn(*mut c_void) -> u64;
        type PfnGbmBoMap = unsafe extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            u32,
            *mut u32,
            *mut *mut c_void,
        ) -> *mut c_void;
        type PfnGbmBoUnmap = unsafe extern "C" fn(*mut c_void, *mut c_void);

        let gbm_lib = unsafe {
            libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL)
        };
        assert!(!gbm_lib.is_null(), "libgbm.so.1 must be loadable");

        unsafe fn load_sym<T>(lib: *mut c_void, name: &std::ffi::CStr) -> T {
            let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
            assert!(!p.is_null(), "missing GBM symbol {name:?}");
            unsafe { std::mem::transmute_copy(&p) }
        }

        let gbm_create_device: PfnGbmCreateDevice =
            unsafe { load_sym(gbm_lib, c"gbm_create_device") };
        let gbm_device_destroy: PfnGbmDeviceDestroy =
            unsafe { load_sym(gbm_lib, c"gbm_device_destroy") };
        let gbm_bo_create: PfnGbmBoCreate = unsafe { load_sym(gbm_lib, c"gbm_bo_create") };
        let gbm_bo_destroy: PfnGbmBoDestroy = unsafe { load_sym(gbm_lib, c"gbm_bo_destroy") };
        let gbm_bo_get_fd: PfnGbmBoGetFd = unsafe { load_sym(gbm_lib, c"gbm_bo_get_fd") };
        let gbm_bo_get_stride: PfnGbmBoGetStride =
            unsafe { load_sym(gbm_lib, c"gbm_bo_get_stride") };
        let gbm_bo_get_modifier: PfnGbmBoGetModifier =
            unsafe { load_sym(gbm_lib, c"gbm_bo_get_modifier") };
        let gbm_bo_map: PfnGbmBoMap = unsafe { load_sym(gbm_lib, c"gbm_bo_map") };
        let gbm_bo_unmap: PfnGbmBoUnmap = unsafe { load_sym(gbm_lib, c"gbm_bo_unmap") };

        let c_drm = CString::new(drm_path.as_str()).unwrap();
        let raw_drm = unsafe { libc::open(c_drm.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        assert!(raw_drm >= 0, "open {drm_path} failed");
        let drm_file = unsafe { OwnedFd::from_raw_fd(raw_drm) };

        let gbm = unsafe { gbm_create_device(drm_file.as_raw_fd()) };
        assert!(!gbm.is_null(), "gbm_create_device failed on {drm_path}");

        const GBM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
        const GBM_BO_USE_RENDERING: u32 = 1 << 2;
        const GBM_BO_USE_WRITE: u32 = 1 << 3;
        const GBM_BO_USE_LINEAR: u32 = 1 << 4;
        const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

        let (w, h) = (1280u32, 720u32);
        let bo = unsafe {
            let b = gbm_bo_create(
                gbm,
                w,
                h,
                GBM_FORMAT_XRGB8888,
                GBM_BO_USE_LINEAR | GBM_BO_USE_WRITE | GBM_BO_USE_RENDERING,
            );
            if b.is_null() {
                gbm_bo_create(gbm, w, h, GBM_FORMAT_XRGB8888, GBM_BO_USE_LINEAR | GBM_BO_USE_WRITE)
            } else {
                b
            }
        };
        assert!(!bo.is_null(), "gbm_bo_create failed on NVIDIA render node");

        let mut map_stride: u32 = 0;
        let mut map_data: *mut c_void = ptr::null_mut();
        let mapped = unsafe {
            gbm_bo_map(
                bo,
                0,
                0,
                w,
                h,
                GBM_BO_TRANSFER_WRITE,
                &mut map_stride,
                &mut map_data,
            )
        };
        assert!(!mapped.is_null(), "gbm_bo_map failed");
        for y in 0..h {
            let row = unsafe {
                std::slice::from_raw_parts_mut(
                    (mapped as *mut u8).add((y * map_stride) as usize),
                    (w * 4) as usize,
                )
            };
            for x in 0..w {
                let off = (x * 4) as usize;
                if ((x / 32) + (y / 32)).is_multiple_of(2) {
                    // BGRA red
                    row[off] = 0x10;
                    row[off + 1] = 0x20;
                    row[off + 2] = 0xe0;
                    row[off + 3] = 0xff;
                } else {
                    // BGRA blue
                    row[off] = 0xd0;
                    row[off + 1] = 0x40;
                    row[off + 2] = 0x18;
                    row[off + 3] = 0xff;
                }
            }
        }
        unsafe { gbm_bo_unmap(bo, map_data) };

        let dmabuf_raw = unsafe { gbm_bo_get_fd(bo) };
        assert!(dmabuf_raw >= 0, "gbm_bo_get_fd failed");
        let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(dmabuf_raw) };
        let bo_stride = unsafe { gbm_bo_get_stride(bo) };
        let bo_mod = unsafe { gbm_bo_get_modifier(bo) };
        eprintln!(
            "[live-dmabuf] allocated NVIDIA GBM DMA-BUF fd={} {}x{} stride={} mod=0x{:016x}",
            dmabuf_fd.as_raw_fd(),
            w,
            h,
            bo_stride,
            bo_mod
        );

        // Synchronous in-callback EGL-CUDA GPU->GPU import into owned pooled CUDA surface.
        let t0 = Instant::now();
        let gpu_surf = importer
            .import_in_callback(
                dmabuf_fd.as_raw_fd(),
                GBM_FORMAT_XRGB8888,
                w,
                h,
                bo_stride,
                0,
                bo_mod,
                1,
                None,
            )
            .expect("EGL-CUDA import_in_callback on real NVIDIA DMA-BUF");
        let import_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[live-dmabuf] EGL-CUDA GPU->GPU import succeeded in {import_ms:.2} ms");

        // Close DMA-BUF & GBM BO immediately (proving OwnedCudaSurface is 100% independent!).
        drop(dmabuf_fd);
        unsafe {
            gbm_bo_destroy(bo);
            gbm_device_destroy(gbm);
            libc::dlclose(gbm_lib);
        }

        // Verify 1-shot D->H readback matches exact checkerboard pixels!
        let rb = gpu_surf.readback_bgra().expect("readback_bgra()");
        assert_eq!((rb.width, rb.height), (w, h));
        let p00 = &rb.data[0..4];
        let p32 = &rb.data[(32 * 4)..(32 * 4 + 4)];
        eprintln!("[live-dmabuf] readback pixel(0,0)={p00:?} pixel(32,0)={p32:?}");
        assert_eq!(&p00[0..3], &[0x10, 0x20, 0xe0]);
        assert_eq!(&p32[0..3], &[0xd0, 0x40, 0x18]);

        // Zero-copy NVENC encode from `NativeImage::Gpu` for both HEVC 4:4:4 and H.264 4:2:0!
        for (codec, chroma, ff_fmt) in [
            (Codec::Hevc, Chroma::Yuv444, "hevc"),
            (Codec::H264, Chroma::Yuv420, "h264"),
        ] {
            let mut enc = NvencEncoder::new(EncoderConfig {
                codec,
                chroma,
                mode: Mode::default(),
                width: w,
                height: h,
                fps: 60,
                bitrate_bps: 8_000_000,
            })
            .expect("NvencEncoder::new");

            let cap_frame = CapturedFrame {
                image: NativeImage::Gpu(Arc::clone(&gpu_surf)),
                captured_at: Instant::now(),
                dirty: Vec::new(),
            };
            let mut bs = Vec::new();
            let te = Instant::now();
            let m1 = enc
                .encode(&cap_frame, 1, EncodeOpts { force_key: true }, &mut bs)
                .expect("zero-copy NVENC IDR encode");
            let idr_len = bs.len();
            let mut p_bytes = Vec::new();
            let m2 = enc
                .encode(&cap_frame, 2, EncodeOpts::default(), &mut p_bytes)
                .expect("zero-copy NVENC P-frame encode");
            let enc_ms = te.elapsed().as_secs_f64() * 1000.0;
            bs.extend_from_slice(&p_bytes);
            assert!(m1.key && !m2.key && idr_len > 0 && !p_bytes.is_empty());
            eprintln!(
                "[live-dmabuf] zero-copy NVENC {codec:?} {chroma:?}: 2 frames in {enc_ms:.2} ms (IDR={idr_len} B, P={} B)",
                p_bytes.len()
            );

            // Validate bitstream with ffmpeg -v error!
            let tmp = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(tmp.path(), &bs).unwrap();
            let out = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-f",
                    ff_fmt,
                    "-i",
                    tmp.path().to_str().unwrap(),
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .expect("run ffmpeg");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stderr.trim().is_empty(),
                "ffmpeg decode failed for zero-copy {codec:?} {chroma:?}: {stderr}"
            );
            eprintln!("[live-dmabuf] ffmpeg decoded zero-copy {codec:?} {chroma:?} with 0 errors!");
        }
    }
}
