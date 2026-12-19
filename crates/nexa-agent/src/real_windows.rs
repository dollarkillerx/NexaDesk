//! The real Windows host (docs/WINDOWS.md stage 2): DXGI capture, Media Foundation
//! H.264, SendInput, the Windows clipboard and cursor. Everything is in physical
//! pixels, so a ScreenInfo's points and pixels are the same numbers.

use std::time::Instant;

use bytes::Bytes;
use nexa_clip::{
    ClipKind, ClipboardBackend, FormatInfo, Gen, LocalSnapshot, platform::windows::WindowsClipboard,
};
use nexa_input::{Hid, platform::windows::Injector};
use nexa_media::{
    AudioCapture, AudioEncoder, CaptureConfig, Capturer, CursorSource, Encoder, EncoderConfig,
    windows::{Display, DxgiCapturer, OpusEncoder, WasapiLoopback, WinCursorSource, displays},
};
use nexa_session::{clip::ClipPlatform, input::InputSink};

use nexa_agent::{Platform, ScreenInfo};
use nexa_media::windows::follow_input_desktop;

pub struct RealPlatform;

struct InjectorSink(Injector, CtrlAltDel);

/// Ctrl+Alt+Del from the viewer. SendInput cannot make it (Windows keeps the sequence for
/// itself), so a host running as SYSTEM asks the NexaDesk service, which may
/// (docs/WINDOWS_SERVICE.md §3). Anyone else's host just types the keys, as before.
#[derive(Default)]
struct CtrlAltDel {
    /// The Ctrl and Alt keys held, by HID usage.
    held: Vec<u16>,
}

impl CtrlAltDel {
    const KEYBOARD: u32 = 0x07;
    const CTRL: [u16; 2] = [0xE0, 0xE4];
    const ALT: [u16; 2] = [0xE2, 0xE6];
    /// Delete, and the keypad's Delete.
    const DELETE: [u16; 2] = [0x4C, 0x63];

    fn key(&mut self, hid: u32, down: bool) {
        if hid >> 16 != Self::KEYBOARD {
            return;
        }
        let usage = hid as u16;
        if Self::CTRL.contains(&usage) || Self::ALT.contains(&usage) {
            self.held.retain(|&u| u != usage);
            if down {
                self.held.push(usage);
            }
        } else if down
            && Self::DELETE.contains(&usage)
            && self.held.iter().any(|u| Self::CTRL.contains(u))
            && self.held.iter().any(|u| Self::ALT.contains(u))
            && nexa_user::is_system()
        {
            // Off the input thread: the service answers in a moment.
            let _ = std::thread::Builder::new()
                .name("ctrl-alt-del".into())
                .spawn(ask_service_for_sas);
        }
    }

    fn set(&mut self, pressed: &[u32]) {
        self.held.clear();
        for &hid in pressed {
            self.key(hid, true);
        }
    }
}

/// Asks the service (nexa-service, its `\\.\pipe\nexadesk-service`) to send Ctrl+Alt+Del.
fn ask_service_for_sas() {
    use std::io::{BufRead, BufReader, Write};
    let result = (|| -> std::io::Result<String> {
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(r"\\.\pipe\nexadesk-service")?;
        pipe.write_all(b"\"sas\"\n")?;
        let mut answer = String::new();
        BufReader::new(pipe).read_line(&mut answer)?;
        Ok(answer.trim().to_owned())
    })();
    match result {
        Ok(answer) if answer == "\"done\"" => eprintln!("nexa-agent: sent Ctrl+Alt+Del"),
        Ok(answer) => eprintln!("nexa-agent: Ctrl+Alt+Del not sent: {answer}"),
        Err(e) => eprintln!("nexa-agent: Ctrl+Alt+Del not sent: the service: {e}"),
    }
}

