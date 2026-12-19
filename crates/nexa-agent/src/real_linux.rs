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

enum EisState {
    Uninitialized,
    Ready(Arc<Mutex<Injector>>),
    Unavailable(String),
}

pub struct RealPlatform {
    broker: Arc<dyn SessionBroker>,
    capture: Arc<LinuxCaptureHub>,
    /// True once EIS handshake succeeded; false if EIS probe/connect failed.
    eis_available: Arc<AtomicBool>,
    /// Single shared EIS connection for `BrokerKind::Portal` only.
    /// `xdg-desktop-portal` allows `ConnectToEIS` only once per RemoteDesktop
    /// session, so Portal `EiSink`s share this `Injector` instead of reconnecting.
    /// `MutterDirect` / `ExtWayland` reconnect per sink so compositor restarts recover cleanly.
    portal_eis: Arc<Mutex<EisState>>,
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

    /// Creates a `RealPlatform` backed by any [`SessionBroker`] (`MutterDirectBroker`,
    /// `PortalBroker`, or `ExtWaylandBroker`).
    pub fn from_broker(broker: Arc<dyn SessionBroker>) -> Self {
        let capture = LinuxCaptureHub::new(Arc::clone(&broker));
        let plat = Self {
            broker,
            capture,
            eis_available: Arc::new(AtomicBool::new(false)),
            portal_eis: Arc::new(Mutex::new(EisState::Uninitialized)),
            eis_regions: Arc::new(Mutex::new(Vec::new())),
            clipboard_ref: Arc::new(Mutex::new(None)),
        };

        // Probe EIS up front for non-interactive brokers (MutterDirect / ExtWayland)
        // so `input_available()` and EIS regions are ready before handshake Accept.
        // For PortalBroker, EIS is initialized once right after `displays()` opens the
        // portal session (never from `input_available()`, which runs on tokio workers).
        if matches!(
            plat.broker.kind(),
            nexa_media::linux::BrokerKind::MutterDirect
                | nexa_media::linux::BrokerKind::ExtWayland
        ) {
            let _ = plat.connect_fresh_eis();
        }

        plat
    }

    /// Opens a fresh EIS connection from the broker and updates cached readiness & regions.
    fn connect_fresh_eis(&self) -> Result<Injector, String> {
        let res = self
            .broker
            .connect_eis()
            .map_err(|e| e.to_string())
            .and_then(|fd| {
                let mut inj = Injector::from_eis_fd(fd)?;
                let ready = inj.is_ready();
                let regs = inj.regions();
                if !regs.is_empty() {
                    *self.eis_regions.lock().unwrap_or_else(|e| e.into_inner()) = regs;
                }
                if !ready {
                    return Err("EIS handshake completed with no usable input devices".into());
                }
                Ok(inj)
            });
        self.eis_available.store(res.is_ok(), Relaxed);
        res
    }

    /// Ensures the single per-session EIS connection for `PortalBroker` is established.
    /// Reconnects automatically only if a previously ready connection later disconnected
    /// (e.g. compositor/session closed); never retries after a single-use handshake failure.
    fn ensure_portal_eis(&self) -> Result<Arc<Mutex<Injector>>, String> {
        let mut state = self.portal_eis.lock().unwrap_or_else(|e| e.into_inner());
        match &*state {
            EisState::Ready(inj) => {
                let dead = inj
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_disconnected();
                if !dead {
                    return Ok(Arc::clone(inj));
                }
                self.eis_available.store(false, Relaxed);
                *state = EisState::Uninitialized;
            }
            EisState::Unavailable(err) => return Err(err.clone()),
            EisState::Uninitialized => {}
        }

        match self.connect_fresh_eis() {
            Ok(inj) => {
                let shared = Arc::new(Mutex::new(inj));
                *state = EisState::Ready(Arc::clone(&shared));
                Ok(shared)
            }
            Err(err) => {
                *state = EisState::Unavailable(err.clone());
                Err(err)
            }
        }
    }
}

struct EiSink {
    inj: Arc<Mutex<Injector>>,
    eis_available: Arc<AtomicBool>,
    clipboard: Arc<Mutex<Option<Arc<Mutex<LinuxClipboard>>>>>,
}

