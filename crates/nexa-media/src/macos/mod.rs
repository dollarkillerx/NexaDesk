//! Apple backends: VideoToolbox and Metal on macOS and iOS; ScreenCaptureKit, the
//! encoder, audio and the cursor on macOS only (the iOS app is a viewer).

pub mod bitstream;
#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod caps;
mod decoder;
#[cfg(not(target_os = "macos"))]
mod decode_caps;
#[cfg(target_os = "macos")]
mod encoder;
#[cfg(target_os = "macos")]
mod opus;
#[cfg(target_os = "macos")]
mod audio_capture;
#[cfg(target_os = "macos")]
mod audio_output;
#[cfg(target_os = "macos")]
mod cursor;
mod present;
#[cfg(target_os = "macos")]
mod screenshot;
#[cfg(target_os = "macos")]
mod power;

#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
#[cfg(target_os = "macos")]
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
};

use crate::{CpuFrame, MediaError, Result};

#[cfg(target_os = "macos")]
pub use capture::{ScreenCapturer, has_screen_capture_permission};
#[cfg(target_os = "macos")]
pub use caps::{cached_caps, probe_caps, system_key};
pub use decoder::{DecoderOutput, VtDecoder};
#[cfg(not(target_os = "macos"))]
pub use decode_caps::decode_caps;
#[cfg(target_os = "macos")]
pub use encoder::VtEncoder;
#[cfg(target_os = "macos")]
pub use opus::{OpusDecoder, OpusEncoder};
#[cfg(target_os = "macos")]
pub use audio_capture::SystemAudioCapture;
#[cfg(target_os = "macos")]
pub use audio_output::{AudioOutputUnit, RenderFn};
#[cfg(target_os = "macos")]
pub use cursor::SystemCursorSource;
pub use present::{MetalPresenter, fit_viewport};
#[cfg(target_os = "macos")]
pub use screenshot::screenshot_rgba;
#[cfg(target_os = "macos")]
pub use power::{DisplayAwake, wake_and_wait, wake_display};

