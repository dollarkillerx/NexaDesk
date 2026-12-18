//! Linux Wayland EIS (`libei`) input injector using pure-Rust `reis`.
//!
//! Connects over the Unix socket fd returned by `RemoteDesktop.ConnectToEIS` (both
//! GNOME Mutter and `xdg-desktop-portal`). Performs the synchronous EIS sender
//! handshake, binds keyboard/pointer/button/scroll(/text) capabilities on the seat,
//! records `ei_device` regions (`mapping_id`, logical offset/size, scale) as the
//! canonical input coordinate space, parses `ei_keyboard` XKB keymaps via `dlopen`
//! `libxkbcommon.so.0` for layout-accurate `text()`, and maintains the 3 s held-key
//! watchdog (§7.5).

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_char, c_int, c_void};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reis::{Interface, Object, PendingRequestResult, ei};

use crate::{Hid, keytable::hid_to_evdev};

const INTERFACES: &[(&str, u32)] = &[
    ("ei_callback", 1),
    ("ei_connection", 1),
    ("ei_seat", 1),
    // Version 2 enables `ei_device.region_mapping_id` for matching virtual/portal streams.
    ("ei_device", 2),
    ("ei_pingpong", 1),
    ("ei_keyboard", 1),
    ("ei_pointer", 1),
    ("ei_pointer_absolute", 1),
    ("ei_button", 1),
    ("ei_scroll", 1),
    ("ei_text", 1),
];

/// Linux evdev key / button codes (`<linux/input-event-codes.h>`).
const KEY_LEFTSHIFT: u32 = 42;
const KEY_ENTER: u32 = 28;
const KEY_TAB: u32 = 15;
const KEY_SPACE: u32 = 57;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Releases all held keys if no `KeyStateSync` arrives within this window (§7.5).
const KEY_SYNC_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound on XKB keymap fd size read from EIS (prevents malformed giant reads).
const MAX_KEYMAP_BYTES: usize = 4 * 1024 * 1024;

/// Logical input region reported by EIS `ei_device.region` (+ `region_mapping_id`).
#[derive(Clone, Debug, PartialEq)]
pub struct EisRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub mapping_id: Option<String>,
}

#[derive(Default)]
struct SeatInfo {
    capabilities: HashMap<String, u64>,
}

#[derive(Default)]
struct DeviceInfo {
    interfaces: HashMap<String, Object>,
    regions: Vec<EisRegion>,
    pending_mapping_id: Option<String>,
    resumed: bool,
    emulating: bool,
}

impl DeviceInfo {
    fn iface<T: Interface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }
}

/// Result of attempting to inject text via EIS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextInjectResult {
    /// Delivered directly via `ei_text` or keymap-verified key presses.
    Injected,
    /// Could not be typed with the active keymap (e.g. CJK without `ei_text`):
    /// caller should place it in the synthetic clipboard slot and notify the viewer.
    NeedsClipboard,
}

pub struct Injector {
    ctx: ei::Context,
    started_at: Instant,
    seats: HashMap<ei::Seat, SeatInfo>,
    devices: HashMap<ei::Device, DeviceInfo>,
    keymap: Option<XkbReverseMap>,
    last_serial: u32,
    sequence: u32,
    held: HashSet<u32>,
    held_buttons: HashSet<u32>,
    last_sync: Instant,
    disconnected: bool,
}

