//! Pure-Rust Linux BGRA frame data types and bounded buffer pooling.
//!
//! Kept outside the `linux-desktop` Cargo feature so crates like `nexa-web` and
//! `nexa-term-host` can reference `NativeImage::Bgra` on Linux without pulling in
//! PipeWire, libspa, zbus, or NVENC FFI dependencies.

use std::ops::{Deref, DerefMut};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering::Relaxed},
};

/// Process-wide monotonic content-epoch generator for Linux BGRA/GPU frames (base and
/// cursor-blended alike) so encoders can safely use `content_epoch` as a unique pixel
/// identity without collisions across PipeWire, `ext-image-copy-capture`, or cursor overlays.
pub fn next_content_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

/// Maximum number of reusable frame buffers retained per pool.
const DEFAULT_POOL_CAPACITY: usize = 4;

#[derive(Default)]
struct PoolInner {
    free: Vec<Vec<u8>>,
    max_slots: usize,
}

/// Bounded pool of reusable pixel buffers that eliminates per-frame heap allocation
/// on the Linux CPU / MemFd capture path.
#[derive(Clone)]
pub struct FramePool {
    inner: Arc<Mutex<PoolInner>>,
}

impl Default for FramePool {
    fn default() -> Self {
        Self::new(DEFAULT_POOL_CAPACITY)
    }
}

impl FramePool {
    pub fn new(max_slots: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolInner {
                free: Vec::with_capacity(max_slots),
                max_slots: max_slots.max(1),
            })),
        }
    }

    /// Acquires a buffer of exactly `len` bytes, reusing an existing allocation when available.
    pub fn acquire(&self, len: usize) -> FrameBuf {
        let mut buf = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.free.pop().unwrap_or_default()
        };
        if buf.len() != len {
            buf.resize(len, 0);
        }
        FrameBuf {
            data: buf,
            pool: Some(Arc::clone(&self.inner)),
        }
    }

    /// Acquires a buffer initialized by copying `src`.
    pub fn copy_from_slice(&self, src: &[u8]) -> FrameBuf {
        let mut buf = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.free.pop().unwrap_or_default()
        };
        buf.clear();
        buf.extend_from_slice(src);
        FrameBuf {
            data: buf,
            pool: Some(Arc::clone(&self.inner)),
        }
    }

    /// Number of buffers currently resting in the pool (for tests and diagnostics).
    #[cfg(test)]
    pub fn idle_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).free.len()
    }
}

/// Owned byte buffer that returns its backing `Vec<u8>` to its [`FramePool`] on drop.
pub struct FrameBuf {
    data: Vec<u8>,
    pool: Option<Arc<Mutex<PoolInner>>>,
}

impl FrameBuf {
    pub fn owned(data: Vec<u8>) -> Self {
        Self { data, pool: None }
    }
}

impl From<Vec<u8>> for FrameBuf {
    fn from(data: Vec<u8>) -> Self {
        Self::owned(data)
    }
}

impl Clone for FrameBuf {
    fn clone(&self) -> Self {
        if let Some(pool) = &self.pool {
            let mut buf = {
                let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
                g.free.pop().unwrap_or_default()
            };
            buf.clear();
            buf.extend_from_slice(&self.data);
            Self {
                data: buf,
                pool: Some(Arc::clone(pool)),
            }
        } else {
            Self {
                data: self.data.clone(),
                pool: None,
            }
        }
    }
}

impl Deref for FrameBuf {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl DerefMut for FrameBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl AsRef<[u8]> for FrameBuf {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for FrameBuf {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::take(&mut self.data);
            if buf.capacity() > 0 {
                let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
                if g.free.len() < g.max_slots {
                    g.free.push(buf);
                }
            }
        }
    }
}

/// A refcounted BGRA/BGRx desktop surface copied out of PipeWire before returning `pw_buffer`.
#[derive(Clone)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Monotonic counter incremented only on genuinely new desktop content (not repeats).
    pub content_epoch: u64,
    pub data: FrameBuf,
}

impl BgraFrame {
    pub fn from_vec(width: u32, height: u32, stride: u32, content_epoch: u64, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            stride,
            content_epoch,
            data: FrameBuf::owned(data),
        }
    }
}

/// GPU surface backend tag for owned Linux zero-copy surfaces carried through `Fanout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuSurfaceBackend {
    Cuda,
    Vaapi,
}

/// Pure-Rust trait handle for an **owned, refcounted** GPU surface (CUDA device buffer or
/// VA-API surface) copied synchronously inside PipeWire's `process` callback before returning
/// `pw_buffer`.
///
/// Kept outside `linux-desktop` so `nexa-web` can perform a 1-shot idle D->H readback via
/// `readback_bgra()` without linking PipeWire, CUDA, EGL, or libva.
pub trait GpuSurfaceOps: Send + Sync {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn content_epoch(&self) -> u64;
    fn backend(&self) -> GpuSurfaceBackend;
    fn as_any(&self) -> &dyn std::any::Any;
    /// Performs a 1-shot D->H readback into an owned [`BgraFrame`] (used by `nexa-web`
    /// idle 4:4:4 tile refinement or cross-GPU/software fallback).
    fn readback_bgra(&self) -> crate::Result<Arc<BgraFrame>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_pool_recycles_allocations_up_to_cap() {
        let pool = FramePool::new(2);
        let b1 = pool.copy_from_slice(&[1u8; 64]);
        let ptr1 = b1.as_ptr();
        let b2 = pool.copy_from_slice(&[2u8; 64]);
        let b3 = pool.copy_from_slice(&[3u8; 64]);
        assert_eq!(pool.idle_count(), 0);
        drop(b1);
        assert_eq!(pool.idle_count(), 1);
        drop(b2);
        assert_eq!(pool.idle_count(), 2);
        drop(b3);
        // Capped at 2 slots.
        assert_eq!(pool.idle_count(), 2);

        let reused1 = pool.copy_from_slice(&[9u8; 64]);
        let reused2 = pool.copy_from_slice(&[8u8; 64]);
        assert!(reused1.as_ptr() == ptr1 || reused2.as_ptr() == ptr1);
        assert_eq!(reused1[0], 9);
        assert_eq!(reused2[0], 8);
    }
}
