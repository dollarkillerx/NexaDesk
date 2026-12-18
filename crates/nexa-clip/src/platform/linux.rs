//! Linux clipboard via shared D-Bus connection: supports both GNOME Mutter
//! `org.gnome.Mutter.RemoteDesktop.Session` Selection and `xdg-desktop-portal`
//! `org.freedesktop.portal.Clipboard`.
//!
//! CRITICAL: All Selection method calls (`SetSelection`, `SelectionRead`,
//! `SelectionWrite`, `SelectionWriteDone`) and signal listeners MUST use the
//! exact same `zbus::blocking::Connection` peer that created the RemoteDesktop
//! session — otherwise Mutter/portal rejects them with `AccessDenied`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::{ClipError, ClipKind, ClipboardBackend, FormatInfo, Gen, LocalSnapshot, Result};

const BUS_MUTTER_RD: &str = "org.gnome.Mutter.RemoteDesktop";
const IFACE_MUTTER_RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";

const BUS_PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH_PORTAL: &str = "/org/freedesktop/portal/desktop";
const IFACE_PORTAL_CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";

const MIME_TEXT: &str = "text/plain;charset=utf-8";
const MIME_TEXT_PLAIN: &str = "text/plain";
const MIME_HTML: &str = "text/html";
const MIME_PNG: &str = "image/png";
const MIME_RTF: &str = "text/rtf";
pub(crate) const MIME_OWNER: &str = "application/x-nexadesk-owner";
pub(crate) const MIME_SYNTHETIC: &str = "application/x-nexadesk-synthetic";
const MIME_SENSITIVE_MARKERS: &[&str] = &[
    "x-kde-passwordManagerHint",
    "application/x-nspasteboard-concealed",
    "x-gnome-privacy",
];

pub(crate) const MAX_READ_BYTES: usize = 32 * 1024 * 1024;

/// Which D-Bus Selection protocol backs a [`LinuxClipboard`] instance.
#[derive(Clone, Debug)]
pub enum SelectionTransport {
    /// Direct GNOME Mutter `org.gnome.Mutter.RemoteDesktop.Session` (headless / unattended).
    Mutter { session_path: String },
    /// `org.freedesktop.portal.Clipboard` (interactive GNOME, KDE Plasma 6, Flatpak).
    Portal { session_path: String },
}

#[derive(Default)]
pub(crate) struct ClipState {
    /// Viewer-synced content we currently own and serve to local Linux apps.
    pub(crate) owned: HashMap<ClipKind, Bytes>,
    pub(crate) owned_gen: Option<Gen>,
    /// Dedicated synthetic text slot (for unmappable Unicode/CJK fallback).
    /// Kept separate from `owned` so it never overwrites viewer-synced clipboard state.
    pub(crate) synthetic_text: Option<Bytes>,
    /// Whether the currently advertised Linux selection serves `synthetic_text` rather than `owned`.
    pub(crate) serving_synthetic: bool,
    /// Latest local Linux clipboard snapshot waiting to be drained by `poll()`.
    pub(crate) pending_local: Option<LocalSnapshot>,
    /// Last MIME types advertised by a non-NexaDesk local app.
    pub(crate) remote_mimes: Vec<String>,
    /// Incremented whenever a local Linux app completes reading our selection.
    pub(crate) transfer_done_seq: u64,
}

enum ClipboardDriver {
    Dbus {
        conn: Connection,
        transport: SelectionTransport,
    },
    #[cfg(feature = "linux-wayland")]
    ExtDataControl(super::ext_data_control::ExtDataControlHandle),
}

impl ClipboardDriver {
    fn set_selection(&self, mimes: Vec<String>) -> Result<()> {
        match self {
            Self::Dbus { conn, transport } => set_selection(conn, transport, mimes),
            #[cfg(feature = "linux-wayland")]
            Self::ExtDataControl(h) => h.set_selection(mimes),
        }
    }

    fn read_mime(&self, mime: &str) -> Result<Vec<u8>> {
        match self {
            Self::Dbus { conn, transport } => read_selection_mime(conn, transport, mime),
            #[cfg(feature = "linux-wayland")]
            Self::ExtDataControl(h) => h.read_mime(mime),
        }
    }
}