impl Injector {
    /// Connects and completes the EIS sender handshake on `fd` (from `ConnectToEIS`).
    pub fn from_eis_fd(fd: OwnedFd) -> Result<Self, String> {
        let stream = UnixStream::from(fd);
        stream
            .set_nonblocking(true)
            .map_err(|e| format!("EIS set_nonblocking: {e}"))?;
        let ctx = ei::Context::new(stream).map_err(|e| format!("EIS Context::new: {e}"))?;

        let now = Instant::now();
        let mut inj = Self {
            ctx,
            started_at: now,
            seats: HashMap::new(),
            devices: HashMap::new(),
            keymap: None,
            last_serial: 0,
            sequence: 1,
            held: HashSet::new(),
            held_buttons: HashSet::new(),
            last_sync: now,
            disconnected: false,
        };

        // Drive handshake until we receive resumed keyboard + pointer devices, EOF, or 2 s elapse.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            inj.pump_events();
            if inj.disconnected {
                break;
            }
            let have_kbd = inj.find_device::<ei::Keyboard>().is_some();
            let have_ptr = inj.find_device::<ei::PointerAbsolute>().is_some()
                || inj.find_device::<ei::Pointer>().is_some();
            if have_kbd && have_ptr {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(inj)
    }

    /// True if the underlying EIS socket reached EOF, received a `Disconnected` event,
    /// or hit a fatal I/O error.
    pub fn is_disconnected(&mut self) -> bool {
        self.pump_events();
        self.disconnected
    }

    /// True if EIS handshake yielded at least one resumed keyboard or pointer device
    /// and the connection has not disconnected.
    pub fn is_ready(&mut self) -> bool {
        self.pump_events();
        !self.disconnected
            && (self.find_device::<ei::Keyboard>().is_some()
                || self.find_device::<ei::PointerAbsolute>().is_some()
                || self.find_device::<ei::Pointer>().is_some())
    }

    /// True if the compositor advertised `ei_text` (`libei >= 1.6`).
    pub fn supports_ei_text(&mut self) -> bool {
        self.pump_events();
        self.find_device::<ei::Text>().is_some()
    }

    /// All logical regions reported by the absolute pointer device (canonical EIS coordinates).
    pub fn regions(&mut self) -> Vec<EisRegion> {
        self.pump_events();
        for info in self.devices.values() {
            if info.iface::<ei::PointerAbsolute>().is_some() && !info.regions.is_empty() {
                return info.regions.clone();
            }
        }
        for info in self.devices.values() {
            if !info.regions.is_empty() {
                return info.regions.clone();
            }
        }
        Vec::new()
    }

    /// Finds the EIS region matching `mapping_id` (e.g. from ScreenCast `Parameters["mapping-id"]`).
    pub fn region_for_mapping(&mut self, mapping_id: &str) -> Option<EisRegion> {
        if mapping_id.is_empty() {
            return None;
        }
        self.regions()
            .into_iter()
            .find(|r| r.mapping_id.as_deref() == Some(mapping_id))
    }

    fn timestamp_us(&self) -> u64 {
        self.started_at.elapsed().as_micros() as u64
    }

    fn flush(&mut self) {
        if let Err(e) = self.ctx.flush()
            && e.kind() != io::ErrorKind::WouldBlock
            && e.kind() != io::ErrorKind::Interrupted
        {
            self.disconnected = true;
        }
    }

    fn pump_events(&mut self) {
        if self.disconnected {
            return;
        }
        loop {
            // Note: in `reis` 0.7, `ctx.read()` converts `EWOULDBLOCK`/`EAGAIN` into `Ok(0)`
            // when no bytes are ready, and reports true peer EOF as `Err(UnexpectedEof)`.
            match self.ctx.read() {
                Ok(n) if n > 0 => {}
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.disconnected = true;
                    break;
                }
            }
        }
        let mut dirty = false;
        while let Some(res) = self.ctx.pending_event() {
            let ev = match res {
                PendingRequestResult::Request(ev) => ev,
                PendingRequestResult::InvalidObject(_) | PendingRequestResult::ParseError(_) => {
                    continue;
                }
            };
            match ev {
                ei::Event::Handshake(hs, req) => match req {
                    ei::handshake::Event::HandshakeVersion { .. } => {
                        hs.handshake_version(1);
                        hs.name("nexadesk");
                        hs.context_type(ei::handshake::ContextType::Sender);
                        for &(iface, ver) in INTERFACES {
                            hs.interface_version(iface, ver);
                        }
                        hs.finish();
                        dirty = true;
                    }
                    ei::handshake::Event::Connection { serial, .. } => {
                        self.last_serial = serial;
                    }
                    _ => {}
                },
                ei::Event::Connection(_, req) => match req {
                    ei::connection::Event::Seat { seat } => {
                        self.seats.insert(seat, SeatInfo::default());
                    }
                    ei::connection::Event::Ping { ping } => {
                        ping.done(0);
                        dirty = true;
                    }
                    ei::connection::Event::Disconnected { .. } => {
                        self.disconnected = true;
                    }
                    _ => {}
                },
                ei::Event::Seat(seat, req) => {
                    let info = self.seats.entry(seat.clone()).or_default();
                    match req {
                        ei::seat::Event::Capability { mask, interface } => {
                            info.capabilities.insert(interface, mask);
                        }
                        ei::seat::Event::Done => {
                            let mut mask = 0u64;
                            for want in [
                                "ei_keyboard",
                                "ei_pointer",
                                "ei_pointer_absolute",
                                "ei_button",
                                "ei_scroll",
                                "ei_text",
                            ] {
                                if let Some(&m) = info.capabilities.get(want) {
                                    mask |= m;
                                }
                            }
                            if mask != 0 {
                                seat.bind(mask);
                                dirty = true;
                            }
                        }
                        ei::seat::Event::Device { device } => {
                            self.devices.insert(device, DeviceInfo::default());
                        }
                        _ => {}
                    }
                }
                ei::Event::Device(dev, req) => {
                    let info = self.devices.entry(dev.clone()).or_default();
                    match req {
                        ei::device::Event::Interface { object } => {
                            info.interfaces
                                .insert(object.interface().to_owned(), object);
                        }
                        ei::device::Event::RegionMappingId { mapping_id } => {
                            info.pending_mapping_id = Some(mapping_id);
                        }
                        ei::device::Event::Region {
                            offset_x,
                            offset_y,
                            width,
                            hight,
                            scale,
                        } => {
                            let mapping_id = info.pending_mapping_id.take();
                            info.regions.push(EisRegion {
                                x: offset_x,
                                y: offset_y,
                                width,
                                height: hight,
                                scale,
                                mapping_id,
                            });
                        }
                        ei::device::Event::Resumed { serial } => {
                            self.last_serial = serial;
                            info.resumed = true;
                            if !info.emulating {
                                let seq = self.sequence;
                                self.sequence = self.sequence.wrapping_add(1);
                                dev.start_emulating(self.last_serial, seq);
                                info.emulating = true;
                                dirty = true;
                            }
                        }
                        ei::device::Event::Paused { serial } => {
                            self.last_serial = serial;
                            info.resumed = false;
                            if info.emulating {
                                dev.stop_emulating(self.last_serial);
                                info.emulating = false;
                                dirty = true;
                            }
                        }
                        ei::device::Event::Destroyed { serial } => {
                            self.last_serial = serial;
                            self.devices.remove(&dev);
                        }
                        _ => {}
                    }
                }
                ei::Event::Keyboard(_, req) => {
                    if let ei::keyboard::Event::Keymap {
                        keymap_type,
                        size,
                        keymap,
                    } = req
                        && keymap_type == ei::keyboard::KeymapType::Xkb
                        && let Some(text) = read_keymap_fd(keymap, size as usize)
                        && let Some(parsed) = XkbReverseMap::from_keymap_str(&text)
                    {
                        self.keymap = Some(parsed);
                    }
                }
                _ => {}
            }
        }
        if dirty {
            self.flush();
        }
    }

