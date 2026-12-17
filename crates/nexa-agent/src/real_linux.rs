//! Real Linux host (`Platform` implementation): process-level `LinuxDesktopSession`
//! (GNOME Mutter RemoteDesktop + ScreenCast), PipeWire video/audio/cursor via `Fanout`,
//! dynamic-loaded NVENC hardware encoding (HEVC 4:4:4 / 4:2:0 / H.264 + RFI), `reis`
//! EIS input injection, and Mutter Selection clipboard.

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use nexa_clip::{
    ClipKind, ClipboardBackend, FormatInfo, Gen, LocalSnapshot, platform::linux::LinuxClipboard,
};
use nexa_input::{Hid, platform::linux::Injector};
use nexa_media::{
    AudioCapture, AudioEncoder, CaptureConfig, Capturer, CursorSource, Encoder, EncoderConfig,
    linux::{
        LinuxCaptureHub, LinuxCursorSource, LinuxDesktopSession, LinuxDisplay, NvencEncoder,
        OpusEncoder, PipeWireAudioCapture,
    },
};
use nexa_session::{clip::ClipPlatform, input::InputSink};

use nexa_agent::{Platform, ScreenInfo};

pub struct RealPlatform {
    session: Arc<LinuxDesktopSession>,
    capture: Arc<LinuxCaptureHub>,
}

impl RealPlatform {
    pub fn new(use_virtual_monitor: bool) -> Self {
        let session = LinuxDesktopSession::new(use_virtual_monitor);
        let capture = LinuxCaptureHub::new(Arc::clone(&session));
        Self { session, capture }
    }
}

struct EiSink(Injector);

impl InputSink for EiSink {
    fn key(&mut self, hid: u32, down: bool, repeat: bool, now: Instant) {
        self.0.key(Hid(hid), down, repeat, now);
    }

    fn move_absolute(&mut self, x: f64, y: f64) {
        self.0.move_absolute(x, y);
    }

    fn move_relative(&mut self, dx: i32, dy: i32) {
        self.0.move_relative(dx, dy);
    }

    fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, now: Instant) {
        self.0.button(button, down, at, now);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        self.0.wheel(dx, dy);
    }

    fn text(&mut self, text: &str) {
        let _ = self.0.text(text);
    }

    fn apply_key_state(&mut self, pressed: &[u32], now: Instant) {
        self.0.apply_key_state(pressed, now);
    }

    fn poll_timeout(&mut self, now: Instant) {
        self.0.poll_timeout(now);
    }

    fn release_all(&mut self, now: Instant) {
        self.0.release_all(now);
    }

    fn system(&mut self, action: nexa_session::proto::SystemAction, _now: Instant) {
        match action {
            nexa_session::proto::SystemAction::LockScreen => {
                let _ = std::process::Command::new("loginctl")
                    .arg("lock-session")
                    .status();
            }
        }
    }
}

struct Clipboard(LinuxClipboard);

impl ClipboardBackend for Clipboard {
    fn read_formats(&mut self) -> nexa_clip::Result<Vec<FormatInfo>> {
        self.0.read_formats()
    }

    fn read(&mut self, kind: ClipKind) -> nexa_clip::Result<Vec<u8>> {
        self.0.read(kind)
    }

    fn write_promise(
        &mut self,
        generation: Gen,
        formats: &[FormatInfo],
        inline: &[(ClipKind, Bytes)],
    ) -> nexa_clip::Result<()> {
        self.0.write_promise(generation, formats, inline)
    }
}

impl ClipPlatform for Clipboard {
    fn poll(&mut self) -> nexa_clip::Result<Option<LocalSnapshot>> {
        self.0.poll()
    }
}

fn describe(d: &LinuxDisplay) -> ScreenInfo {
    ScreenInfo {
        display_id: d.display_id,
        origin_points: d.origin_points,
        size_points: d.size_points,
        size_pixels: d.size_pixels,
        refresh_hz: d.refresh_hz,
        name: d.name.clone(),
    }
}

impl Platform for RealPlatform {
    fn screen(&self) -> Result<ScreenInfo, String> {
        let list = self.displays()?;
        list.into_iter()
            .next()
            .ok_or_else(|| "no active Linux display found".to_owned())
    }

    fn displays(&self) -> Result<Vec<ScreenInfo>, String> {
        let list = self.session.displays().map_err(|e| e.to_string())?;
        Ok(list.iter().map(describe).collect())
    }

    fn cursor_source(&self) -> Option<Box<dyn CursorSource>> {
        Some(Box::new(LinuxCursorSource::new(self.capture.cursor_hub())))
    }

    fn audio_capture(&self, _display_id: u32) -> Result<Box<dyn AudioCapture>, String> {
        let cap = PipeWireAudioCapture::start().map_err(|e| e.to_string())?;
        Ok(Box::new(cap))
    }

    fn audio_encoder(&self) -> Result<Box<dyn AudioEncoder>, String> {
        let enc = OpusEncoder::new().map_err(|e| e.to_string())?;
        Ok(Box::new(enc))
    }

    fn capturer(&self, config: CaptureConfig) -> nexa_media::Result<Box<dyn Capturer>> {
        self.capture.open_capturer(config)
    }

    fn encoder(&self, config: EncoderConfig) -> nexa_media::Result<Box<dyn Encoder>> {
        let enc = NvencEncoder::new(config)?;
        Ok(Box::new(enc))
    }

    fn input_available(&self) -> bool {
        true
    }

    fn input_sink(&self) -> Result<Box<dyn InputSink>, String> {
        let fd = self.session.connect_eis().map_err(|e| e.to_string())?;
        let inj = Injector::from_eis_fd(fd)?;
        Ok(Box::new(EiSink(inj)))
    }

    fn clipboard(&self) -> Result<Box<dyn ClipPlatform>, String> {
        let (path, enabled) = self
            .session
            .remote_desktop_session_path()
            .map_err(|e| e.to_string())?;
        if !enabled {
            return Err("Mutter RemoteDesktop clipboard is not enabled".into());
        }
        let board = LinuxClipboard::new(path).map_err(|e| format!("Linux clipboard: {e}"))?;
        Ok(Box::new(Clipboard(board)))
    }
}