/// Shared-connection Linux Wayland clipboard backend (Mutter Selection, Portal Clipboard,
/// or pure-Rust `ext-data-control-v1`).
pub struct LinuxClipboard {
    driver: ClipboardDriver,
    state: Arc<Mutex<ClipState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LinuxClipboard {
    /// Creates a Mutter RemoteDesktop Selection clipboard backed by the **owning**
    /// D-Bus connection that created `session_path`.
    pub fn new_mutter(conn: Connection, session_path: String) -> Result<Self> {
        Self::with_transport(conn, SelectionTransport::Mutter { session_path })
    }

    /// Creates an `xdg-desktop-portal` Clipboard backend backed by the **owning**
    /// D-Bus connection that created `session_path`.
    pub fn new_portal(conn: Connection, session_path: String) -> Result<Self> {
        Self::with_transport(conn, SelectionTransport::Portal { session_path })
    }

    /// Creates a pure-Rust Wayland `ext-data-control-v1` clipboard backend for modern
    /// tiling/standalone Wayland compositors (Hyprland, Sway, Niri, COSMIC, LabWC).
    #[cfg(feature = "linux-wayland")]
    pub fn new_ext_data_control(wayland_display: Option<String>) -> Result<Self> {
        let state = Arc::new(Mutex::new(ClipState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (handle, thread) = super::ext_data_control::start_ext_data_control(
            wayland_display,
            Arc::clone(&state),
            Arc::clone(&stop),
        )?;
        Ok(Self {
            driver: ClipboardDriver::ExtDataControl(handle),
            state,
            stop,
            thread: Some(thread),
        })
    }

    fn with_transport(conn: Connection, transport: SelectionTransport) -> Result<Self> {
        let state = Arc::new(Mutex::new(ClipState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let conn_bg = conn.clone();
        let transport_bg = transport.clone();

        let thread = thread::Builder::new()
            .name("linux-clip".into())
            .spawn(move || {
                run_selection_loop(&conn_bg, &transport_bg, st_bg, stop_bg);
            })
            .map_err(|_| ClipError::Busy)?;

        Ok(Self {
            driver: ClipboardDriver::Dbus { conn, transport },
            state,
            stop,
            thread: Some(thread),
        })
    }

    /// Returns any new local clipboard change observed since the last poll.
    pub fn poll(&mut self) -> Result<Option<LocalSnapshot>> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.pending_local.take())
    }

    /// Places text into the dedicated synthetic clipboard slot (without overwriting
    /// `owned` viewer-synced clipboard content) and advertises it to the Linux desktop.
    /// Marked with `MIME_OWNER` + `MIME_SYNTHETIC` so it never echoes back to the viewer.
    pub fn write_synthetic_text(&self, text: &str) -> Result<()> {
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.synthetic_text = Some(Bytes::copy_from_slice(text.as_bytes()));
            g.serving_synthetic = true;
        }
        let mimes = vec![
            MIME_TEXT.to_owned(),
            MIME_TEXT_PLAIN.to_owned(),
            MIME_OWNER.to_owned(),
            MIME_SYNTHETIC.to_owned(),
        ];
        self.driver.set_selection(mimes)
    }

    /// Sequence counter bumped whenever a local app reads our advertised selection.
    pub fn transfer_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transfer_done_seq
    }
}

impl Drop for LinuxClipboard {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        #[cfg(feature = "linux-wayland")]
        if let ClipboardDriver::ExtDataControl(ref h) = self.driver {
            h.stop();
        }
        if let Some(t) = self.thread.take() {
            #[cfg(feature = "linux-wayland")]
            if matches!(self.driver, ClipboardDriver::ExtDataControl(_)) {
                let _ = t.join();
            }
            let _ = t;
        }
    }
}

impl ClipboardBackend for LinuxClipboard {
    fn read_formats(&mut self) -> Result<Vec<FormatInfo>> {
        let mimes = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_mimes
            .clone();
        if is_sensitive_mimes(&mimes) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for kind in [ClipKind::Text, ClipKind::Html, ClipKind::Png] {
            if let Some(mime) = pick_mime(kind, &mimes)
                && let Ok(bytes) = self.driver.read_mime(mime)
            {
                let canon = canonicalize(kind, bytes);
                out.push(FormatInfo::of(kind, &canon));
            }
        }
        Ok(out)
    }