    fn find_device<T: Interface>(&self) -> Option<(ei::Device, T)> {
        for (dev, info) in &self.devices {
            if info.resumed
                && let Some(iface) = info.iface::<T>()
            {
                return Some((dev.clone(), iface));
            }
        }
        None
    }

    fn finish_frame(&mut self, dev: &ei::Device) {
        dev.frame(self.last_serial, self.timestamp_us());
        self.flush();
    }

    fn emit_evdev_key(&mut self, evdev: u32, down: bool) {
        if let Some((dev, kbd)) = self.find_device::<ei::Keyboard>() {
            let state = if down {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            };
            kbd.key(evdev, state);
            self.finish_frame(&dev);
        }
    }

    pub fn key(&mut self, hid: Hid, down: bool, repeat: bool, now: Instant) {
        self.pump_events();
        if repeat {
            // Wayland compositors generate key repeat natively from press/release.
            return;
        }
        let Some(evdev) = hid_to_evdev(hid) else {
            return;
        };
        if down {
            if !self.held.insert(hid.0) {
                return;
            }
        } else if !self.held.remove(&hid.0) {
            return;
        }
        self.last_sync = now;
        self.emit_evdev_key(u32::from(evdev), down);
    }

    pub fn move_absolute(&mut self, x: f64, y: f64) {
        self.pump_events();
        if let Some((dev, ptr)) = self.find_device::<ei::PointerAbsolute>() {
            ptr.motion_absolute(x as f32, y as f32);
            self.finish_frame(&dev);
        }
    }