/// A retained CVPixelBuffer.
#[derive(Clone)]
pub struct PixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: CoreVideo buffers are reference counted thread-safely, and the only
// mutation this type exposes takes the buffer's base-address lock.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    pub(crate) fn from_retained(pb: CFRetained<CVPixelBuffer>) -> Self {
        Self(pb)
    }

    /// # Safety
    /// `ptr` must be a valid CVPixelBuffer, which this retains.
    pub(crate) unsafe fn retain(ptr: NonNull<CVPixelBuffer>) -> Self {
        Self(unsafe { CFRetained::retain(ptr) })
    }

    pub(crate) fn raw(&self) -> &CVPixelBuffer {
        &self.0
    }

    pub fn width(&self) -> u32 {
        CVPixelBufferGetWidth(&self.0) as u32
    }

    pub fn height(&self) -> u32 {
        CVPixelBufferGetHeight(&self.0) as u32
    }

    /// The CoreVideo FourCC, e.g. `420v`.
    pub fn pixel_format(&self) -> u32 {
        CVPixelBufferGetPixelFormatType(&self.0)
    }

    /// Whether the planes can be read through `lock_base_address`. GPU-compressed
    /// buffers (the default decoder output on Apple Silicon) cannot, and touching
    /// their base addresses crashes.
    pub fn is_cpu_readable(&self) -> bool {
        let f = self.pixel_format();
        f == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || f == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            || f == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
    }

    /// Verifies that a decoded `444v` pixel buffer preserves full-resolution 1-pixel
    /// alternating red/blue vertical stripes in its CbCr chroma plane (proving true
    /// 4:4:4 hardware decode rather than silent downsampling to 4:2:0).
    pub(crate) fn verify_444_chroma_stripes(&self) -> bool {
        if self.pixel_format() != kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange {
            return false;
        }
        let lock = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: format checked above; plane 1 is interleaved CbCr at full resolution.
        unsafe {
            if CVPixelBufferLockBaseAddress(&self.0, lock) != 0 {
                return false;
            }
            let y_w = CVPixelBufferGetWidthOfPlane(&self.0, 0);
            let y_h = CVPixelBufferGetHeightOfPlane(&self.0, 0);
            let c_w = CVPixelBufferGetWidthOfPlane(&self.0, 1);
            let c_h = CVPixelBufferGetHeightOfPlane(&self.0, 1);
            let c_stride = CVPixelBufferGetBytesPerRowOfPlane(&self.0, 1);
            let c_base = CVPixelBufferGetBaseAddressOfPlane(&self.0, 1) as *const u8;
            let ok = if c_base.is_null() || c_w != y_w || c_h != y_h || c_w < 64 || c_h < 64 || c_stride < c_w * 2 {
                false
            } else {
                let row = std::slice::from_raw_parts(c_base.add((c_h / 2) * c_stride), c_w * 2);
                let mut sum_diff = 0u64;
                let mut count = 0u64;
                for x in (16..(c_w - 16)).step_by(2) {
                    let cr0 = row[x * 2 + 1];
                    let cr1 = row[(x + 1) * 2 + 1];
                    sum_diff += u64::from(cr0.abs_diff(cr1));
                    count += 1;
                }
                count > 0 && (sum_diff / count) >= 60
            };
            CVPixelBufferUnlockBaseAddress(&self.0, lock);
            ok
        }
    }

    /// Every `step`-th luma sample in both directions, or `None` if the buffer is
    /// not CPU readable.
    pub fn sample_luma(&self, step: usize) -> Option<Vec<u8>> {
        if !self.is_cpu_readable() || step == 0 {
            return None;
        }
        let lock = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: format checked above; plane 0 stays locked while it is read.
        unsafe {
            if CVPixelBufferLockBaseAddress(&self.0, lock) != 0 {
                return None;
            }
            let base = CVPixelBufferGetBaseAddressOfPlane(&self.0, 0) as *const u8;
            let stride = CVPixelBufferGetBytesPerRowOfPlane(&self.0, 0);
            let width = CVPixelBufferGetWidthOfPlane(&self.0, 0);
            let height = CVPixelBufferGetHeightOfPlane(&self.0, 0);
            let mut out = Vec::with_capacity(width / step * (height / step + 1));
            if !base.is_null() {
                for y in (0..height).step_by(step) {
                    for x in (0..width).step_by(step) {
                        out.push(*base.add(y * stride + x));
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&self.0, lock);
            (!out.is_empty()).then_some(out)
        }
    }

    /// A `BGRA` buffer as straight RGBA, top row first, with its size. The screen is
    /// opaque, so alpha is set to full.
    pub fn bgra_to_rgba(&self) -> Result<(u32, u32, Vec<u8>)> {
        if self.pixel_format() != kCVPixelFormatType_32BGRA {
            return Err(MediaError::Unsupported("buffer is not BGRA"));
        }
        let lock = CVPixelBufferLockFlags::ReadOnly;
        let (w, h) = (self.width() as usize, self.height() as usize);
        // SAFETY: the format is checked, so the single plane is `h` rows of
        // `bytes_per_row` bytes while the buffer is locked; nothing is written to it.
        unsafe {
            os("CVPixelBufferLockBaseAddress", CVPixelBufferLockBaseAddress(&self.0, lock))?;
            let base = CVPixelBufferGetBaseAddress(&self.0) as *const u8;
            let stride = CVPixelBufferGetBytesPerRow(&self.0);
            let result = if base.is_null() || stride < w * 4 {
                Err(MediaError::Other("pixel buffer has no CPU mapping".into()))
            } else {
                let mut out = vec![0u8; w * h * 4];
                for y in 0..h {
                    let row = std::slice::from_raw_parts(base.add(y * stride), w * 4);
                    let dst = out[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0;
                    for (o, p) in dst.iter_mut().zip(row.as_chunks::<4>().0) {
                        *o = [p[2], p[1], p[0], 255];
                    }
                }
                Ok((w as u32, h as u32, out))
            };
            CVPixelBufferUnlockBaseAddress(&self.0, lock);
            result
        }
    }

    /// Runs `f` with mutable access to both NV12 planes as
    /// `(luma, luma_stride, chroma, chroma_stride)`. For synthetic sources.
    pub fn with_planes_mut<R>(
        &self,
        f: impl FnOnce(&mut [u8], usize, &mut [u8], usize) -> R,
    ) -> Result<R> {
        if !self.is_cpu_readable() {
            return Err(MediaError::Unsupported("buffer is not CPU readable"));
        }
        let lock = CVPixelBufferLockFlags::empty();
        // SAFETY: format checked above, so plane base addresses and sizes are
        // valid while the buffer is locked, and the two planes do not overlap.
        unsafe {
            os("CVPixelBufferLockBaseAddress", CVPixelBufferLockBaseAddress(&self.0, lock))?;
            let plane = |i| -> (*mut u8, usize, usize) {
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&self.0, i);
                let base = CVPixelBufferGetBaseAddressOfPlane(&self.0, i) as *mut u8;
                (base, stride, stride * CVPixelBufferGetHeightOfPlane(&self.0, i))
            };
            let (y, y_stride, y_len) = plane(0);
            let (uv, uv_stride, uv_len) = plane(1);
            let ret = if y.is_null() || uv.is_null() {
                Err(MediaError::Other("pixel buffer has no CPU mapping".into()))
            } else {
                Ok(f(
                    std::slice::from_raw_parts_mut(y, y_len),
                    y_stride,
                    std::slice::from_raw_parts_mut(uv, uv_len),
                    uv_stride,
                ))
            };
            CVPixelBufferUnlockBaseAddress(&self.0, lock);
            ret
        }
    }
}

/// A pool of IOSurface-backed, Metal-compatible 420v buffers, for synthetic
/// sources and for uploading `NativeImage::Cpu` frames.
pub struct Nv12Pool {
    pool: CFRetained<CVPixelBufferPool>,
    width: u32,
    height: u32,
}

// SAFETY: CVPixelBufferPool is thread-safe.
unsafe impl Send for Nv12Pool {}
unsafe impl Sync for Nv12Pool {}

impl Nv12Pool {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(MediaError::Other("zero-sized pool".into()));
        }
        // SAFETY: the keys are CoreVideo-provided statics and every value is the
        // CF type those keys expect.
        unsafe {
            let attrs = cf_dict(&[
                (
                    kCVPixelBufferPixelFormatTypeKey,
                    &number_i64(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i64),
                ),
                (kCVPixelBufferWidthKey, &number_i64(width as i64)),
                (kCVPixelBufferHeightKey, &number_i64(height as i64)),
                (kCVPixelBufferIOSurfacePropertiesKey, cf_dict(&[]).as_ref()),
                (kCVPixelBufferMetalCompatibilityKey, CFBoolean::new(true).as_ref()),
            ]);
            let mut out = ptr::null_mut();
            os(
                "CVPixelBufferPoolCreate",
                CVPixelBufferPool::create(None, None, Some(&attrs), NonNull::from(&mut out)),
            )?;
            let pool = NonNull::new(out)
                .map(|p| CFRetained::from_raw(p))
                .ok_or(MediaError::Other("CVPixelBufferPoolCreate returned null".into()))?;
            Ok(Self { pool, width, height })
        }
    }

    pub fn get(&self) -> Result<PixelBuffer> {
        let mut out = ptr::null_mut();
        // SAFETY: `out` is a valid out-parameter for the created buffer.
        unsafe {
            os(
                "CVPixelBufferPoolCreatePixelBuffer",
                CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut out)),
            )?;
            NonNull::new(out)
                .map(|p| PixelBuffer::from_retained(CFRetained::from_raw(p)))
                .ok_or(MediaError::Other("pixel buffer pool returned null".into()))
        }
    }

    /// Copies a tightly packed CPU frame into a fresh buffer.
    pub fn upload(&self, frame: &CpuFrame) -> Result<PixelBuffer> {
        if (frame.width, frame.height) != (self.width, self.height) {
            return Err(MediaError::Other("CpuFrame size does not match the pool".into()));
        }
        let w = frame.width as usize;
        let h = frame.height as usize;
        let uv_rows = h.div_ceil(2);
        let expected_uv = w.div_ceil(2) * 2 * uv_rows;
        if w == 0 || h == 0 || frame.y.len() < w * h || frame.uv.len() < expected_uv {
            return Err(MediaError::Other("CpuFrame planes do not match its size".into()));
        }
        let pb = self.get()?;
        let (uv_width, frame_h) = (w.div_ceil(2) * 2, h);
        pb.with_planes_mut(|y, y_stride, uv, uv_stride| {
            for (dst, src) in y.chunks_exact_mut(y_stride).zip(frame.y.chunks_exact(w)).take(frame_h) {
                dst[..w.min(y_stride)].copy_from_slice(&src[..w.min(y_stride)]);
            }
            for (dst, src) in uv.chunks_exact_mut(uv_stride).zip(frame.uv.chunks_exact(uv_width)).take(uv_rows) {
                dst[..uv_width.min(uv_stride)].copy_from_slice(&src[..uv_width.min(uv_stride)]);
            }
        })?;
        Ok(pb)
    }
}