/// Input goes to the desktop receiving it now: a UAC prompt's or the lock screen's when this
/// host runs as SYSTEM (docs/WINDOWS_SERVICE.md §4). Otherwise nothing changes.
impl InputSink for InjectorSink {
    fn key(&mut self, hid: u32, down: bool, repeat: bool, now: Instant) {
        follow_input_desktop(false);
        if !repeat {
            self.1.key(hid, down);
        }
        self.0.key(Hid(hid), down, repeat, now);
    }
    fn move_absolute(&mut self, x: f64, y: f64) {
        follow_input_desktop(false);
        self.0.move_absolute(x, y);
    }
    fn move_relative(&mut self, dx: i32, dy: i32) {
        follow_input_desktop(false);
        self.0.move_relative(dx, dy);
    }
    fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, now: Instant) {
        follow_input_desktop(false);
        self.0.button(button, down, at, now);
    }
    fn wheel(&mut self, dx: i32, dy: i32) {
        follow_input_desktop(false);
        self.0.wheel(dx, dy);
    }
    fn text(&mut self, text: &str) {
        follow_input_desktop(false);
        self.0.text(text);
    }
    fn apply_key_state(&mut self, pressed: &[u32], now: Instant) {
        follow_input_desktop(false);
        self.1.set(pressed);
        self.0.apply_key_state(pressed, now);
    }
    fn poll_timeout(&mut self, now: Instant) {
        self.0.poll_timeout(now);
    }
    fn release_all(&mut self, now: Instant) {
        follow_input_desktop(false);
        self.1.set(&[]);
        self.0.release_all(now);
    }
    fn system(&mut self, action: nexa_session::proto::SystemAction, _now: Instant) {
        match action {
            // Win+L cannot be typed with SendInput: Windows keeps it for itself.
            nexa_session::proto::SystemAction::LockScreen => {
                follow_input_desktop(true);
                // SAFETY: no arguments; it only asks Windows to lock this session.
                if unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() } == 0 {
                    eprintln!(
                        "nexa-agent: could not lock the screen: {}",
                        std::io::Error::last_os_error()
                    );
                } else {
                    eprintln!("nexa-agent: locked the screen, as the viewer asked");
                }
            }
        }
    }
}

struct Clipboard(WindowsClipboard);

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

fn describe(d: &Display, index: usize) -> ScreenInfo {
    let (x, y, w, h) = d.rect;
    let uid = if !d.monitor_path.is_empty() {
        nexa_agent::stable_display_uid(&format!(
            "win:ccd:{}:{}",
            d.adapter_path.to_ascii_lowercase(),
            d.monitor_path.to_ascii_lowercase()
        ))
    } else if d.has_ccd_target && d.adapter_luid != (0, 0) {
        nexa_agent::stable_display_uid(&format!(
            "win:luid:{}:{}:{}",
            d.adapter_luid.0, d.adapter_luid.1, d.target_id
        ))
    } else {
        nexa_agent::stable_display_uid(&format!(
            "win:gdi:{}:{}:{}",
            d.adapter_luid.0, d.adapter_luid.1, d.name
        ))
    };
    ScreenInfo {
        display_id: d.id,
        uid,
        origin_points: (f64::from(x), f64::from(y)),
        size_points: (f64::from(w), f64::from(h)),
        size_pixels: (w, h),
        refresh_hz: d.refresh_hz,
        name: if d.primary {
            "Main display".to_owned()
        } else {
            format!("Display {}", index + 1)
        },
        resizable: d.resizable,
        scale_x100: d.scale_x100,
    }
}

impl Platform for RealPlatform {
    fn screen(&self) -> Result<ScreenInfo, String> {
        let all = displays()?;
        all.first()
            .map(|d| describe(d, 0))
            .ok_or_else(|| "no display".to_owned())
    }

    fn displays(&self) -> Result<Vec<ScreenInfo>, String> {
        Ok(displays()?
            .iter()
            .enumerate()
            .map(|(i, d)| describe(d, i))
            .collect())
    }

    fn cursor_source(&self) -> Option<Box<dyn CursorSource>> {
        Some(Box::new(WinCursorSource::new()))
    }

    /// What the default output device plays, whichever display is shown.
    fn audio_capture(&self, _display_id: u32) -> Result<Box<dyn AudioCapture>, String> {
        WasapiLoopback::start()
            .map(|c| Box::new(c) as Box<dyn AudioCapture>)
            .map_err(|e| e.to_string())
    }

    fn audio_encoder(&self) -> Result<Box<dyn AudioEncoder>, String> {
        OpusEncoder::new(nexa_session::audio::OPUS_BITRATE)
            .map(|e| Box::new(e) as Box<dyn AudioEncoder>)
            .map_err(|e| e.to_string())
    }

    fn capturer(&self, config: CaptureConfig) -> nexa_media::Result<Box<dyn Capturer>> {
        Ok(Box::new(DxgiCapturer::new(config)?))
    }

    fn agent_view(&self) -> Option<std::sync::Arc<dyn nexa_agent::agent_view::AgentView>> {
        Some(std::sync::Arc::new(crate::win_view::WinView))
    }

    fn keep_display_awake(&self) -> Option<Box<dyn Send>> {
        // Windows ties the request to a thread: one of its own, until the guard goes.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("nexa-agent-awake".into())
            .spawn(move || {
                let _awake = nexa_media::windows::DisplayAwake::hold();
                let _ = rx.recv();
            })
            .ok()?;
        Some(Box::new(tx))
    }