    pub fn move_relative(&mut self, dx: i32, dy: i32) {
        self.pump_events();
        if let Some((dev, ptr)) = self.find_device::<ei::Pointer>() {
            ptr.motion_relative(dx as f32, dy as f32);
            self.finish_frame(&dev);
        }
    }

    pub fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, now: Instant) {
        self.pump_events();
        let ev_btn = match button {
            0 => BTN_LEFT,
            1 => BTN_RIGHT,
            2 => BTN_MIDDLE,
            3 => BTN_SIDE,
            4 => BTN_EXTRA,
            _ => return,
        };
        if let Some((x, y)) = at
            && let Some((dev, ptr)) = self.find_device::<ei::PointerAbsolute>()
        {
            ptr.motion_absolute(x as f32, y as f32);
            self.finish_frame(&dev);
        }
        if down {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        self.last_sync = now;
        if let Some((dev, btn)) = self.find_device::<ei::Button>() {
            let state = if down {
                ei::button::ButtonState::Press
            } else {
                ei::button::ButtonState::Released
            };
            btn.button(ev_btn, state);
            self.finish_frame(&dev);
        }
    }

    pub fn wheel(&mut self, dx: i32, dy: i32) {
        self.pump_events();
        if let Some((dev, scr)) = self.find_device::<ei::Scroll>() {
            // Wire convention: positive dy = scroll up, positive dx = scroll right.
            // libei scroll_discrete uses v120 units (120 per detent); positive Y = scroll down.
            scr.scroll_discrete(dx.saturating_mul(120), (-dy).saturating_mul(120));
            self.finish_frame(&dev);
        }
    }

    /// Injects UTF-8 text:
    /// 1. `ei_text` (`libei >= 1.6`) when advertised by the compositor.
    /// 2. Keymap-verified `xkbcommon` reverse lookup (`keysym -> (evdev, shift)`) using
    ///    the real XKB keymap provided by `ei_keyboard` (never guesses US layout on DE/FR/Dvorak).
    /// 3. Otherwise returns [`TextInjectResult::NeedsClipboard`] so the caller places the text
    ///    into the dedicated synthetic clipboard slot without clobbering host clipboard.
    pub fn text(&mut self, text: &str) -> TextInjectResult {
        self.pump_events();
        if let Some((dev, ei_text)) = self.find_device::<ei::Text>() {
            ei_text.utf8(text);
            self.finish_frame(&dev);
            return TextInjectResult::Injected;
        }
        let Some(ref keymap) = self.keymap else {
            return TextInjectResult::NeedsClipboard;
        };
        // Pre-validate every char before emitting any keystrokes so partial typing never happens.
        let mut plan: Vec<(u32, bool)> = Vec::with_capacity(text.len());
        for ch in text.chars() {
            if let Some(stroke) = keymap.lookup(ch) {
                plan.push(stroke);
            } else {
                return TextInjectResult::NeedsClipboard;
            }
        }
        for (evdev, shift) in plan {
            if shift {
                self.emit_evdev_key(KEY_LEFTSHIFT, true);
            }
            self.emit_evdev_key(evdev, true);
            self.emit_evdev_key(evdev, false);
            if shift {
                self.emit_evdev_key(KEY_LEFTSHIFT, false);
            }
        }
        TextInjectResult::Injected
    }

    pub fn apply_key_state(&mut self, pressed: &[u32], now: Instant) {
        self.pump_events();
        self.last_sync = now;
        let to_release: Vec<u32> = self
            .held
            .iter()
            .copied()
            .filter(|k| !pressed.contains(k))
            .collect();
        for raw in to_release {
            self.key(Hid(raw), false, false, now);
        }
    }

    pub fn poll_timeout(&mut self, now: Instant) {
        self.pump_events();
        if (!self.held.is_empty() || !self.held_buttons.is_empty())
            && now.duration_since(self.last_sync) >= KEY_SYNC_TIMEOUT
        {
            self.release_all(now);
        }
    }

    pub fn release_all(&mut self, now: Instant) {
        let held: Vec<u32> = self.held.iter().copied().collect();
        for raw in held {
            self.key(Hid(raw), false, false, now);
        }
        let buttons: Vec<u32> = self.held_buttons.iter().copied().collect();
        for b in buttons {
            self.button(b, false, None, now);
        }
    }
}

