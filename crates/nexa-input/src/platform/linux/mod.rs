//! Linux Wayland EIS (`libei`) input injector using pure-Rust `reis`.
//!
//! Connects over the Unix socket fd returned by `RemoteDesktop.ConnectToEIS` (both
//! GNOME Mutter and `xdg-desktop-portal`). Performs the synchronous EIS sender
//! handshake, binds keyboard/pointer/button/scroll(/text) capabilities on the seat,
//! tracks held keys with the 3 s watchdog (§7.5), and keeps responding to `Ping`
//! events on every injection call so the server never times out the connection.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use reis::{Interface, Object, PendingRequestResult, ei};

use crate::{Hid, keytable::hid_to_evdev};

const INTERFACES: &[(&str, u32)] = &[
    ("ei_callback", 1),
    ("ei_connection", 1),
    ("ei_seat", 1),
    ("ei_device", 1),
    ("ei_pingpong", 1),
    ("ei_keyboard", 1),
    ("ei_pointer", 1),
    ("ei_pointer_absolute", 1),
    ("ei_button", 1),
    ("ei_scroll", 1),
    ("ei_text", 1),
];

/// Linux evdev button codes (`<linux/input-event-codes.h>`).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Releases all held keys if no `KeyStateSync` arrives within this window (§7.5).
const KEY_SYNC_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct SeatInfo {
    capabilities: HashMap<String, u64>,
}

#[derive(Default)]
struct DeviceInfo {
    interfaces: HashMap<String, Object>,
    resumed: bool,
    emulating: bool,
}

impl DeviceInfo {
    fn iface<T: Interface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }
}

pub struct Injector {
    ctx: ei::Context,
    started_at: Instant,
    seats: HashMap<ei::Seat, SeatInfo>,
    devices: HashMap<ei::Device, DeviceInfo>,
    last_serial: u32,
    sequence: u32,
    held: HashSet<u32>,
    last_sync: Instant,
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
            last_serial: 0,
            sequence: 1,
            held: HashSet::new(),
            last_sync: now,
        };

        // Drive handshake until we receive at least one resumed device or 2 s elapse.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            inj.pump_events();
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

    fn timestamp_us(&self) -> u64 {
        self.started_at.elapsed().as_micros() as u64
    }

    fn pump_events(&mut self) {
        loop {
            match self.ctx.read() {
                Ok(n) if n > 0 => {}
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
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
                _ => {}
            }
        }
        if dirty {
            let _ = self.ctx.flush();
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
        let _ = self.ctx.flush();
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

        if let Some((dev, kbd)) = self.find_device::<ei::Keyboard>() {
            let state = if down {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            };
            kbd.key(u32::from(evdev), state);
            self.finish_frame(&dev);
        }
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

    pub fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, _now: Instant) {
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

    /// Injects UTF-8 text: uses `ei_text` when compositor supports libei 1.6+,
    /// otherwise falls back to US-ASCII evdev typing for printable ASCII.
    pub fn text(&mut self, text: &str) -> bool {
        self.pump_events();
        if let Some((dev, ei_text)) = self.find_device::<ei::Text>() {
            ei_text.utf8(text);
            self.finish_frame(&dev);
            return true;
        }
        if text.is_ascii() {
            let now = Instant::now();
            for ch in text.chars() {
                if let Some((hid, shift)) = ascii_to_us_hid(ch) {
                    if shift {
                        self.key(crate::hid::key::LSHIFT, true, false, now);
                    }
                    self.key(hid, true, false, now);
                    self.key(hid, false, false, now);
                    if shift {
                        self.key(crate::hid::key::LSHIFT, false, false, now);
                    }
                }
            }
            return true;
        }
        false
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
        if !self.held.is_empty() && now.duration_since(self.last_sync) >= KEY_SYNC_TIMEOUT {
            self.release_all(now);
        }
    }

    pub fn release_all(&mut self, now: Instant) {
        let held: Vec<u32> = self.held.iter().copied().collect();
        for raw in held {
            self.key(Hid(raw), false, false, now);
        }
    }
}

fn ascii_to_us_hid(ch: char) -> Option<(Hid, bool)> {
    use crate::hid::key;
    Some(match ch {
        'a'..='z' => (Hid::key(0x04 + (ch as u16 - b'a' as u16)), false),
        'A'..='Z' => (Hid::key(0x04 + (ch as u16 - b'A' as u16)), true),
        '1'..='9' => (Hid::key(0x1E + (ch as u16 - b'1' as u16)), false),
        '0' => (key::D0, false),
        '\n' | '\r' => (key::ENTER, false),
        '\t' => (key::TAB, false),
        ' ' => (key::SPACE, false),
        '-' => (key::MINUS, false),
        '_' => (key::MINUS, true),
        '=' => (key::EQUAL, false),
        '+' => (key::EQUAL, true),
        '[' => (key::BRACKET_LEFT, false),
        '{' => (key::BRACKET_LEFT, true),
        ']' => (key::BRACKET_RIGHT, false),
        '}' => (key::BRACKET_RIGHT, true),
        '\\' => (key::BACKSLASH, false),
        '|' => (key::BACKSLASH, true),
        ';' => (key::SEMICOLON, false),
        ':' => (key::SEMICOLON, true),
        '\'' => (key::QUOTE, false),
        '"' => (key::QUOTE, true),
        '`' => (key::GRAVE, false),
        '~' => (key::GRAVE, true),
        ',' => (key::COMMA, false),
        '<' => (key::COMMA, true),
        '.' => (key::PERIOD, false),
        '>' => (key::PERIOD, true),
        '/' => (key::SLASH, false),
        '?' => (key::SLASH, true),
        '!' => (key::D1, true),
        '@' => (key::D2, true),
        '#' => (key::D3, true),
        '$' => (key::D4, true),
        '%' => (key::D5, true),
        '^' => (key::D6, true),
        '&' => (key::D7, true),
        '*' => (key::D8, true),
        '(' => (key::D9, true),
        ')' => (key::D0, true),
        _ => return None,
    })
}
