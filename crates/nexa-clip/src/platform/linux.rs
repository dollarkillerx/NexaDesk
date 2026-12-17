//! Linux clipboard via GNOME Mutter `org.gnome.Mutter.RemoteDesktop.Session` Selection D-Bus.
//!
//! Runs a single dedicated owner thread that listens to `SelectionOwnerChanged` and
//! serves `SelectionTransfer` requests on demand from our current inline/promised data,
//! working cleanly in headless GNOME sessions without requiring a Wayland focused surface.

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
use zbus::zvariant::{OwnedValue, Value};

use crate::{ClipError, ClipKind, ClipboardBackend, FormatInfo, Gen, LocalSnapshot, Result};

const BUS_RD: &str = "org.gnome.Mutter.RemoteDesktop";
const IFACE_RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";

const MIME_TEXT: &str = "text/plain;charset=utf-8";
const MIME_TEXT_PLAIN: &str = "text/plain";
const MIME_HTML: &str = "text/html";
const MIME_PNG: &str = "image/png";
const MIME_OWNER: &str = "application/x-nexadesk-owner";
const MIME_SENSITIVE_KDE: &str = "x-kde-passwordManagerHint";

const MAX_READ_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct ClipState {
    /// Content we currently own and serve to local Linux apps on `SelectionTransfer`.
    owned: HashMap<ClipKind, Bytes>,
    owned_gen: Option<Gen>,
    /// Latest local Linux clipboard snapshot waiting to be drained by `poll()`.
    pending_local: Option<LocalSnapshot>,
    /// Last MIME types advertised by a non-NexaDesk local app.
    remote_mimes: Vec<String>,
    /// Incremented whenever a local Linux app completes reading our selection.
    transfer_done_seq: u64,
}

