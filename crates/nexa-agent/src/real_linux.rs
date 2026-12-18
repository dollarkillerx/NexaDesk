//! Real Linux host (`Platform` implementation): process-level `LinuxDesktopSession`
//! (GNOME Mutter RemoteDesktop + ScreenCast), PipeWire video/audio/cursor via `Fanout`,
//! dynamic-loaded NVENC hardware encoding (HEVC 4:4:4 / 4:2:0 / H.264 + RFI), `reis`
//! EIS input injection with region geometry & `xkbcommon` keymap lookup, and shared-peer
//! Mutter Selection clipboard.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use std::time::Instant;

use bytes::Bytes;
use nexa_clip::{
    ClipKind, ClipboardBackend, FormatInfo, Gen, LocalSnapshot, platform::linux::LinuxClipboard,
};
use nexa_input::{
    Hid,
    platform::linux::{EisRegion, Injector, TextInjectResult},
};
use nexa_media::{
    AudioCapture, AudioEncoder, CaptureConfig, Capturer, CursorSource, Encoder, EncoderConfig,
    linux::{
        ClipboardChannel, LinuxCaptureHub, LinuxCursorSource, LinuxDisplay, OpusEncoder,
        PipeWireAudioCapture, SessionBroker, create_encoder,
    },
};
use nexa_session::{clip::ClipPlatform, input::InputSink};

use nexa_agent::{Platform, ScreenInfo};

pub struct RealPlatform {
    broker: Arc<dyn SessionBroker>,
    capture: Arc<LinuxCaptureHub>,
    /// True once EIS handshake succeeded; false if EIS probe/connect failed.
    eis_available: Arc<AtomicBool>,
    /// EIS regions observed from the most recent EIS connection, used to refine
    /// broker-supplied initial display coordinates (two-stage geometry model).
    eis_regions: Arc<Mutex<Vec<EisRegion>>>,
    /// Shared handle to the active Linux clipboard so unmappable Unicode/CJK text
    /// can be placed in the dedicated synthetic clipboard slot without clobbering `owned`.
    clipboard_ref: Arc<Mutex<Option<Arc<Mutex<LinuxClipboard>>>>>,
}

impl RealPlatform {
    /// Creates a `RealPlatform` backed directly by `MutterDirectBroker` (useful for
    /// tests and headless GNOME callers).
    #[cfg(test)]
    pub fn new(use_virtual_monitor: bool) -> Self {
        Self::from_broker(nexa_media::linux::MutterDirectBroker::new(
            use_virtual_monitor,
        ))
    }

    /// Creates a `RealPlatform` backed by any [`SessionBroker`] (`MutterDirectBroker` or `PortalBroker`).
    pub fn from_broker(broker: Arc<dyn SessionBroker>) -> Self {
        let capture = LinuxCaptureHub::new(Arc::clone(&broker));
        let eis_available = Arc::new(AtomicBool::new(false));
        let eis_regions = Arc::new(Mutex::new(Vec::new()));

        // Probe EIS availability up front for MutterDirect (zero dialogs) so `input_available()`
        // reflects real compositor state at handshake Accept time. For PortalBroker we also probe
        // once a session is started, or defer EIS probe until connect if portal requires consent.
        if broker.kind() == nexa_media::linux::BrokerKind::MutterDirect
            && let Ok(fd) = broker.connect_eis()
            && let Ok(mut inj) = Injector::from_eis_fd(fd)
        {
            let ready = inj.is_ready();
            eis_available.store(ready, Relaxed);
            let regs = inj.regions();
            if !regs.is_empty() {
                *eis_regions.lock().unwrap_or_else(|e| e.into_inner()) = regs;
            }
        }

        Self {
            broker,
            capture,
            eis_available,
            eis_regions,
            clipboard_ref: Arc::new(Mutex::new(None)),
        }
    }
}

struct EiSink {
    inj: Injector,
    clipboard: Arc<Mutex<Option<Arc<Mutex<LinuxClipboard>>>>>,
}

impl InputSink for EiSink {
    fn key(&mut self, hid: u32, down: bool, repeat: bool, now: Instant) {
        self.inj.key(Hid(hid), down, repeat, now);
    }

    fn move_absolute(&mut self, x: f64, y: f64) {
        self.inj.move_absolute(x, y);
    }

    fn move_relative(&mut self, dx: i32, dy: i32) {
        self.inj.move_relative(dx, dy);
    }

    fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, now: Instant) {
        self.inj.button(button, down, at, now);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        self.inj.wheel(dx, dy);
    }

    fn text(&mut self, text: &str) {
        if self.inj.text(text) == TextInjectResult::NeedsClipboard {
            // Compositor lacks `ei_text` and active XKB keymap cannot type this text
            // (e.g. CJK): place it in the dedicated synthetic clipboard slot without
            // clobbering viewer-synced `owned` clipboard or auto-injecting Ctrl+V.
            let board = self
                .clipboard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(board) = board {
                let _ = board
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .write_synthetic_text(text);
            }
        }
    }

    fn apply_key_state(&mut self, pressed: &[u32], now: Instant) {
        self.inj.apply_key_state(pressed, now);
    }

    fn poll_timeout(&mut self, now: Instant) {
        self.inj.poll_timeout(now);
    }

    fn release_all(&mut self, now: Instant) {
        self.inj.release_all(now);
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

struct SharedClipboard(Arc<Mutex<LinuxClipboard>>);

impl ClipboardBackend for SharedClipboard {
    fn read_formats(&mut self) -> nexa_clip::Result<Vec<FormatInfo>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_formats()
    }

    fn read(&mut self, kind: ClipKind) -> nexa_clip::Result<Vec<u8>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).read(kind)
    }

    fn write_promise(
        &mut self,
        generation: Gen,
        formats: &[FormatInfo],
        inline: &[(ClipKind, Bytes)],
    ) -> nexa_clip::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_promise(generation, formats, inline)
    }
}

impl ClipPlatform for SharedClipboard {
    fn poll(&mut self) -> nexa_clip::Result<Option<LocalSnapshot>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).poll()
    }
}