pub(crate) const HEVC_444_FIXTURE: &[u8] = include_bytes!("hevc444_fixture.bin");

/// Probes hardware HEVC Main 4:4:4 decode using the embedded 160x128 vertical-stripe
/// Annex-B fixture, requiring hardware acceleration and verifying full-resolution chroma.
pub(crate) fn probe_hevc_444_hw_decode() -> bool {
    use nexa_wire::control::Codec;
    use objc2_core_media::kCMVideoCodecType_HEVC;
    use objc2_video_toolbox::VTIsHardwareDecodeSupported;
    use crate::{Decoder, FrameMeta, NativeImage};

    // SAFETY: plain codec capability query.
    if !unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) } {
        return false;
    }
    let Ok(mut decoder) = VtDecoder::new(Codec::Hevc, DecoderOutput::ProbeHardware444v) else {
        return false;
    };
    let Ok(frame) = decoder.decode(HEVC_444_FIXTURE, FrameMeta { frame_id: 0, capture_ts_us: 0 }) else {
        return false;
    };
    match frame.image {
        NativeImage::PixelBuffer(pb) => pb.verify_444_chroma_stripes(),
        _ => false,
    }
}

/// Converts an OS status into a `MediaError::Os`.
pub(crate) fn os(what: &'static str, status: i32) -> Result<()> {
    if status == 0 { Ok(()) } else { Err(MediaError::Os { what, status }) }
}