    fn encoder(&self, config: EncoderConfig) -> nexa_media::Result<Box<dyn Encoder>> {
        nexa_media::windows::encoder(config)
    }

    fn encoder_for(
        &self,
        config: EncoderConfig,
        force_software: bool,
    ) -> nexa_media::Result<Box<dyn Encoder>> {
        nexa_media::windows::encoder_with_policy(config, force_software)
    }

    fn hardware_encoder_active(&self) -> bool {
        nexa_media::windows::hardware_h264()
    }

    fn sw_profile(&self) -> Option<nexa_media::sw_probe::SwEncodeProfile> {
        Some(nexa_media::windows::sw_profile())
    }

    fn input_available(&self) -> bool {
        true
    }

    fn input_sink(&self) -> Result<Box<dyn InputSink>, String> {
        Ok(Box::new(InjectorSink(
            Injector::new(),
            CtrlAltDel::default(),
        )))
    }

    fn clipboard(&self) -> Result<Box<dyn ClipPlatform>, String> {
        Ok(Box::new(Clipboard(WindowsClipboard::new())))
    }

    fn resize_display(
        &self,
        display_uid: u64,
        _display_id: u32,
        req_w: u32,
        req_h: u32,
        scale_x100: u32,
        max_w: u32,
        max_h: u32,
        max_pixels: u64,
        allow_dpi_sync: bool,
        journal: Option<&nexa_agent::DisplayRestoreJournal>,
        can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<Vec<u64>, String> {
        use nexa_media::display_mode::{
            DisplayRect, DisplayRestoreEntry, choose_best_mode, compute_target_pixels,
            is_significant_resize, reflow_display_rects,
        };
        use nexa_media::windows::display_mode::{
            DisplayUpdate, apply_display_updates_atomic, enumerate_modes,
        };

        let all = displays()?;
        let mut infos: Vec<(Display, ScreenInfo)> = all
            .into_iter()
            .enumerate()
            .map(|(i, d)| {
                let s = describe(&d, i);
                (d, s)
            })
            .collect();
        let mut screen_list: Vec<ScreenInfo> = infos.iter().map(|(_, s)| s.clone()).collect();
        nexa_agent::disambiguate_display_uids(&mut screen_list);
        for ((_, s), disambig) in infos.iter_mut().zip(screen_list.into_iter()) {
            s.uid = disambig.uid;
        }

        let (target_d, target_s) = infos
            .iter()
            .find(|(_, s)| s.uid == display_uid)
            .ok_or_else(|| "target display not found".to_owned())?;

        let (want_w, want_h) = compute_target_pixels(
            req_w,
            req_h,
            scale_x100,
            allow_dpi_sync,
            max_w,
            max_h,
            max_pixels,
        );
        let available = enumerate_modes(&target_d.name);
        let chosen = choose_best_mode(&available, want_w, want_h, max_w, max_h, max_pixels)
            .ok_or_else(|| format!("no supported mode within {max_w}x{max_h} for {}", target_d.name))?;

        if !is_significant_resize(
            target_d.rect.2,
            target_d.rect.3,
            chosen.width,
            chosen.height,
        ) {
            return Ok(Vec::new());
        }

        let rects: Vec<DisplayRect> = infos
            .iter()
            .map(|(d, s)| DisplayRect {
                uid: s.uid,
                x: d.rect.0,
                y: d.rect.1,
                width: d.rect.2,
                height: d.rect.3,
            })
            .collect();
        let (updated_rects, touched_uids) =
            reflow_display_rects(&rects, target_s.uid, chosen.width, chosen.height);
        for &uid in &touched_uids {
            if !can_touch(uid) {
                return Err("reflow would disturb a display not exclusively owned or resizable".into());
            }
        }

        if let Some(j) = journal {
            let originals: Vec<DisplayRestoreEntry> = touched_uids
                .iter()
                .filter_map(|&uid| infos.iter().find(|(_, s)| s.uid == uid))
                .map(|(d, s)| DisplayRestoreEntry {
                    display_uid: s.uid,
                    device_name: d.name.clone(),
                    monitor_path: d.monitor_path.clone(),
                    adapter_path: d.adapter_path.clone(),
                    adapter_luid_hi: d.adapter_luid.0,
                    adapter_luid_lo: d.adapter_luid.1,
                    target_id: d.target_id,
                    has_target_id: d.has_ccd_target,
                    width: d.rect.2,
                    height: d.rect.3,
                    refresh_hz: d.refresh_hz,
                    pos_x: d.rect.0,
                    pos_y: d.rect.1,
                    dpi_scale_x100: d.scale_x100,
                })
                .collect();
            nexa_user::as_user(|| j.record_originals(&originals))
                .map_err(|e| format!("write display-restore journal: {e}"))?;
        }

        let updates: Vec<DisplayUpdate> = touched_uids
            .iter()
            .filter_map(|&uid| {
                let (d, _) = infos.iter().find(|(_, s)| s.uid == uid)?;
                let r = updated_rects.iter().find(|r| r.uid == uid)?;
                Some(DisplayUpdate {
                    display_uid: uid,
                    device_name: d.name.clone(),
                    monitor_path: d.monitor_path.clone(),
                    adapter_path: d.adapter_path.clone(),
                    adapter_luid: d.adapter_luid,
                    target_id: d.target_id,
                    has_target_id: d.has_ccd_target,
                    width: r.width,
                    height: r.height,
                    refresh_hz: if uid == target_s.uid {
                        chosen.refresh_hz
                    } else {
                        d.refresh_hz
                    },
                    pos_x: r.x,
                    pos_y: r.y,
                    require_resizable: false,
                })
            })
            .collect();
        let applied = apply_display_updates_atomic(&updates, true, &[])?;
        let (aw, ah, ahz) = applied
            .iter()
            .find(|a| a.display_uid == target_s.uid)
            .map_or((chosen.width, chosen.height, chosen.refresh_hz), |a| {
                (a.width, a.height, a.refresh_hz)
            });
        eprintln!(
            "nexa-agent: resized Windows virtual display {} to {}x{}@{}Hz (non-persistent)",
            target_d.name, aw, ah, ahz
        );
        Ok(touched_uids)
    }

    fn restore_displays(
        &self,
        journal: Option<&nexa_agent::DisplayRestoreJournal>,
        require_resizable: bool,
        extra_resizable: &[String],
        can_touch: &dyn Fn(u64) -> bool,
    ) -> Result<(), String> {
        let Some(j) = journal else {
            return Ok(());
        };
        let entries = nexa_user::as_user(|| j.load_checked())
            .map_err(|e| format!("read display-restore journal: {e}"))?;
        if entries.is_empty() {
            return Ok(());
        }
        follow_input_desktop(true);
        // Resolve every journal entry against live displays and enforce watcher ownership
        // (`can_touch`) before touching any monitor so an earlier unmatched entry that
        // reconnected under another active viewer is never mutated underneath them.
        let live: Vec<(Display, ScreenInfo)> = displays()?
            .into_iter()
            .enumerate()
            .map(|(i, d)| {
                let s = describe(&d, i);
                (d, s)
            })
            .collect();
        let mut eligible: Vec<nexa_media::display_mode::DisplayRestoreEntry> = Vec::new();
        for entry in &entries {
            let matched = live.iter().find(|(d, _)| {
                if !entry.monitor_path.is_empty() {
                    d.monitor_path.eq_ignore_ascii_case(&entry.monitor_path)
                        && (entry.adapter_path.is_empty()
                            || d.adapter_path.eq_ignore_ascii_case(&entry.adapter_path))
                } else if (entry.has_target_id || entry.target_id != 0)
                    && (entry.adapter_luid_hi != 0 || entry.adapter_luid_lo != 0)
                {
                    d.has_ccd_target
                        && d.adapter_luid == (entry.adapter_luid_hi, entry.adapter_luid_lo)
                        && d.target_id == entry.target_id
                } else {
                    false
                }
            });
            let Some((_, s)) = matched else {
                continue;
            };
            if !can_touch(s.uid) {
                continue;
            }
            eligible.push(entry.clone());
        }
        if eligible.is_empty() {
            return Err(format!(
                "0 of {} display-restore entry/entries currently eligible for restore; retained in journal",
                entries.len()
            ));
        }
        let restored_indices = nexa_media::windows::display_mode::replay_restore_entries(
            &eligible,
            require_resizable,
            extra_resizable,
        )?;
        let restored_entries: Vec<_> = restored_indices
            .into_iter()
            .filter_map(|idx| eligible.get(idx).cloned())
            .collect();
        nexa_user::as_user(|| j.remove_entries(&restored_entries))
            .map_err(|e| format!("update display-restore journal: {e}"))?;
        let remaining = entries.len().saturating_sub(restored_entries.len());
        if remaining > 0 {
            return Err(format!(
                "restored {} of {} display(s); {remaining} unmatched, watched, or unverified entry/entries retained in journal",
                restored_entries.len(),
                entries.len()
            ));
        }
        eprintln!(
            "nexa-agent: restored {} Windows virtual display(s) to pre-session mode",
            restored_entries.len()
        );
        Ok(())
    }
}
