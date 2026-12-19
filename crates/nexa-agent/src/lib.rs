//! The macOS host (§1.1): one listening QUIC endpoint, at most one session (§5.3).
//!
//! Everything that touches the machine arrives through [`Platform`] and [`AgentUi`],
//! so this library contains no injector, no pasteboard and no consent shortcut. The
//! real implementations live in the binary (`main.rs`, `real.rs`, `terminal.rs`).
//! [`ipc`] is the desktop UI's consent surface; it answers questions, it cannot ask
//! them, so it adds no way in.

mod agent;
mod agent_session;
pub mod agent_view;
mod host_audio;
mod host_cursor;
pub mod ipc;
mod session;
mod shell;
pub mod signal;
mod ui_host;
mod web;

use std::net::SocketAddr;

use nexa_clip::ClipNotice;
use nexa_media::{
    AudioCapture, AudioEncoder, CaptureConfig, Capturer, CursorSource, Encoder, EncoderConfig,
};
use nexa_session::{clip::ClipPlatform, handshake::Consent, input::InputSink};
use nexa_wire::control::Permissions;

pub use agent::{Agent, AgentConfig, AgentError, DisplayResizeConfig, FileSettings, start};
pub use nexa_media::display_mode::{DisplayResizePolicy, DisplayRestoreJournal};
pub use signal::{SignalSetup, SignalState, SignalStatus};
pub use ui_host::{UiChain, UiHost, UiHostError, start_with_ui};

/// The display being shared. Wire coordinates are in stream pixels of this display;
/// CoreGraphics uses points (§7.7).
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenInfo {
    /// The platform's display id; `CaptureConfig::display`.
    pub display_id: u32,
    /// Stable display identity derived from hardware topology (`0` = auto-assign from
    /// `display_id` + `name` via [`disambiguate_display_uids`]).
    pub uid: u64,
    pub origin_points: (f64, f64),
    pub size_points: (f64, f64),
    pub size_pixels: (u32, u32),
    pub refresh_hz: u32,
    pub name: String,
    /// True when this display is an allowlisted virtual display (e.g. MttVDD / Mutter
    /// `MetaVirtualMonitor`) safe for dynamic resolution matching.
    pub resizable: bool,
    /// Display logical scale factor × 100 (`0` or `100` = 1.0×, `200` = 2.0×).
    pub scale_x100: u32,
}

/// Deterministic 64-bit FNV-1a hash for stable display UIDs (never returns `0`).
pub fn stable_display_uid(key: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if h == 0 { 1 } else { h }
}

/// Ensures every entry in `displays` has a non-zero, strictly unique [`ScreenInfo::uid`].
/// If a platform left `uid == 0` or two displays collide on the same UID, disambiguates
/// deterministically using `display_id` and ordinal index.
pub fn disambiguate_display_uids(displays: &mut [ScreenInfo]) {
    let mut seen = std::collections::HashSet::with_capacity(displays.len());
    for (idx, d) in displays.iter_mut().enumerate() {
        if d.uid == 0 {
            d.uid = stable_display_uid(&format!("id:{}:{}", d.display_id, d.name));
        }
        let mut salt = 0u32;
        while !seen.insert(d.uid) {
            salt = salt.wrapping_add(1);
            d.uid = stable_display_uid(&format!(
                "disambig:{}:{}:{}:{salt}",
                d.uid, d.display_id, idx
            ));
        }
    }
}

