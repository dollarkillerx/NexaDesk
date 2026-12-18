//! Linux capture, Wayland session brokers (MutterDirect / Portal), hardware/software
//! encode registry (NVENC / OpenH264), cursor, and PipeWire audio.

pub mod audio;
pub mod broker;
pub mod dmabuf;
pub mod encode;
pub mod pipewire;

pub use dmabuf::{
    DmaBufDecision, EglCudaImporter, OwnedCudaSurface, SyncTimelineInfo, decide_dmabuf_mode,
};

pub use broker::mutter;
pub use broker::{
    BrokerChoice, BrokerConfig, BrokerKind, BrokerProbe, ClipboardChannel, DEFAULT_PORTAL_APP_ID,
    DEFAULT_PORTAL_START_TIMEOUT, LinuxDesktopSession, LinuxDisplay, MutterDirectBroker,
    PortalBroker, RestoreTokenStore, SessionBroker, StreamTarget, open_broker, probe_live,
    select_broker_kind,
};
pub use crate::frame::{BgraFrame, FrameBuf, FramePool};
pub use audio::{OpusEncoder, PipeWireAudioCapture, probe_audio_available};
pub use encode::{
    EncoderKind, EncoderReport, LinuxCapsKeyInputs, NvencEncoder, OpenH264Encoder, VaapiEncoder,
    VaapiNode, VaapiProbeResult, build_linux_caps_key, create_encoder, nvenc, openh264,
    probe_caps as caps, probe_report, vaapi,
};
pub use pipewire::{CursorHub, LinuxCaptureHub, LinuxCapturer, LinuxCursorSource};
