//! Linux capture, hardware encode (dlopen NVENC), cursor, and PipeWire audio.

pub mod audio;
pub mod mutter;
pub mod nvenc;
pub mod pipewire;

pub use crate::frame::{BgraFrame, FrameBuf, FramePool};
pub use audio::{OpusEncoder, PipeWireAudioCapture};
pub use mutter::{LinuxDesktopSession, LinuxDisplay, StreamTarget};
pub use nvenc::{NvencEncoder, probe_caps as caps};
pub use pipewire::{CursorHub, LinuxCaptureHub, LinuxCapturer, LinuxCursorSource};
