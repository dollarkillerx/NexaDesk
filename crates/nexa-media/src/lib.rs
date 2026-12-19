//! Capture, encode, decode and present. See docs/DETAILED_DESIGN.md §2 and §6.
//!
//! The traits own their frames rather than borrowing as §2 sketched: on macOS a
//! captured frame is a retained CVPixelBuffer that outlives the capture callback.
//!
//! Encoded frames are always **Annex-B** with parameter sets in-band on key frames.
//! That is the one bitstream form NVENC, VideoToolbox's converted output and
//! browser decoders can all share.

use std::time::{Duration, Instant};

use nexa_wire::control::{Chroma, Codec, Mode};

pub mod caps_cache;
pub mod convert;
pub mod diag;
pub mod display_mode;
pub mod fanout;
pub mod layout;
pub mod sw_probe;
/// VideoToolbox and Metal; the capture and host parts only on macOS.
#[cfg(target_vendor = "apple")]
pub mod macos;
#[cfg(target_os = "linux")]
pub mod frame;
#[cfg(target_os = "linux")]
pub mod preflight;
#[cfg(all(target_os = "linux", feature = "linux-desktop"))]
pub mod linux;
#[cfg(all(test, not(target_vendor = "apple")))]
#[allow(dead_code)]
#[path = "macos/bitstream.rs"]
mod macos_bitstream_tests;
#[cfg(any(windows, test))]
mod resample;
#[cfg(windows)]
pub mod windows;