/// The real world, or a test's fake of it.
pub trait Platform: Send + Sync + 'static {
    /// The main display.
    fn screen(&self) -> Result<ScreenInfo, String>;
    /// Every display a viewer may pick (§6.7), main display first. Read again for
    /// every session and every switch, since monitors come and go.
    fn displays(&self) -> Result<Vec<ScreenInfo>, String> {
        self.screen().map(|s| vec![s])
    }
    /// The host cursor (§6.9). Only asked for in sessions with the input permission.
    /// `None` keeps the cursor drawn into the video in every mode.
    fn cursor_source(&self) -> Option<Box<dyn CursorSource>> {
        None
    }
    /// Starts system-audio capture. Only called for sessions granted `audio`, and
    /// only while the viewer has it switched on.
    fn audio_capture(&self, display_id: u32) -> Result<Box<dyn AudioCapture>, String> {
        let _ = display_id;
        Err("system audio is not available on this host".into())
    }
    fn audio_encoder(&self) -> Result<Box<dyn AudioEncoder>, String> {
        Err("no audio encoder on this host".into())
    }
    fn capturer(&self, config: CaptureConfig) -> nexa_media::Result<Box<dyn Capturer>>;
    fn encoder(&self, config: EncoderConfig) -> nexa_media::Result<Box<dyn Encoder>>;
    /// Like [`Platform::encoder`], allowing a single stream to force software encoding
    /// after a transient hardware failure without disabling hardware encoding globally.
    fn encoder_for(
        &self,
        config: EncoderConfig,
        force_software: bool,
    ) -> nexa_media::Result<Box<dyn Encoder>> {
        let _ = force_software;
        self.encoder(config)
    }
    /// True when this host currently prefers a hardware video encoder. When false,
    /// `Builder` enforces the probed [`Platform::sw_profile`] pixel-area and FPS limits.
    fn hardware_encoder_active(&self) -> bool {
        true
    }
    /// Probed software-encoder profile (Windows Media Foundation / Linux OpenH264), used
    /// on software-only hosts and after runtime HW -> SW fallback rebuilds.
    fn sw_profile(&self) -> Option<nexa_media::sw_probe::SwEncodeProfile> {
        None
    }
    /// Whether injected input would actually work (macOS: Accessibility is granted).
    fn input_available(&self) -> bool;
    /// Called once per session, on the inject thread, only if the session may inject.
    fn input_sink(&self) -> Result<Box<dyn InputSink>, String>;
    /// Called once per session, only if the session may use the clipboard.
    fn clipboard(&self) -> Result<Box<dyn ClipPlatform>, String>;
    /// Thread setup for the media threads (§1.1).
    fn thread_init(&self) -> Option<fn()> {
        None
    }
    /// What an AI agent is shown (docs/MCP.md §13). `None`: this host cannot show it
    /// yet, and an agent's looks are refused.
    fn agent_view(&self) -> Option<std::sync::Arc<dyn agent_view::AgentView>> {
        None
    }
    /// Keeps the displays from sleeping for idleness while the guard is held. Video
    /// capture does this on its own; an agent's session, which captures nothing until
    /// it looks, holds this for as long as it lasts.
    fn keep_display_awake(&self) -> Option<Box<dyn Send>> {
        None
    }
    /// Resizes a virtual display (within encoder edge caps `(max_w, max_h)` and optional
    /// pixel-area ceiling `max_pixels`, where `0` means uncapped) to match a viewer's
    /// `(req_w, req_h, scale_x100)`. `can_touch(uid)` MUST return `true` for every display
    /// whose mode or virtual-desktop origin the reflow will modify. Returns all display
    /// UIDs mutated (including reflowed neighbors; empty when no OS change was needed).
    #[allow(clippy::too_many_arguments)]
    fn resize_display(
        &self,
        _display_uid: u64,
        _display_id: u32,
        _req_w: u32,
        _req_h: u32,
        _scale_x100: u32,
        _max_w: u32,
        _max_h: u32,
        _max_pixels: u64,
        _allow_dpi_sync: bool,
        _journal: Option<&DisplayRestoreJournal>,
        _can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<Vec<u64>, String> {
        Err("dynamic display resize is not supported on this host".into())
    }
    /// Restores any displays mutated via [`Platform::resize_display`] back to their
    /// original pre-session geometry (replaying `journal` if present). When
    /// `require_resizable` is true, only allowlisted virtual displays or names opted in
    /// via `extra_resizable` are mutated; `can_touch` gates every live target by current
    /// watcher ownership under the host-wide resize transaction lock.
    fn restore_displays(
        &self,
        _journal: Option<&DisplayRestoreJournal>,
        _require_resizable: bool,
        _extra_resizable: &[String],
        _can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// A session as shown to the person at the host.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub id: u64,
    pub device_name: String,
    pub device_id: String,
    /// The peer's public key, hex: the fingerprint shown to the person at the host.
    pub device_key: String,
    /// The real network peer: the viewer's address, or the relay's when relayed.
    pub remote: SocketAddr,
    pub perms: Permissions,
    /// An AI agent (docs/MCP.md §4): the person is shown that it is not a person.
    pub agent: bool,
}

/// The agent's API events (§5.3), consumed by the terminal and the IPC UI.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    Listening(SocketAddr),
    /// The one-time code to display.
    CodeChanged(String),
    SessionStarted(SessionInfo),
    SessionEnded {
        id: u64,
        device_name: String,
        reason: String,
    },
    /// A connection was refused or failed before becoming a session.
    ConnectionFailed {
        remote: SocketAddr,
        reason: String,
    },
    ClipboardNotice(ClipNotice),
    Warning(String),
    /// Reachability by ID changed (§4.3).
    Signal(SignalStatus),
    /// A file transfer of session `session` moved on.
    Transfer {
        session: u64,
        event: nexa_session::transfer::TransferEvent,
    },
}

/// The person at the host. §9.3's "always shows who is connected" lives here.
pub trait AgentUi: Consent + 'static {
    fn event(&self, event: AgentEvent);
}