    fn read(&mut self, kind: ClipKind) -> Result<Vec<u8>> {
        let mimes = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_mimes
            .clone();
        if is_sensitive_mimes(&mimes) {
            return Err(ClipError::NotAvailable(kind));
        }
        let mime = pick_mime(kind, &mimes).ok_or(ClipError::NotAvailable(kind))?;
        let bytes = self.driver.read_mime(mime)?;
        Ok(canonicalize(kind, bytes))
    }

    fn write_promise(
        &mut self,
        generation: Gen,
        _formats: &[FormatInfo],
        inline: &[(ClipKind, Bytes)],
    ) -> Result<()> {
        let mut mimes: Vec<String> = Vec::new();
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.owned.clear();
            g.owned_gen = Some(generation);
            g.serving_synthetic = false;
            for (kind, data) in inline {
                g.owned.insert(*kind, data.clone());
                match kind {
                    ClipKind::Text => {
                        mimes.push(MIME_TEXT.to_owned());
                        mimes.push(MIME_TEXT_PLAIN.to_owned());
                    }
                    ClipKind::Html => mimes.push(MIME_HTML.to_owned()),
                    ClipKind::Png => mimes.push(MIME_PNG.to_owned()),
                    ClipKind::Rtf => mimes.push(MIME_RTF.to_owned()),
                }
            }
        }
        if mimes.is_empty() {
            return Ok(());
        }
        mimes.push(MIME_OWNER.to_owned());
        self.driver.set_selection(mimes)
    }
}

pub fn is_sensitive_mimes(mimes: &[String]) -> bool {
    mimes.iter().any(|m| {
        MIME_SENSITIVE_MARKERS
            .iter()
            .any(|marker| m.eq_ignore_ascii_case(marker))
    })
}

pub(crate) fn pick_mime(kind: ClipKind, mimes: &[String]) -> Option<&'static str> {
    match kind {
        ClipKind::Text => {
            if mimes.iter().any(|m| m == MIME_TEXT) {
                Some(MIME_TEXT)
            } else if mimes.iter().any(|m| m == MIME_TEXT_PLAIN) {
                Some(MIME_TEXT_PLAIN)
            } else {
                None
            }
        }
        ClipKind::Html => mimes.iter().any(|m| m == MIME_HTML).then_some(MIME_HTML),
        ClipKind::Png => mimes.iter().any(|m| m == MIME_PNG).then_some(MIME_PNG),
        ClipKind::Rtf => mimes.iter().any(|m| m == MIME_RTF).then_some(MIME_RTF),
    }
}

pub(crate) fn canonicalize(kind: ClipKind, data: Vec<u8>) -> Vec<u8> {
    if kind == ClipKind::Text {
        let s = String::from_utf8_lossy(&data);
        crate::format::normalize_newlines(&s, crate::format::LineEnding::Lf)
            .into_owned()
            .into_bytes()
    } else {
        data
    }
}

fn set_selection(conn: &Connection, transport: &SelectionTransport, mimes: Vec<String>) -> Result<()> {
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("mime_types", Value::from(mimes.clone()));
    match transport {
        SelectionTransport::Mutter { session_path } => {
            let proxy = Proxy::new(
                conn,
                BUS_MUTTER_RD,
                session_path.as_str(),
                IFACE_MUTTER_RD_SESSION,
            )
            .map_err(|_| ClipError::Busy)?;
            let mut mopts: HashMap<&str, Value<'_>> = HashMap::new();
            mopts.insert("mime-types", Value::from(mimes));
            proxy
                .call::<_, _, ()>("SetSelection", &(mopts,))
                .map_err(|_| ClipError::Busy)?;
        }
        SelectionTransport::Portal { session_path } => {
            let proxy = Proxy::new(conn, BUS_PORTAL, PATH_PORTAL, IFACE_PORTAL_CLIPBOARD)
                .map_err(|_| ClipError::Busy)?;
            let obj = ObjectPath::try_from(session_path.as_str()).map_err(|_| ClipError::Busy)?;
            proxy
                .call::<_, _, ()>("SetSelection", &(obj, opts))
                .map_err(|_| ClipError::Busy)?;
        }
    }
    Ok(())
}