/// Mutter RemoteDesktop Selection clipboard backend.
pub struct LinuxClipboard {
    session_path: String,
    state: Arc<Mutex<ClipState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LinuxClipboard {
    pub fn new(session_path: String) -> Result<Self> {
        let state = Arc::new(Mutex::new(ClipState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let path_bg = session_path.clone();

        let thread = thread::Builder::new()
            .name("mutter-clip".into())
            .spawn(move || {
                run_selection_loop(&path_bg, st_bg, stop_bg);
            })
            .map_err(|_| ClipError::Busy)?;

        Ok(Self {
            session_path,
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

    /// Sequence counter bumped whenever a local app reads our advertised selection
    /// (used by Unicode text injection to know when a paste actually completed).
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
        // Thread exits cleanly when D-Bus session stops or next message arrives.
        let _ = self.thread.take();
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
        let mut out = Vec::new();
        for kind in [ClipKind::Text, ClipKind::Html, ClipKind::Png] {
            if let Some(mime) = pick_mime(kind, &mimes)
                && let Ok(bytes) = read_selection_mime(&self.session_path, mime)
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
        let mime = pick_mime(kind, &mimes).ok_or(ClipError::NotAvailable(kind))?;
        let bytes = read_selection_mime(&self.session_path, mime)?;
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
            for (kind, data) in inline {
                g.owned.insert(*kind, data.clone());
                match kind {
                    ClipKind::Text => {
                        mimes.push(MIME_TEXT.to_owned());
                        mimes.push(MIME_TEXT_PLAIN.to_owned());
                    }
                    ClipKind::Html => mimes.push(MIME_HTML.to_owned()),
                    ClipKind::Png => mimes.push(MIME_PNG.to_owned()),
                    ClipKind::Rtf => mimes.push("text/rtf".to_owned()),
                }
            }
        }
        if mimes.is_empty() {
            return Ok(());
        }
        mimes.push(MIME_OWNER.to_owned());

        let conn = Connection::session().map_err(|_| ClipError::Busy)?;
        let proxy = Proxy::new(&conn, BUS_RD, self.session_path.as_str(), IFACE_RD_SESSION)
            .map_err(|_| ClipError::Busy)?;
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("mime-types", Value::from(mimes));
        proxy
            .call::<_, _, ()>("SetSelection", &(opts,))
            .map_err(|_| ClipError::Busy)?;
        Ok(())
    }
}

fn pick_mime(kind: ClipKind, mimes: &[String]) -> Option<&'static str> {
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
        ClipKind::Rtf => mimes.iter().any(|m| m == "text/rtf").then_some("text/rtf"),
    }
}

fn canonicalize(kind: ClipKind, data: Vec<u8>) -> Vec<u8> {
    if kind == ClipKind::Text {
        let s = String::from_utf8_lossy(&data);
        crate::format::normalize_newlines(&s, crate::format::LineEnding::Lf)
            .into_owned()
            .into_bytes()
    } else {
        data
    }
}

fn read_selection_mime(session_path: &str, mime: &str) -> Result<Vec<u8>> {
    let conn = Connection::session().map_err(|_| ClipError::Busy)?;
    let proxy = Proxy::new(&conn, BUS_RD, session_path, IFACE_RD_SESSION)
        .map_err(|_| ClipError::Busy)?;
    let fd: zbus::zvariant::OwnedFd = proxy
        .call("SelectionRead", &(mime,))
        .map_err(|_| ClipError::Busy)?;
    let std_fd: OwnedFd = fd.into();
    let mut file = std::fs::File::from(std_fd);
    let mut buf = Vec::new();
    let mut limited = (&mut file).take((MAX_READ_BYTES + 1) as u64);
    limited.read_to_end(&mut buf).map_err(|_| ClipError::Busy)?;
    if buf.len() > MAX_READ_BYTES {
        return Err(ClipError::Busy);
    }
    Ok(buf)
}

fn run_selection_loop(session_path: &str, state: Arc<Mutex<ClipState>>, stop: Arc<AtomicBool>) {
    let Ok(conn) = Connection::session() else {
        return;
    };
    let Ok(rule) = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE_RD_SESSION)
        .and_then(|b| b.path(session_path))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(iter) = MessageIterator::for_match_rule(rule, &conn, Some(32)) else {
        return;
    };

    for msg in iter {
        if stop.load(Relaxed) {
            break;
        }
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.as_str()).unwrap_or("");
        match member {
            "SelectionOwnerChanged" => {
                let Ok(opts) = msg.body().deserialize::<HashMap<String, OwnedValue>>() else {
                    continue;
                };
                let is_self = opts
                    .get("session-is-owner")
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(false);
                if is_self {
                    continue;
                }
                let mimes: Vec<String> = opts
                    .get("mime-types")
                    .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
                    .unwrap_or_default();
                if mimes.iter().any(|m| m == MIME_OWNER) {
                    continue;
                }
                let sensitive = mimes.iter().any(|m| m == MIME_SENSITIVE_KDE);
                let mut formats = Vec::new();
                let mut data = Vec::new();
                if !sensitive {
                    for kind in [ClipKind::Text, ClipKind::Html, ClipKind::Png] {
                        if let Some(mime) = pick_mime(kind, &mimes)
                            && let Ok(raw) = read_selection_mime(session_path, mime)
                        {
                            let canon = canonicalize(kind, raw);
                            if !canon.is_empty() {
                                formats.push(FormatInfo::of(kind, &canon));
                                data.push((kind, Bytes::from(canon)));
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
                let Ok((mime, serial)) = msg.body().deserialize::<(String, u32)>() else {
                    continue;
                };
                let payload: Option<Bytes> = {
                    let g = state.lock().unwrap_or_else(|e| e.into_inner());
                    match mime.as_str() {
                        MIME_TEXT | MIME_TEXT_PLAIN => g.owned.get(&ClipKind::Text).cloned(),
                        MIME_HTML => g.owned.get(&ClipKind::Html).cloned(),
                        MIME_PNG => g.owned.get(&ClipKind::Png).cloned(),
                        "text/rtf" => g.owned.get(&ClipKind::Rtf).cloned(),
                        MIME_OWNER => g
                            .owned_gen
                            .map(|gen_id| Bytes::from(format!("{}:{:?}", gen_id.0, gen_id.1.0))),
                        _ => None,
                    }
                };
                let Ok(proxy) = Proxy::new(&conn, BUS_RD, session_path, IFACE_RD_SESSION) else {
                    continue;
                };
                if let Some(bytes) = payload
                    && let Ok(fd) = proxy.call::<_, _, zbus::zvariant::OwnedFd>("SelectionWrite", &(serial,))
                {
                    let std_fd: OwnedFd = fd.into();
                    let mut file = std::fs::File::from(std_fd);
                    let ok = file.write_all(&bytes).is_ok();
                    drop(file);
                    let _ = proxy.call::<_, _, ()>("SelectionWriteDone", &(serial, ok));
                    if ok && mime != MIME_OWNER {
                        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                        g.transfer_done_seq = g.transfer_done_seq.wrapping_add(1);
                    }
                } else {
                    let _ = proxy.call::<_, _, ()>("SelectionWriteDone", &(serial, false));
                }
            }
            "Closed" => break,
            _ => {}
        }
    }
}