fn read_keymap_fd(fd: OwnedFd, declared_size: usize) -> Option<String> {
    if declared_size == 0 || declared_size > MAX_KEYMAP_BYTES {
        return None;
    }
    let mut file = std::fs::File::from(fd);
    let mut buf = Vec::with_capacity(declared_size);
    (&mut file)
        .take(MAX_KEYMAP_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

// -----------------------------------------------------------------------------
// Dynamic `libxkbcommon.so.0` XKB reverse keymap lookup (zero compile-time C dep)
// -----------------------------------------------------------------------------

type XkbContextNew = unsafe extern "C" fn(u32) -> *mut c_void;
type XkbContextUnref = unsafe extern "C" fn(*mut c_void);
type XkbKeymapNewFromString =
    unsafe extern "C" fn(*mut c_void, *const c_char, u32, u32) -> *mut c_void;
type XkbKeymapUnref = unsafe extern "C" fn(*mut c_void);
type XkbKeymapMinKeycode = unsafe extern "C" fn(*mut c_void) -> u32;
type XkbKeymapMaxKeycode = unsafe extern "C" fn(*mut c_void) -> u32;
type XkbKeymapNumLevels = unsafe extern "C" fn(*mut c_void, u32, u32) -> u32;
type XkbKeymapKeyGetSyms =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const u32) -> c_int;
type XkbKeysymToUtf32 = unsafe extern "C" fn(u32) -> u32;

struct XkbApi {
    context_new: XkbContextNew,
    context_unref: XkbContextUnref,
    keymap_new_from_string: XkbKeymapNewFromString,
    keymap_unref: XkbKeymapUnref,
    keymap_min_keycode: XkbKeymapMinKeycode,
    keymap_max_keycode: XkbKeymapMaxKeycode,
    keymap_num_levels: XkbKeymapNumLevels,
    keymap_key_get_syms: XkbKeymapKeyGetSyms,
    keysym_to_utf32: XkbKeysymToUtf32,
}

// SAFETY: Function pointers loaded from a shared library kept alive for process lifetime.
unsafe impl Send for XkbApi {}
unsafe impl Sync for XkbApi {}

fn xkb_api() -> Option<&'static XkbApi> {
    static API: OnceLock<Option<XkbApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let soname = CString::new("libxkbcommon.so.0").ok()?;
        let handle = libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if handle.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).ok()?;
                let p = libc::dlsym(handle, cname.as_ptr());
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }
        Some(XkbApi {
            context_new: sym!("xkb_context_new", XkbContextNew),
            context_unref: sym!("xkb_context_unref", XkbContextUnref),
            keymap_new_from_string: sym!("xkb_keymap_new_from_string", XkbKeymapNewFromString),
            keymap_unref: sym!("xkb_keymap_unref", XkbKeymapUnref),
            keymap_min_keycode: sym!("xkb_keymap_min_keycode", XkbKeymapMinKeycode),
            keymap_max_keycode: sym!("xkb_keymap_max_keycode", XkbKeymapMaxKeycode),
            keymap_num_levels: sym!("xkb_keymap_num_levels_for_key", XkbKeymapNumLevels),
            keymap_key_get_syms: sym!("xkb_keymap_key_get_syms_by_level", XkbKeymapKeyGetSyms),
            keysym_to_utf32: sym!("xkb_keysym_to_utf32", XkbKeysymToUtf32),
        })
    })
    .as_ref()
}

/// Reverse lookup from Unicode `char` to `(evdev_keycode, shift_required)` derived
/// strictly from the compositor's XKB keymap.
pub struct XkbReverseMap {
    chars: HashMap<char, (u32, bool)>,
}