pub(crate) fn read_fd_bounded(mut file: std::fs::File, max_bytes: usize, timeout: std::time::Duration) -> std::io::Result<Vec<u8>> {
    let deadline = std::time::Instant::now() + timeout;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "clipboard payload exceeds limit",
                    ));
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "clipboard read timed out",
                    ));
                }
                thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn write_fd_bounded(mut file: std::fs::File, data: &[u8], timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let mut off = 0usize;
    while off < data.len() {
        match file.write(&data[off..]) {
            Ok(0) => return false,
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(_) => return false,
        }
    }
    true
}

fn read_selection_mime(
    conn: &Connection,
    transport: &SelectionTransport,
    mime: &str,
) -> Result<Vec<u8>> {
    let debug = std::env::var_os("NEXA_CLIP_DEBUG").is_some();
    let fd: zbus::zvariant::OwnedFd = match transport {
        SelectionTransport::Mutter { session_path } => {
            let proxy = Proxy::new(
                conn,
                BUS_MUTTER_RD,
                session_path.as_str(),
                IFACE_MUTTER_RD_SESSION,
            )
            .map_err(|e| {
                if debug {
                    eprintln!("[nexa-clip/linux] Mutter proxy err: {e}");
                }
                ClipError::Busy
            })?;
            proxy.call("SelectionRead", &(mime,)).map_err(|e| {
                if debug {
                    eprintln!("[nexa-clip/linux] Mutter SelectionRead({mime}) call err: {e}");
                }
                ClipError::Busy
            })?
        }
        SelectionTransport::Portal { session_path } => {
            let proxy = Proxy::new(conn, BUS_PORTAL, PATH_PORTAL, IFACE_PORTAL_CLIPBOARD)
                .map_err(|_| ClipError::Busy)?;
            let obj = ObjectPath::try_from(session_path.as_str()).map_err(|_| ClipError::Busy)?;
            proxy.call("SelectionRead", &(obj, mime)).map_err(|e| {
                if debug {
                    eprintln!("[nexa-clip/linux] Portal SelectionRead({mime}) call err: {e}");
                }
                ClipError::Busy
            })?
        }
    };
    let std_fd: OwnedFd = fd.into();
    let file = std::fs::File::from(std_fd);
    read_fd_bounded(file, MAX_READ_BYTES, std::time::Duration::from_secs(3)).map_err(|e| {
        if debug {
            eprintln!("[nexa-clip/linux] SelectionRead({mime}) fd read err: {e}");
        }
        ClipError::Busy
    })
}

fn selection_write(
    conn: &Connection,
    transport: &SelectionTransport,
    serial: u32,
) -> Option<OwnedFd> {
    let fd: zbus::zvariant::OwnedFd = match transport {
        SelectionTransport::Mutter { session_path } => {
            let proxy = Proxy::new(
                conn,
                BUS_MUTTER_RD,
                session_path.as_str(),
                IFACE_MUTTER_RD_SESSION,
            )
            .ok()?;
            proxy.call("SelectionWrite", &(serial,)).ok()?
        }
        SelectionTransport::Portal { session_path } => {
            let proxy = Proxy::new(conn, BUS_PORTAL, PATH_PORTAL, IFACE_PORTAL_CLIPBOARD).ok()?;
            let obj = ObjectPath::try_from(session_path.as_str()).ok()?;
            proxy.call("SelectionWrite", &(obj, serial)).ok()?
        }
    };
    Some(fd.into())
}

fn selection_write_done(
    conn: &Connection,
    transport: &SelectionTransport,
    serial: u32,
    ok: bool,
) {
    match transport {
        SelectionTransport::Mutter { session_path } => {
            if let Ok(proxy) = Proxy::new(
                conn,
                BUS_MUTTER_RD,
                session_path.as_str(),
                IFACE_MUTTER_RD_SESSION,
            ) {
                let _ = proxy.call::<_, _, ()>("SelectionWriteDone", &(serial, ok));
            }
        }
        SelectionTransport::Portal { session_path } => {
            if let Ok(proxy) = Proxy::new(conn, BUS_PORTAL, PATH_PORTAL, IFACE_PORTAL_CLIPBOARD)
                && let Ok(obj) = ObjectPath::try_from(session_path.as_str())
            {
                let _ = proxy.call::<_, _, ()>("SelectionWriteDone", &(obj, serial, ok));
            }
        }
    }
}