impl EiSink {
    fn sync_liveness(&self, inj: &mut Injector) {
        if inj.is_disconnected() {
            self.eis_available.store(false, Relaxed);
        }
    }
}

impl InputSink for EiSink {
    fn key(&mut self, hid: u32, down: bool, repeat: bool, now: Instant) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.key(Hid(hid), down, repeat, now);
        self.sync_liveness(&mut inj);
    }

    fn move_absolute(&mut self, x: f64, y: f64) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.move_absolute(x, y);
        self.sync_liveness(&mut inj);
    }

    fn move_relative(&mut self, dx: i32, dy: i32) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.move_relative(dx, dy);
        self.sync_liveness(&mut inj);
    }

    fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, now: Instant) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.button(button, down, at, now);
        self.sync_liveness(&mut inj);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.wheel(dx, dy);
        self.sync_liveness(&mut inj);
    }

    fn text(&mut self, text: &str) {
        let inject_res = {
            let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
            let r = inj.text(text);
            self.sync_liveness(&mut inj);
            r
        };
        if inject_res == TextInjectResult::NeedsClipboard {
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
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.apply_key_state(pressed, now);
        self.sync_liveness(&mut inj);
    }

    fn poll_timeout(&mut self, now: Instant) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.poll_timeout(now);
        self.sync_liveness(&mut inj);
    }

    fn release_all(&mut self, now: Instant) {
        let mut inj = self.inj.lock().unwrap_or_else(|e| e.into_inner());
        inj.release_all(now);
        self.sync_liveness(&mut inj);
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

    let uid = nexa_agent::stable_display_uid(&format!("linux:{}", d.connector));
    ScreenInfo {
        display_id: d.display_id,
        uid,
        origin_points,
        size_points,
        size_pixels: d.size_pixels,
        refresh_hz: d.refresh_hz,
        name: d.name.clone(),
        resizable: d.resizable,
        scale_x100: (d.scale * 100.0).round().clamp(50.0, 400.0) as u32,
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
        // For PortalBroker, `displays()` establishes the portal session; initialize the
        // single-use EIS connection right here (once) so `eis_available` and EIS regions
        // are ready before handshake Accept and `input_available()` never blocks on tokio.
        // For MutterDirect / ExtWayland, if EIS previously failed or disconnected, re-probe
        // here when displays are refreshed so compositor restarts recover automatically.
        if self.broker.kind() == nexa_media::linux::BrokerKind::Portal {
            let _ = self.ensure_portal_eis();
        } else if !self.eis_available.load(Relaxed) {
            let _ = self.connect_fresh_eis();
        }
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

    fn encoder_for(
        &self,
        config: EncoderConfig,
        force_software: bool,
    ) -> nexa_media::Result<Box<dyn Encoder>> {
        if force_software {
            Ok(Box::new(nexa_media::linux::OpenH264Encoder::new(config)?))
        } else {
            create_encoder(config)
        }
    }

    fn hardware_encoder_active(&self) -> bool {
        nexa_media::linux::probe_report().primary.is_hardware()
    }

    fn sw_profile(&self) -> Option<nexa_media::sw_probe::SwEncodeProfile> {
        Some(nexa_media::linux::encode::openh264::sw_profile())
    }

    fn input_available(&self) -> bool {
        self.eis_available.load(Relaxed)
    }

    fn input_sink(&self) -> Result<Box<dyn InputSink>, String> {
        let inj = if self.broker.kind() == nexa_media::linux::BrokerKind::Portal {
            self.ensure_portal_eis()?
        } else {
            // Non-portal brokers (MutterDirect / ExtWayland) support fresh per-session EIS
            // connections, allowing automatic recovery after GNOME Stop/restart or LIBEI restart.
            Arc::new(Mutex::new(self.connect_fresh_eis()?))
        };
        Ok(Box::new(EiSink {
            inj,
            eis_available: Arc::clone(&self.eis_available),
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
            ClipboardChannel::ExtDataControl { wayland_display } => {
                LinuxClipboard::new_ext_data_control(wayland_display)
                    .map_err(|e| format!("ext-data-control clipboard: {e}"))?
            }
            ClipboardChannel::None => {
                return Err("RemoteDesktop clipboard is not enabled by this session broker".into());
            }
        };
        let shared = Arc::new(Mutex::new(board));
        *self.clipboard_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
        Ok(Box::new(SharedClipboard(shared)))
    }

    fn resize_display(
        &self,
        display_uid: u64,
        display_id: u32,
        req_w: u32,
        req_h: u32,
        scale_x100: u32,
        max_w: u32,
        max_h: u32,
        max_pixels: u64,
        allow_dpi_sync: bool,
        _journal: Option<&nexa_agent::DisplayRestoreJournal>,
        _can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<Vec<u64>, String> {
        use nexa_media::display_mode::{compute_target_pixels, is_significant_resize};
        // Mutter virtual monitors clamp to 3840x2160; apply that realizable bound BEFORE
        // aspect/DPI computation so portrait or ultrawide targets keep exact aspect ratio
        // and subsequent resize checks compare against the same realizable geometry.
        let (eff_max_w, eff_max_h) =
            if self.broker.kind() == nexa_media::linux::BrokerKind::MutterDirect {
                (max_w.min(3840), max_h.min(2160))
            } else {
                (max_w, max_h)
            };
        let (target_w, target_h) = compute_target_pixels(
            req_w,
            req_h,
            scale_x100,
            allow_dpi_sync,
            eff_max_w,
            eff_max_h,
            max_pixels,
        );
        // Only apply temporary Mutter HiDPI scaling when `--allow-dpi-sync` is enabled;
        // otherwise keep 1x logical scale so a HiDPI viewer never alters host scaling
        // unexpectedly.
        let eff_scale_x100 = if !allow_dpi_sync {
            100
        } else if target_w < req_w && scale_x100 > 100 {
            ((u64::from(scale_x100) * u64::from(target_w)) / u64::from(req_w.max(1)))
                .clamp(100, u64::from(scale_x100)) as u32
        } else {
            scale_x100
        };
        if let Ok(list) = self.broker.displays()
            && let Some(cur) = list.iter().find(|d| d.display_id == display_id)
        {
            let cur_scale_x100 = (cur.scale * 100.0).round() as u32;
            let want_scale = if eff_scale_x100 >= 100 {
                eff_scale_x100
            } else {
                100
            };
            if !is_significant_resize(cur.size_pixels.0, cur.size_pixels.1, target_w, target_h)
                && cur_scale_x100.abs_diff(want_scale) < 15
            {
                return Ok(Vec::new());
            }
        }
        let (eff_w, eff_h, eff_scale) = self
            .capture
            .resize_display(display_id, target_w, target_h, eff_scale_x100)
            .map_err(|e| e.to_string())?;
        if self.broker.kind() == nexa_media::linux::BrokerKind::MutterDirect {
            let _ = self.connect_fresh_eis();
        }
        eprintln!(
            "nexa-agent: resized Linux virtual display #{display_id} to {eff_w}x{eff_h} @ {eff_scale:.2}x"
        );
        Ok(vec![display_uid])
    }

    fn restore_displays(
        &self,
        _journal: Option<&nexa_agent::DisplayRestoreJournal>,
        _require_resizable: bool,
        _extra_resizable: &[String],
        _can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<(), String> {
        self.capture.restore_displays().map_err(|e| e.to_string())?;
        if self.broker.kind() == nexa_media::linux::BrokerKind::MutterDirect {
            let _ = self.connect_fresh_eis();
        }
        Ok(())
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
            resizable: false,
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

        // Live PipeWire video capture + NVENC encode smoke (verifies DMA-BUF negotiation or
        // clean renegotiation to MemFd on real GNOME Shell + PipeWire).
        use nexa_media::{CaptureEvent, EncodeOpts, NativeImage};
        use nexa_wire::control::{Chroma, Codec, Mode};
        let first = &displays[0];
        let mut cap = plat
            .capturer(CaptureConfig {
                display: first.display_id,
                width: first.size_pixels.0,
                height: first.size_pixels.1,
                fps: 60,
                show_cursor: true,
                chroma: Chroma::Yuv444,
            })
            .expect("open live Mutter PipeWire capturer");
        let frame = match cap
            .next(std::time::Duration::from_secs(5))
            .expect("live PipeWire capture next")
        {
            CaptureEvent::Frame(f) => f,
            CaptureEvent::Idle => panic!("expected CaptureEvent::Frame from live PipeWire, got Idle"),
            CaptureEvent::ModeChanged(m) => {
                panic!("expected CaptureEvent::Frame from live PipeWire, got ModeChanged({m:?})")
            }
            CaptureEvent::AccessLost => {
                panic!("expected CaptureEvent::Frame from live PipeWire, got AccessLost")
            }
        };
        let (surface_kind, fw, fh) = match &frame.image {
            NativeImage::Gpu(g) => ("GPU zero-copy DMA-BUF", g.width(), g.height()),
            NativeImage::Bgra(b) => ("CPU FramePool MemFd", b.width, b.height),
            NativeImage::Cpu(c) => ("CPU", c.width, c.height),
        };
        eprintln!("[live] PipeWire captured {fw}x{fh} via {surface_kind}");
        assert_eq!((fw, fh), first.size_pixels);

        let mut enc = plat
            .encoder(EncoderConfig {
                codec: Codec::Hevc,
                chroma: Chroma::Yuv444,
                mode: Mode::default(),
                width: fw,
                height: fh,
                fps: 60,
                bitrate_bps: 8_000_000,
            })
            .expect("create NVENC HEVC 4:4:4 encoder");
        let mut bs = Vec::new();
        let meta = enc
            .encode(&frame, 1, EncodeOpts { force_key: true }, &mut bs)
            .expect("encode live PipeWire frame");
        eprintln!(
            "[live] encoded live PipeWire frame: {} bytes (key={}, hw={})",
            bs.len(),
            meta.key,
            enc.caps().hardware
        );
        assert!(meta.key && !bs.is_empty());
    }

    /// Live `ExtWaylandBroker` end-to-end smoke test against any Wayland compositor
    /// supporting `ext-image-copy-capture-v1` + `ext-data-control-v1` (e.g. headless Sway 1.12,
    /// Hyprland, Niri, COSMIC, LabWC).
    ///
    /// Verifies:
    /// 1. `probe_ext_wayland()` detects capture + data-control globals.
    /// 2. `ExtWaylandBroker::displays()` enumerates the live `wl_output`.
    /// 3. `LinuxCaptureHub` captures a real frame via `ext-image-copy-capture-v1`.
    /// 4. `EncoderRegistry` (`create_encoder`) encodes that live captured frame.
    /// 5. `ext-data-control-v1` clipboard round-trips viewer->host (`wl-paste`),
    ///    host->viewer (`wl-copy`), and suppresses `x-kde-passwordManagerHint`.
    #[test]
    #[ignore]
    fn live_ext_wayland_sway_capture_and_clipboard() {
        use nexa_media::linux::{ExtWaylandBroker, probe_ext_wayland};
        use nexa_media::{CaptureConfig, CaptureEvent, EncodeOpts, EncoderConfig, NativeImage};
        use nexa_wire::control::{Chroma, Codec, Mode};
        use std::time::Duration;

        let display = std::env::var("WAYLAND_DISPLAY").expect("WAYLAND_DISPLAY must be set");
        let probe = probe_ext_wayland(Some(&display));
        eprintln!("[live-ext] probe={probe:?}");
        assert!(probe.capture_available(), "ext-image-copy-capture-v1 unavailable");
        assert!(probe.has_data_control, "ext-data-control-v1 unavailable");

        let broker = ExtWaylandBroker::with_display(Some(display.clone()))
            .expect("ExtWaylandBroker::with_display");
        let plat = RealPlatform::from_broker(broker);
        assert!(
            !plat.input_available() || std::env::var_os("LIBEI_SOCKET").is_some(),
            "input_available() must stay honest when LIBEI_SOCKET is unset"
        );

        let displays = plat.displays().expect("displays()");
        eprintln!("[live-ext] displays={displays:?}");
        assert!(!displays.is_empty(), "expected at least one wl_output");
        let first = &displays[0];

        // Capture a real frame through `ext-image-copy-capture-v1` -> `Fanout` -> `LinuxCapturer`.
        let mut cap = plat
            .capturer(CaptureConfig {
                display: first.display_id,
                width: first.size_pixels.0,
                height: first.size_pixels.1,
                fps: 30,
                show_cursor: true,
                chroma: Chroma::Yuv420,
            })
            .expect("open ext-wayland capturer");
        let frame = match cap.next(Duration::from_secs(5)).expect("capture next") {
            CaptureEvent::Frame(f) => f,
            CaptureEvent::Idle => panic!("expected CaptureEvent::Frame, got Idle"),
            CaptureEvent::ModeChanged(m) => panic!("expected Frame, got ModeChanged({m:?})"),
            CaptureEvent::AccessLost => panic!("expected Frame, got AccessLost"),
        };
        let (fw, fh) = match &frame.image {
            NativeImage::Bgra(b) => (b.width, b.height),
            NativeImage::Gpu(g) => (g.width(), g.height()),
            NativeImage::Cpu(c) => (c.width, c.height),
        };
        eprintln!("[live-ext] captured frame {fw}x{fh} dirty={:?}", frame.dirty);
        assert_eq!(fw, first.size_pixels.0);
        assert_eq!(fh, first.size_pixels.1);

        // Encode the captured frame via the active EncoderRegistry backend.
        let mut enc = plat
            .encoder(EncoderConfig {
                codec: Codec::H264,
                chroma: Chroma::Yuv420,
                mode: Mode::default(),
                width: fw,
                height: fh,
                fps: 30,
                bitrate_bps: 4_000_000,
            })
            .expect("create_encoder");
        let mut encoded_bytes = Vec::new();
        let meta = enc
            .encode(
                &frame,
                1,
                EncodeOpts { force_key: true },
                &mut encoded_bytes,
            )
            .expect("encode live ext-wayland frame");
        eprintln!(
            "[live-ext] encoded IDR {} bytes (key={}, hw={})",
            encoded_bytes.len(),
            meta.key,
            enc.caps().hardware
        );
        assert!(meta.key && !encoded_bytes.is_empty());

        // Bidirectional `ext-data-control-v1` clipboard verification.
        let mut clip = plat.clipboard().expect("ext-data-control clipboard");
        let viewer_msg = "ext-wayland-viewer-to-host";
        clip.write_promise(
            (1, nexa_clip::DeviceId([0x42u8; 16])),
            &[FormatInfo::of(ClipKind::Text, viewer_msg.as_bytes())],
            &[(ClipKind::Text, Bytes::from_static(viewer_msg.as_bytes()))],
        )
        .expect("write_promise over ext-data-control");
        std::thread::sleep(Duration::from_millis(100));

        if let Ok(out) = std::process::Command::new("wl-paste")
            .arg("--no-newline")
            .output()
        {
            assert!(
                out.status.success(),
                "wl-paste failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let got = String::from_utf8_lossy(&out.stdout);
            eprintln!("[live-ext] wl-paste got: {got:?}");
            assert_eq!(got, viewer_msg);
        }

        // Host -> viewer direction via `wl-copy` -> `poll()`.
        if let Ok(mut child) = std::process::Command::new("wl-copy")
            .arg("--")
            .arg("ext-wayland-host-to-viewer")
            .spawn()
        {
            let mut got_local = None;
            for _ in 0..40 {
                if let Ok(Some(snap)) = clip.poll() {
                    got_local = Some(snap);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            let snap = got_local.expect("ext-data-control should deliver local wl-copy snapshot");
            assert!(!snap.sensitive);
            let text = snap
                .data
                .iter()
                .find(|(k, _)| *k == ClipKind::Text)
                .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
            eprintln!("[live-ext] host->viewer got: {text:?}");
            assert_eq!(text.as_deref(), Some("ext-wayland-host-to-viewer"));
        }

        // Sensitive MIME suppression test: wl-copy advertising x-kde-passwordManagerHint
        // must be flagged `sensitive = true` with zero payload bytes read!
        if let Ok(mut child) = std::process::Command::new("wl-copy")
            .args(["--type", "x-kde-passwordManagerHint", "--", "super-secret-pw"])
            .spawn()
        {
            let mut got_sens = None;
            for _ in 0..40 {
                if let Ok(Some(snap)) = clip.poll() {
                    got_sens = Some(snap);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            let snap = got_sens.expect("sensitive selection should produce sensitive marker snapshot");
            eprintln!("[live-ext] sensitive snapshot: sensitive={}, data_len={}", snap.sensitive, snap.data.len());
            assert!(snap.sensitive);
            assert!(snap.data.is_empty(), "must never read bytes from sensitive selection");
        }
    }

    #[test]
    fn portal_broker_connects_eis_at_most_once_and_input_available_never_probes() {
        use nexa_media::linux::{BrokerKind, ClipboardChannel, LinuxDisplay, StreamTarget};
        use std::os::fd::OwnedFd;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SingleUsePortalBroker {
            eis_calls: Arc<AtomicUsize>,
        }

        impl SessionBroker for SingleUsePortalBroker {
            fn kind(&self) -> BrokerKind {
                BrokerKind::Portal
            }
            fn displays(&self) -> nexa_media::Result<Vec<LinuxDisplay>> {
                Ok(vec![LinuxDisplay {
                    display_id: 0,
                    connector: "DP-1".into(),
                    origin_points: (0.0, 0.0),
                    size_points: (1920.0, 1080.0),
                    size_pixels: (1920, 1080),
                    scale: 1.0,
                    refresh_hz: 60,
                    primary: true,
                    resizable: false,
                    name: "Portal-0".into(),
                    mapping_id: "portal-0".into(),
                }])
            }
            fn ensure_stream(&self, _display_id: u32) -> nexa_media::Result<StreamTarget> {
                Err(nexa_media::MediaError::Other("unused".into()))
            }
            fn connect_eis(&self) -> nexa_media::Result<OwnedFd> {
                let n = self.eis_calls.fetch_add(1, Ordering::SeqCst);
                if n > 0 {
                    return Err(nexa_media::MediaError::Other(
                        "Session is already connected".into(),
                    ));
                }
                Err(nexa_media::MediaError::Other("no mock EIS server".into()))
            }
            fn clipboard_channel(&self) -> nexa_media::Result<ClipboardChannel> {
                Ok(ClipboardChannel::None)
            }
            fn shutdown(&self) {}
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let plat = RealPlatform::from_broker(Arc::new(SingleUsePortalBroker {
            eis_calls: Arc::clone(&calls),
        }));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!plat.input_available());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let _ = plat.displays().expect("displays");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert!(!plat.input_available());
        assert!(!plat.input_available());
        assert!(plat.input_sink().is_err());
        assert!(plat.input_sink().is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "PortalBroker must never invoke ConnectToEIS more than once per session"
        );
    }

    #[test]
    fn mutter_broker_retries_eis_on_displays_and_input_sink_instead_of_latching() {
        use nexa_media::linux::{BrokerKind, ClipboardChannel, LinuxDisplay, StreamTarget};
        use std::os::fd::OwnedFd;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TransientMutterBroker {
            eis_calls: Arc<AtomicUsize>,
        }

        impl SessionBroker for TransientMutterBroker {
            fn kind(&self) -> BrokerKind {
                BrokerKind::MutterDirect
            }
            fn displays(&self) -> nexa_media::Result<Vec<LinuxDisplay>> {
                Ok(vec![LinuxDisplay {
                    display_id: 0,
                    connector: "Meta-0".into(),
                    origin_points: (0.0, 0.0),
                    size_points: (1920.0, 1080.0),
                    size_pixels: (1920, 1080),
                    scale: 1.0,
                    refresh_hz: 60,
                    primary: true,
                    resizable: false,
                    name: "Meta-0".into(),
                    mapping_id: "meta-0".into(),
                }])
            }
            fn ensure_stream(&self, _display_id: u32) -> nexa_media::Result<StreamTarget> {
                Err(nexa_media::MediaError::Other("unused".into()))
            }
            fn connect_eis(&self) -> nexa_media::Result<OwnedFd> {
                self.eis_calls.fetch_add(1, Ordering::SeqCst);
                Err(nexa_media::MediaError::Other("transient mutter restart".into()))
            }
            fn clipboard_channel(&self) -> nexa_media::Result<ClipboardChannel> {
                Ok(ClipboardChannel::None)
            }
            fn shutdown(&self) {}
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let plat = RealPlatform::from_broker(Arc::new(TransientMutterBroker {
            eis_calls: Arc::clone(&calls),
        }));
        // Startup probed once and failed transiently.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!plat.input_available());
        // `input_available()` itself must never block or reconnect.
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Refreshing `displays()` when unavailable retries once.
        let _ = plat.displays().expect("displays");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Each `input_sink()` on MutterDirect retries fresh instead of permanently latching Unavailable.
        assert!(plat.input_sink().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(plat.input_sink().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