#[derive(Clone, Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{what}: OS status {status}")]
    Os { what: &'static str, status: i32 },
    #[error("{0}")]
    Other(String),
    #[error("not supported: {0}")]
    Unsupported(&'static str),
    /// The display cannot be captured for now but may come back by itself: on Windows,
    /// a secure desktop (a UAC prompt, the lock screen) that only SYSTEM may duplicate.
    #[error("unavailable for now: {0}")]
    Unavailable(String),
    /// A backend skipped this frame on purpose. Nothing was produced, the
    /// reference chain is intact, and the next frame can proceed normally.
    #[error("frame dropped")]
    FrameDropped,
    /// The encoder requires a full pipeline rebuild (for example, mid-session HW -> SW
    /// fallback so the host re-negotiates size and frame rate for the software tier).
    #[error("pipeline rebuild required: {0}")]
    NeedsRebuild(String),
}

pub type Result<T> = std::result::Result<T, MediaError>;

pub type FrameId = u32;

/// Has the system schedule the calling thread as time-critical media work: capture,
/// encode and send. On Windows that is MMCSS (`windows::media_thread`); elsewhere nothing
/// is needed.
pub fn media_thread() {
    #[cfg(windows)]
    windows::media_thread();
}

/// A platform image handle. Cheap to clone: it only retains the underlying surface.
#[derive(Clone)]
pub enum NativeImage {
    #[cfg(target_vendor = "apple")]
    PixelBuffer(macos::PixelBuffer),
    /// NV12 in video memory, for a hardware encoder on the same device.
    #[cfg(windows)]
    Texture(windows::GpuFrame),
    /// Refcounted BGRA desktop surface copied from PipeWire (Linux MemFd / FramePool).
    #[cfg(target_os = "linux")]
    Bgra(std::sync::Arc<frame::BgraFrame>),
    /// Owned, refcounted GPU surface copied synchronously inside PipeWire's callback
    /// (Linux zero-copy DMA-BUF -> CUDA/VA-API). Never holds a borrowed `pw_buffer`.
    #[cfg(target_os = "linux")]
    Gpu(std::sync::Arc<dyn frame::GpuSurfaceOps>),
    Cpu(std::sync::Arc<CpuFrame>),
}

/// Tightly packed planes, for synthetic sources and software paths.
#[derive(Clone, Debug)]
pub struct CpuFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

pub struct CapturedFrame {
    pub image: NativeImage,
    pub captured_at: Instant,
    /// Damage rectangles relative to the previous frame actually passed to this encoder.
    /// Empty means the entire frame is dirty. Callers that drop or fail to encode a
    /// captured frame must clear `dirty` on the next frame delivered to the encoder.
    pub dirty: Vec<Rect>,
}

pub enum CaptureEvent {
    Frame(CapturedFrame),
    /// Nothing new within the timeout.
    Idle,
    /// The encoder must be rebuilt.
    ModeChanged(DisplayMode),
    /// The capturer must be rebuilt.
    AccessLost,
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureConfig {
    pub display: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub show_cursor: bool,
    pub chroma: Chroma,
}

pub trait Capturer: Send {
    fn next(&mut self, timeout: Duration) -> Result<CaptureEvent>;
    /// Updates the capturer's target frame-rate cap in place without rebuilding the pipeline.
    fn set_fps(&mut self, _fps: u32) {}
}

/// Advances a capturer's fixed pacing grid after returning a real frame.
///
/// Grants one frame of burst credit after an idle gap (`> 2 * interval`) so an
/// interaction's small initial repaint (e.g. focus/hover) and its immediate content
/// frame both pass without sleeping while keeping sustained throughput capped at
/// `1 / interval`.
pub fn advance_capture_grid(next_at: Instant, wake: Instant, interval: Duration) -> Instant {
    if wake > next_at + interval * 2 {
        wake
    } else if wake > next_at + interval {
        wake + interval
    } else {
        next_at + interval
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub chroma: Chroma,
    pub mode: Mode,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EncoderCaps {
    pub rfi: bool,
    pub ltr: bool,
    pub dynamic_bitrate: bool,
    pub hardware: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EncodeOpts {
    pub force_key: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct EncodedMeta {
    pub frame_id: FrameId,
    pub key: bool,
    /// This frame is a loss-recovery point requested through `invalidate_from`.
    pub recovery_point: bool,
}

/// What `Encoder::invalidate_from` managed to arrange for the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    RefInvalidated,
    IntraRefresh,
    Idr,
}

pub trait Encoder: Send {
    fn caps(&self) -> EncoderCaps;
    /// Synchronous: on return `out` holds the frame as Annex-B.
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        frame_id: FrameId,
        opts: EncodeOpts,
        out: &mut Vec<u8>,
    ) -> Result<EncodedMeta>;
    fn set_bitrate(&mut self, bps: u32) -> Result<()>;
    /// Updates the effective capture/submit frame rate so software CBR encoders can preserve
    /// bits-per-frame when the host-wide CPU budget throttles FPS in place.
    fn set_fps(&mut self, _fps: u32) {}
    fn invalidate_from(&mut self, first_lost: FrameId) -> Result<Recovery>;
    /// The viewer confirmed this frame arrived complete. LTR backends use it; others ignore it.
    fn on_frame_acked(&mut self, frame: FrameId);
    fn force_idr(&mut self);
    /// A frame that came out after its own [`Encoder::encode`] returned: an asynchronous
    /// hardware encoder that took longer than it was waited for (that call said
    /// [`MediaError::FrameDropped`]). Each is a frame of its own, in order, and must be
    /// sent, as later frames refer to it. Callers ask after every encode until there is
    /// none, and while the screen is still, so none waits for the next change: taking
    /// only one output per encode, every late frame left the picture one frame further
    /// behind for the rest of the session (typing on a still screen showed up seconds
    /// late on Windows).
    fn take_ready(
        &mut self,
        _frame_id: FrameId,
        _out: &mut Vec<u8>,
    ) -> Result<Option<EncodedMeta>> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrameMeta {
    pub frame_id: FrameId,
    pub capture_ts_us: u32,
}

pub struct DecodedFrame {
    pub image: NativeImage,
    pub meta: FrameMeta,
}

pub trait Decoder: Send {
    /// `au` is one Annex-B access unit. May be fed non-key frames only after a key frame.
    fn decode(&mut self, au: &[u8], meta: FrameMeta) -> Result<DecodedFrame>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentMode {
    /// Office and balanced modes.
    Vsync,
    /// Game mode.
    Immediate,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PresentStat {
    pub present_call_us: u32,
}

/// Presents on the render thread after being attached to a native view on the UI thread.
pub trait Presenter: Send {
    fn resize(&mut self, width_px: u32, height_px: u32, scale: f32) -> Result<()>;
    fn set_mode(&mut self, mode: PresentMode) -> Result<()>;
    /// Waits up to `timeout` until the swap chain can accept the next frame without
    /// queueing extra refreshes (e.g. DXGI frame-latency waitable object on Windows).
    /// Called by the render loop *before* popping the latest frame from the mailbox so
    /// newer decoded frames replace stale ones while waiting.
    fn wait_ready(&mut self, _timeout: Duration) {}
    fn present(&mut self, frame: &DecodedFrame) -> Result<PresentStat>;
}

// ---------------------------------------------------------------------------------
// Cursor (§6.9)
// ---------------------------------------------------------------------------------

/// An RGBA cursor image as the host draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    /// Straight (not premultiplied) RGBA, `width * height * 4` bytes, top row first.
    pub rgba: Vec<u8>,
    /// Hot spot in image pixels.
    pub hot_x: f64,
    pub hot_y: f64,
    /// Image pixels per host point: 2.0 for a Retina cursor.
    pub scale: f64,
}

/// One look at the host's cursor.
#[derive(Clone, Debug, Default)]
pub struct CursorSample {
    /// `None` when the shape could not be read; the last one stays in effect.
    pub image: Option<std::sync::Arc<CursorImage>>,
    pub visible: bool,
    /// Global host points (CoreGraphics: top-left origin of the main display).
    pub position: Option<(f64, f64)>,
}

/// Reads the host cursor. Implementations must never move or change it.
pub trait CursorSource: Send {
    fn sample(&mut self) -> CursorSample;
}

// ---------------------------------------------------------------------------------
// System audio (DESIGN §6.1): 48 kHz stereo, interleaved f32, 10 ms Opus packets.
// ---------------------------------------------------------------------------------

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
/// Samples per channel in one 10 ms frame.
pub const AUDIO_FRAME_SAMPLES: usize = 480;
/// Interleaved samples in one frame.
pub const AUDIO_FRAME_LEN: usize = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS;

/// Interleaved stereo float samples at 48 kHz, as captured.
pub struct AudioChunk {
    pub samples: Vec<f32>,
    /// When the last sample was captured.
    pub captured_at: Instant,
}

/// The host's system audio. Creating one starts capture; dropping it stops capture.
pub trait AudioCapture: Send {
    /// The next chunk, or `None` after `timeout` with nothing new.
    fn next(&mut self, timeout: Duration) -> Result<Option<AudioChunk>>;
}

pub trait AudioEncoder: Send {
    /// Encodes exactly one frame (`AUDIO_FRAME_LEN` interleaved samples) into `out`.
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<()>;
}

pub trait AudioDecoder: Send {
    /// Decodes one packet into exactly one frame (`AUDIO_FRAME_LEN` samples). `None`
    /// asks the codec to conceal a lost packet; a codec that cannot returns `Err`.
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32]) -> Result<()>;
    fn reset(&mut self);
}