pub(crate) fn number_i64(v: i64) -> CFRetained<CFType> {
    // SAFETY: upcasting to CFType.
    unsafe { CFRetained::cast_unchecked(CFNumber::new_i64(v)) }
}

pub(crate) fn cf_dict(pairs: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary> {
    let keys: Vec<&CFString> = pairs.iter().map(|p| p.0).collect();
    let values: Vec<&CFType> = pairs.iter().map(|p| p.1).collect();
    // SAFETY: only the key and value type parameters are erased.
    unsafe { CFRetained::cast_unchecked(CFDictionary::<CFString, CFType>::from_slices(&keys, &values)) }
}

#[cfg(target_os = "macos")]
/// Looks up `key` in the attachments of the first sample. Returns null when
/// absent. `key` must be a pointer to a CFString-compatible object.
///
/// # Safety
/// The returned pointer is only valid for as long as `sample`.
pub(crate) unsafe fn sample_attachment(sample: &CMSampleBuffer, key: *const c_void) -> *const c_void {
    // SAFETY: the array, when present, holds one dictionary per sample.
    unsafe {
        let Some(array) = sample.sample_attachments_array(false) else { return ptr::null() };
        if array.is_empty() {
            return ptr::null();
        }
        let dict = array.value_at_index(0) as *const CFDictionary;
        if dict.is_null() { ptr::null() } else { (*dict).value(key) }
    }
}