fn describe(d: &LinuxDisplay, regions: &[EisRegion]) -> ScreenInfo {
    // Two-stage geometry model: refine broker-supplied initial origin/size with the
    // matching EIS region (by `mapping_id`, or single-region fallback for virtual monitor)
    // so input coordinates always match EIS logical space on GNOME & KDE Plasma 6.
    let matched = if !d.mapping_id.is_empty() {
        regions
            .iter()
            .find(|r| r.mapping_id.as_deref() == Some(d.mapping_id.as_str()))
    } else if regions.len() == 1 {
        regions.first()
    } else {
        None
    };

    let (origin_points, size_points) = if let Some(r) = matched
        && r.width > 0
        && r.height > 0
    {
        (
            (f64::from(r.x), f64::from(r.y)),
            (f64::from(r.width), f64::from(r.height)),
        )
    } else {
        (d.origin_points, d.size_points)
    };

    ScreenInfo {
        display_id: d.display_id,
        origin_points,
        size_points,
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
        let list = self.broker.displays().map_err(|e| e.to_string())?;
        let regs = self
            .eis_regions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(list.iter().map(|d| describe(d, &regs)).collect())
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
        create_encoder(config)
    }

    fn input_available(&self) -> bool {
        if self.eis_available.load(Relaxed) {
            return true;
        }
        // For PortalBroker, lazy-probe EIS once a portal session is active (e.g. after displays()).
        if self.broker.kind() == nexa_media::linux::BrokerKind::Portal
            && let Ok(fd) = self.broker.connect_eis()
            && let Ok(mut inj) = Injector::from_eis_fd(fd)
        {
            let ready = inj.is_ready();
            self.eis_available.store(ready, Relaxed);
            let regs = inj.regions();
            if !regs.is_empty() {
                *self.eis_regions.lock().unwrap_or_else(|e| e.into_inner()) = regs;
            }
            return ready;
        }
        false
    }

    fn input_sink(&self) -> Result<Box<dyn InputSink>, String> {
        let fd = self.broker.connect_eis().map_err(|e| e.to_string())?;
        let mut inj = Injector::from_eis_fd(fd)?;
        let ready = inj.is_ready();
        self.eis_available.store(ready, Relaxed);
        let regs = inj.regions();
        if !regs.is_empty() {
            *self.eis_regions.lock().unwrap_or_else(|e| e.into_inner()) = regs;
        }
        if !ready {
            return Err("EIS handshake completed with no usable input devices".into());
        }
        Ok(Box::new(EiSink {
            inj,
            clipboard: Arc::clone(&self.clipboard_ref),
        }))
    }

    fn clipboard(&self) -> Result<Box<dyn ClipPlatform>, String> {
        let board = match self.broker.clipboard_channel().map_err(|e| e.to_string())? {
            ClipboardChannel::Mutter { conn, session_path } => {
                LinuxClipboard::new_mutter(conn, session_path)
                    .map_err(|e| format!("Mutter clipboard: {e}"))?
            }
            ClipboardChannel::Portal { conn, session_path } => {
                LinuxClipboard::new_portal(conn, session_path)
                    .map_err(|e| format!("Portal clipboard: {e}"))?
            }
            ClipboardChannel::None => {
                return Err("RemoteDesktop clipboard is not enabled by this session broker".into());
            }
        };
        let shared = Arc::new(Mutex::new(board));
        *self.clipboard_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
        Ok(Box::new(SharedClipboard(shared)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_refines_geometry_from_matching_eis_region() {
        let disp = LinuxDisplay {
            display_id: 1,
            connector: "Meta-0".into(),
            mapping_id: "map-primary".into(),
            origin_points: (0.0, 0.0),
            size_points: (1920.0, 1080.0),
            size_pixels: (2880, 1620),
            scale: 1.5,
            refresh_hz: 60,
            name: "Primary".into(),
            primary: true,
        };
        let regs = vec![
            EisRegion {
                x: 1920,
                y: 0,
                width: 1280,
                height: 720,
                scale: 1.0,
                mapping_id: Some("map-secondary".into()),
            },
            EisRegion {
                x: 100,
                y: 50,
                width: 1920,
                height: 1080,
                scale: 1.5,
                mapping_id: Some("map-primary".into()),
            },
        ];
        let info = describe(&disp, &regs);
        assert_eq!(info.origin_points, (100.0, 50.0));
        assert_eq!(info.size_points, (1920.0, 1080.0));
        assert_eq!(info.size_pixels, (2880, 1620));
    }

    /// Live GNOME Mutter smoke test: verifies shared-peer clipboard (`SetSelection`
    /// succeeds with zero `AccessDenied`), EIS readiness (`input_available()`),
    /// display enumeration, and NVENC capability probe.
    ///
    /// Run on a GNOME Wayland host with:
    /// `cargo test -p nexa-agent --bin nexa-agent real_linux::tests::live_mutter_clipboard_and_nvenc_smoke -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_mutter_clipboard_and_nvenc_smoke() {
        let plat = RealPlatform::new(false);
        assert!(
            plat.input_available(),
            "EIS handshake should succeed on live GNOME Mutter host"
        );
        // Keep an EIS sink alive during the test so headless GNOME's seat exposes a
        // virtual keyboard for `wl-paste` / `wl-copy` even when no viewer is connected.
        let _sink = plat.input_sink().expect("input_sink()");
        let displays = plat.displays().expect("displays()");
        assert!(!displays.is_empty(), "expected at least one display");
        eprintln!("[live] displays={displays:?}");

        let mut clip = plat.clipboard().expect("clipboard()");
        let payload = Bytes::from_static(b"nexadesk-phase0-mutter-clipboard-ok");
        let formats = vec![FormatInfo::of(ClipKind::Text, &payload)];
        clip.write_promise(
            (1, nexa_clip::DeviceId([1u8; 16])),
            &formats,
            &[(ClipKind::Text, payload.clone())],
        )
        .expect("SetSelection via owning Mutter D-Bus connection must not return AccessDenied");
        eprintln!("[live] Mutter SetSelection succeeded (zero AccessDenied)");

        // If `wl-paste` is available and the Wayland seat has a keyboard, verify a real
        // Wayland app actually receives the SelectionTransfer bytes.
        let mut seat_has_kb = false;
        if let Ok(out) = std::process::Command::new("wl-paste")
            .arg("--no-newline")
            .output()
        {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if out.status.success() {
                seat_has_kb = true;
                let got = String::from_utf8_lossy(&out.stdout);
                eprintln!("[live] wl-paste read back: {got:?}");
                assert_eq!(
                    got, "nexadesk-phase0-mutter-clipboard-ok",
                    "wl-paste must read the exact bytes served via Mutter SelectionTransfer"
                );
            } else if stderr.contains("seat has no keyboard") {
                eprintln!("[live] skipping wl-paste/wl-copy subcheck (headless seat has no wl_keyboard)");
            } else {
                panic!("wl-paste failed: {stderr}");
            }
        }

        // Also verify synthetic text slot does not return AccessDenied and serves UTF-8/CJK.
        let board = plat
            .clipboard_ref
            .lock()
            .unwrap()
            .clone()
            .expect("clipboard_ref populated");
        board
            .lock()
            .unwrap()
            .write_synthetic_text("你好 NexaDesk")
            .expect("write_synthetic_text via owning Mutter connection");
        if seat_has_kb
            && let Ok(out) = std::process::Command::new("wl-paste")
                .arg("--no-newline")
                .output()
        {
            assert!(
                out.status.success(),
                "wl-paste synthetic failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let got = String::from_utf8_lossy(&out.stdout);
            eprintln!("[live] wl-paste read back synthetic text: {got:?}");
            assert_eq!(got, "你好 NexaDesk");
        }
        eprintln!("[live] Mutter synthetic text SetSelection succeeded");

        // Verify host -> viewer direction via `wl-copy` -> `SelectionOwnerChanged` -> `poll()`.
        if seat_has_kb
            && let Ok(mut child) = std::process::Command::new("wl-copy")
                .arg("--")
                .arg("host-to-viewer-roundtrip")
                .spawn()
        {
            let mut got_local = None;
            for _ in 0..40 {
                if let Ok(Some(snap)) = clip.poll() {
                    got_local = Some(snap);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            let snap = got_local.expect("SelectionOwnerChanged + SelectionRead should deliver local copy");
            eprintln!("[live] host->viewer poll snapshot formats={:?}", snap.formats);
            let text = snap
                .data
                .iter()
                .find(|(k, _)| *k == ClipKind::Text)
                .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
            assert_eq!(text.as_deref(), Some("host-to-viewer-roundtrip"));
        }

        let caps = nexa_media::linux::nvenc::probe_caps();
        eprintln!("[live] NVENC caps={caps:?}");
        assert!(
            !caps.encode.is_empty(),
            "expected NVENC hardware encode capabilities on RTX host"
        );
    }
}