fn extract_string_list(val: &Value<'_>) -> Option<Vec<String>> {
    match val {
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr.iter() {
                if let Value::Str(s) = item {
                    out.push(s.as_str().to_owned());
                }
            }
            Some(out)
        }
        Value::Structure(st) => st.fields().first().and_then(extract_string_list),
        Value::Value(inner) => extract_string_list(inner),
        _ => None,
    }
}

fn parse_mimes_from_opts(opts: &HashMap<String, OwnedValue>) -> Vec<String> {
    // Mutter uses "mime-types" (`(as)` struct or `as`); Portal Clipboard uses "mime_types" (`as` or `(as)`).
    for key in ["mime-types", "mime_types"] {
        if let Some(val) = opts.get(key)
            && let Some(v) = extract_string_list(val)
        {
            return v;
        }
    }
    Vec::new()
}

fn parse_is_self_from_opts(opts: &HashMap<String, OwnedValue>) -> bool {
    for key in ["session-is-owner", "session_is_owner"] {
        if let Some(v) = opts.get(key)
            && let Ok(b) = bool::try_from(v)
        {
            return b;
        }
    }
    false
}

pub(crate) fn lookup_served_payload(state: &ClipState, mime: &str) -> Option<Bytes> {
    if state.serving_synthetic {
        return match mime {
            MIME_TEXT | MIME_TEXT_PLAIN => state.synthetic_text.clone(),
            MIME_OWNER | MIME_SYNTHETIC => Some(Bytes::from_static(b"1")),
            _ => None,
        };
    }
    match mime {
        MIME_TEXT | MIME_TEXT_PLAIN => state.owned.get(&ClipKind::Text).cloned(),
        MIME_HTML => state.owned.get(&ClipKind::Html).cloned(),
        MIME_PNG => state.owned.get(&ClipKind::Png).cloned(),
        MIME_RTF => state.owned.get(&ClipKind::Rtf).cloned(),
        MIME_OWNER => state
            .owned_gen
            .map(|gen_id| Bytes::from(format!("{}:{:?}", gen_id.0, gen_id.1.0))),
        _ => None,
    }
}

