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
        let drm_fd = unsafe { nexa_egl_cuda_drm_fd(self.ctx.handle) };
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

        if let Some(tl) = timeline
            && drm_fd >= 0
            && tl.release_fd >= 0
        {
            let _ = unsafe { nexa_syncobj_timeline_signal(drm_fd, tl.release_fd, tl.release_point) };
        }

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
}