impl XkbReverseMap {
    /// Parses a textual XKB keymap (format `XKB_KEYMAP_FORMAT_TEXT_V1 = 1`) via `libxkbcommon.so.0`.
    pub fn from_keymap_str(keymap_text: &str) -> Option<Self> {
        let api = xkb_api()?;
        let c_text = CString::new(keymap_text).ok()?;
        let mut chars: HashMap<char, (u32, bool)> = HashMap::new();

        unsafe {
            let ctx = (api.context_new)(0);
            if ctx.is_null() {
                return None;
            }
            // XKB_KEYMAP_FORMAT_TEXT_V1 = 1, flags = 0
            let km = (api.keymap_new_from_string)(ctx, c_text.as_ptr(), 1, 0);
            if km.is_null() {
                (api.context_unref)(ctx);
                return None;
            }
            let min_kc = (api.keymap_min_keycode)(km);
            let max_kc = (api.keymap_max_keycode)(km).min(min_kc.saturating_add(1024));
            // Scan level 0 first, then level 1 (Shift) so unshifted keys always win.
            for level in 0u32..=1u32 {
                let shift = level == 1;
                for kc in min_kc..=max_kc {
                    // XKB keycodes are evdev + 8.
                    let Some(evdev) = kc.checked_sub(8) else {
                        continue;
                    };
                    let levels = (api.keymap_num_levels)(km, kc, 0);
                    if level >= levels {
                        continue;
                    }
                    let mut syms: *const u32 = std::ptr::null();
                    let n = (api.keymap_key_get_syms)(km, kc, 0, level, &mut syms);
                    if n == 1 && !syms.is_null() {
                        let sym = *syms;
                        let cp = (api.keysym_to_utf32)(sym);
                        if cp != 0
                            && let Some(ch) = char::from_u32(cp)
                            && !ch.is_control()
                        {
                            chars.entry(ch).or_insert((evdev, shift));
                        }
                    }
                }
            }
            (api.keymap_unref)(km);
            (api.context_unref)(ctx);
        }

        Some(Self { chars })
    }