fn run_selection_loop(
    conn: &Connection,
    transport: &SelectionTransport,
    state: Arc<Mutex<ClipState>>,
    stop: Arc<AtomicBool>,
) {
    let rule = match transport {
        SelectionTransport::Mutter { session_path } => zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(IFACE_MUTTER_RD_SESSION)
            .and_then(|b| b.path(session_path.as_str()))
            .map(|b| b.build()),
        SelectionTransport::Portal { .. } => zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(IFACE_PORTAL_CLIPBOARD)
            .and_then(|b| b.path(PATH_PORTAL))
            .map(|b| b.build()),
    };
    let Ok(rule) = rule else {
        return;
    };
    let Ok(iter) = MessageIterator::for_match_rule(rule, conn, Some(32)) else {
        return;
    };

    let debug = std::env::var_os("NEXA_CLIP_DEBUG").is_some();
    for msg in iter {
        if stop.load(Relaxed) {
            break;
        }
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.as_str()).unwrap_or("");
        if debug {
            eprintln!("[nexa-clip/linux] signal member={member:?}");
        }
        match member {
            "SelectionOwnerChanged" => {
                let opts = match transport {
                    SelectionTransport::Mutter { .. } => {
                        match msg.body().deserialize::<HashMap<String, OwnedValue>>() {
                            Ok(o) => o,
                            Err(e) => {
                                if debug {
                                    eprintln!("[nexa-clip/linux] SelectionOwnerChanged decode err: {e}");
                                }
                                continue;
                            }
                        }
                    }
                    SelectionTransport::Portal { session_path } => {
                        match msg
                            .body()
                            .deserialize::<(zbus::zvariant::OwnedObjectPath, HashMap<String, OwnedValue>)>()
                        {
                            Ok((p, o)) if p.as_str() == session_path => o,
                            _ => continue,
                        }
                    }
                };
                if debug {
                    eprintln!("[nexa-clip/linux] SelectionOwnerChanged opts={opts:?}");
                }
                if parse_is_self_from_opts(&opts) {
                    continue;
                }
                let mimes = parse_mimes_from_opts(&opts);
                if debug {
                    eprintln!("[nexa-clip/linux] parsed mimes={mimes:?}");
                }
                if mimes.iter().any(|m| m == MIME_OWNER || m == MIME_SYNTHETIC) {
                    continue;
                }
                // Check sensitive MIME markers BEFORE reading any bytes from the selection.
                let sensitive = is_sensitive_mimes(&mimes);
                let mut formats = Vec::new();
                let mut data = Vec::new();
                if !sensitive {
                    for kind in [ClipKind::Text, ClipKind::Html, ClipKind::Png] {
                        if let Some(mime) = pick_mime(kind, &mimes) {
                            match read_selection_mime(conn, transport, mime) {
                                Ok(raw) => {
                                    let canon = canonicalize(kind, raw);
                                    if !canon.is_empty() {
                                        formats.push(FormatInfo::of(kind, &canon));
                                        data.push((kind, Bytes::from(canon)));
                                    }
                                }
                                Err(e) if debug => {
                                    eprintln!("[nexa-clip/linux] SelectionRead({mime}) failed: {e}");
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                g.remote_mimes = mimes;
                if !formats.is_empty() || sensitive {
                    g.pending_local = Some(LocalSnapshot {
                        formats,
                        data,
                        owner_marker: false,
                        sensitive,
                    });
                }
            }
            "SelectionTransfer" => {
                let (mime, serial) = match transport {
                    SelectionTransport::Mutter { .. } => {
                        match msg.body().deserialize::<(String, u32)>() {
                            Ok(v) => v,
                            Err(_) => continue,
                        }
                    }
                    SelectionTransport::Portal { session_path } => {
                        match msg
                            .body()
                            .deserialize::<(zbus::zvariant::OwnedObjectPath, String, u32)>()
                        {
                            Ok((p, m, s)) if p.as_str() == session_path => (m, s),
                            _ => continue,
                        }
                    }
                };
                let payload = {
                    let g = state.lock().unwrap_or_else(|e| e.into_inner());
                    lookup_served_payload(&g, &mime)
                };
                if let Some(bytes) = payload
                    && let Some(std_fd) = selection_write(conn, transport, serial)
                {
                    let file = std::fs::File::from(std_fd);
                    let ok = write_fd_bounded(file, &bytes, std::time::Duration::from_secs(3));
                    selection_write_done(conn, transport, serial, ok);
                    if ok && mime != MIME_OWNER && mime != MIME_SYNTHETIC {
                        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                        g.transfer_done_seq = g.transfer_done_seq.wrapping_add(1);
                    }
                } else {
                    selection_write_done(conn, transport, serial, false);
                }
            }
            "Closed" => break,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_mime_markers_are_detected_before_read() {
        assert!(is_sensitive_mimes(&[
            "text/plain;charset=utf-8".into(),
            "x-kde-passwordManagerHint".into(),
        ]));
        assert!(is_sensitive_mimes(&[
            "X-KDE-PASSWORDMANAGERHINT".into(),
        ]));
        assert!(is_sensitive_mimes(&[
            "application/x-nspasteboard-concealed".into(),
        ]));
        assert!(!is_sensitive_mimes(&[
            "text/plain;charset=utf-8".into(),
            "image/png".into(),
        ]));
    }

    #[test]
    fn synthetic_slot_does_not_clobber_owned_viewer_clipboard() {
        let mut st = ClipState::default();
        st.owned
            .insert(ClipKind::Text, Bytes::from_static(b"viewer-copy"));
        st.synthetic_text = Some(Bytes::from_static("你好".as_bytes()));
        st.serving_synthetic = true;

        assert_eq!(
            lookup_served_payload(&st, MIME_TEXT).as_deref(),
            Some("你好".as_bytes())
        );
        // Owned viewer content remains intact in `st.owned`.
        assert_eq!(
            st.owned.get(&ClipKind::Text).map(|b| b.as_ref()),
            Some(b"viewer-copy".as_slice())
        );

        st.serving_synthetic = false;
        assert_eq!(
            lookup_served_payload(&st, MIME_TEXT).as_deref(),
            Some(b"viewer-copy".as_slice())
        );
    }
}