    pub fn lookup(&self, ch: char) -> Option<(u32, bool)> {
        match ch {
            '\n' | '\r' => Some((KEY_ENTER, false)),
            '\t' => Some((KEY_TAB, false)),
            ' ' => Some((KEY_SPACE, false)),
            _ => self.chars.get(&ch).copied(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xkb_reverse_map_respects_qwertz_layout_when_libxkbcommon_is_present() {
        // Minimal XKB keymap with swapped Y (evdev 44 = <AB01>) and Z (evdev 21 = <AD06>)
        // as on German QWERTZ keyboards.
        const MINIMAL_DE_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8;
        maximum = 255;
        <AD06> = 29;
        <AB01> = 52;
        <LFSH> = 50;
    };
    xkb_types "test" {
        type "ALPHABETIC" {
            modifiers = Shift;
            map[Shift] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Caps";
        };
    };
    xkb_compatibility "test" {};
    xkb_symbols "test" {
        key <AD06> { type = "ALPHABETIC", [ z, Z ] };
        key <AB01> { type = "ALPHABETIC", [ y, Y ] };
    };
};
"#;
        let Some(map) = XkbReverseMap::from_keymap_str(MINIMAL_DE_KEYMAP) else {
            // Skip gracefully on minimal hosts without libxkbcommon.so.0.
            return;
        };
        // evdev = XKB - 8: <AD06>=29 -> evdev 21 is 'z'/'Z', <AB01>=52 -> evdev 44 is 'y'/'Y'.
        assert_eq!(map.lookup('z'), Some((21, false)));
        assert_eq!(map.lookup('Z'), Some((21, true)));
        assert_eq!(map.lookup('y'), Some((44, false)));
        assert_eq!(map.lookup('Y'), Some((44, true)));
        // CJK is not in this keymap -> returns None (routes to synthetic clipboard slot).
        assert_eq!(map.lookup('你'), None);
    }

    /// Real end-to-end EIS Unix-socket integration test using `reis::eis`:
    /// verifies full `Injector::from_eis_fd` handshake, `ei_device` v2 `region_mapping_id`
    /// with fractional scale (`1.5`), `move_absolute`, HID->evdev `key`, `button`, and
    /// `release_all` watchdog/disconnect cleanup over a real Unix socket.
    #[test]
    fn eis_injector_full_handshake_regions_and_input_roundtrip() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::thread;

        use reis::eis;
        use reis::handshake::EisHandshaker;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("eis-test.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (ev_tx, ev_rx) = mpsc::channel::<String>();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(false).unwrap();
            let ctx = eis::Context::new(stream).unwrap();
            let mut handshaker = EisHandshaker::new(&ctx, 1);

            let mut conn: Option<eis::Connection> = None;
            let mut seat: Option<eis::Seat> = None;
            let mut device_sent = false;
            let mut serial = 2u32;

            'outer: loop {
                match ctx.read() {
                    Ok(n) if n > 0 => {}
                    Ok(_) => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                }
                while let Some(res) = ctx.pending_request() {
                    let req = match res {
                        PendingRequestResult::Request(r) => r,
                        other => {
                            eprintln!("[eis-test-server] pending_request={other:?}");
                            break 'outer;
                        }
                    };
                    if conn.is_none() {
                        if let Ok(Some(resp)) = handshaker.handle_request(req) {
                            let s = resp.connection.seat(1);
                            s.name("test-seat");
                            s.capability(1, "ei_keyboard");
                            s.capability(2, "ei_pointer_absolute");
                            s.capability(4, "ei_button");
                            s.capability(8, "ei_scroll");
                            s.done();
                            let _ = ctx.flush();
                            conn = Some(resp.connection);
                            seat = Some(s);
                        }
                        continue;
                    }

                    match req {
                        eis::Request::Connection(_, eis::connection::Request::Sync { callback }) => {
                            callback.done(0);
                            let _ = ctx.flush();
                        }
                        eis::Request::Seat(_, eis::seat::Request::Bind { .. }) if !device_sent => {
                            if let Some(ref s) = seat {
                                let dev = s.device(2);
                                dev.name("virtual-input");
                                dev.device_type(eis::device::DeviceType::Virtual);
                                dev.region_mapping_id("HEADLESS-1");
                                dev.region(100, 50, 1920, 1080, 1.5);
                                let _kb = dev.interface::<eis::Keyboard>(1);
                                let _pa = dev.interface::<eis::PointerAbsolute>(1);
                                let _btn = dev.interface::<eis::Button>(1);
                                dev.done();
                                dev.resumed(serial);
                                serial += 1;
                                let _ = ctx.flush();
                                device_sent = true;
                            }
                        }
                        eis::Request::PointerAbsolute(
                            _,
                            eis::pointer_absolute::Request::MotionAbsolute { x, y },
                        ) => {
                            let _ = ev_tx.send(format!("abs:{x:.1},{y:.1}"));
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                            let _ = ev_tx.send(format!("key:{key}:{state:?}"));
                        }
                        eis::Request::Button(_, eis::button::Request::Button { button, state }) => {
                            let _ = ev_tx.send(format!("btn:{button:#x}:{state:?}"));
                        }
                        eis::Request::Connection(_, eis::connection::Request::Disconnect) => {
                            break 'outer;
                        }
                        _ => {}
                    }
                }
            }
        });

        let client_stream = UnixStream::connect(&sock_path).unwrap();
        let mut inj = Injector::from_eis_fd(OwnedFd::from(client_stream))
            .expect("Injector::from_eis_fd handshake");
        assert!(inj.is_ready(), "EIS injector should be ready after handshake");
        assert_eq!(
            inj.regions(),
            vec![EisRegion {
                x: 100,
                y: 50,
                width: 1920,
                height: 1080,
                scale: 1.5,
                mapping_id: Some("HEADLESS-1".into()),
            }]
        );

        let now = Instant::now();
        inj.move_absolute(500.0, 250.0);
        // USB HID Keyboard/Keypad page 0x07, usage 0x04 = 'A' -> evdev 30 (KEY_A)
        inj.key(Hid(0x0007_0004), true, false, now);
        // button 0 -> BTN_LEFT (0x110)
        inj.button(0, true, None, now);
        // release_all must release held key (30) and button (0x110)
        inj.release_all(now);
        drop(inj);

        let _ = server.join();
        let events: Vec<String> = ev_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| e == "abs:500.0,250.0"),
            "missing absolute pointer event in {events:?}"
        );
        assert!(
            events.iter().any(|e| e == "key:30:Press"),
            "missing KEY_A press in {events:?}"
        );
        assert!(
            events.iter().any(|e| e == "btn:0x110:Press"),
            "missing BTN_LEFT press in {events:?}"
        );
        assert!(
            events.iter().any(|e| e == "key:30:Released"),
            "release_all must release held KEY_A; got {events:?}"
        );
        assert!(
            events.iter().any(|e| e == "btn:0x110:Released"),
            "release_all must release held BTN_LEFT; got {events:?}"
        );
    }

    #[test]
    fn injector_detects_peer_eof_disconnect_immediately() {
        let (client, server) = UnixStream::pair().expect("socketpair");
        drop(server);
        let started = Instant::now();
        let mut inj = Injector::from_eis_fd(OwnedFd::from(client)).expect("from_eis_fd");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "closed peer must abort handshake wait immediately instead of sleeping 2s"
        );
        assert!(inj.is_disconnected());
        assert!(!inj.is_ready());
    }
}
