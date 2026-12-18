//! Process-level GNOME Mutter RemoteDesktop + ScreenCast + DisplayConfig session.
//!
//! Owns the D-Bus sessions, PipeWire node allocations, EIS fd provisioning, and
//! Selection clipboard handle across viewer quality/mode/resolution rebuilds so
//! `Fanout::Source` only attaches/detaches PipeWire streams (preventing virtual
//! monitor teardown or EIS breakage on single-viewer rebuilds).

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::{
    BrokerKind, ClipboardChannel, LinuxDisplay, SessionBroker, StreamBackend, StreamTarget,
};
use crate::{MediaError, Result};

const BUS_DISPLAY: &str = "org.gnome.Mutter.DisplayConfig";
const PATH_DISPLAY: &str = "/org/gnome/Mutter/DisplayConfig";
const BUS_RD: &str = "org.gnome.Mutter.RemoteDesktop";
const PATH_RD: &str = "/org/gnome/Mutter/RemoteDesktop";
const IFACE_RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const BUS_SC: &str = "org.gnome.Mutter.ScreenCast";
const PATH_SC: &str = "/org/gnome/Mutter/ScreenCast";
const IFACE_SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const IFACE_SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";

/// `META_SCREEN_CAST_CURSOR_MODE_METADATA = 2`: cursor is sent separately in
/// `SPA_META_Cursor` so shared capture can serve both local-cursor (Office) and
/// embedded-cursor (Game / view-only) streams simultaneously.
const CURSOR_MODE_METADATA: u32 = 2;

/// Timeout waiting for `PipeWireStreamAdded` after starting a Mutter stream.
const STREAM_ADDED_TIMEOUT: Duration = Duration::from_secs(5);

pub type MutterDirectBroker = LinuxDesktopSession;

struct ActiveStream {
    stream_path: OwnedObjectPath,
    target: StreamTarget,
}

struct SessionInner {
    conn: Connection,
    rd_path: OwnedObjectPath,
    sc_path: OwnedObjectPath,
    started: bool,
    clipboard_enabled: bool,
    /// Keyed by display connector (e.g. "Meta-1", "DP-1", or "__virtual__").
    streams: HashMap<String, ActiveStream>,
}

enum MutterCmd {
    Displays(mpsc::Sender<Result<Vec<LinuxDisplay>>>),
    ClipboardHandle(mpsc::Sender<Result<(Connection, String, bool)>>),
    ConnectEis(mpsc::Sender<Result<OwnedFd>>),
    EnsureStream(u32, mpsc::Sender<Result<StreamTarget>>),
    Shutdown(mpsc::Sender<()>),
}

/// Process-level owner of the Mutter RemoteDesktop + ScreenCast D-Bus session.
/// Runs all `zbus::blocking` calls on a dedicated non-Tokio thread so callers inside
/// Tokio runtimes never trigger nested `block_on` panics.
pub struct LinuxDesktopSession {
    tx: mpsc::Sender<MutterCmd>,
}

impl LinuxDesktopSession {
    pub fn new(use_virtual: bool) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<MutterCmd>();
        let _ = thread::Builder::new()
            .name("mutter-dbus".into())
            .spawn(move || run_mutter_actor(use_virtual, rx));
        Arc::new(Self { tx })
    }

    /// Reads current active displays from `org.gnome.Mutter.DisplayConfig.GetCurrentState`,
    /// primary display first. In `--virtual-monitor` mode, ensures the virtual stream first
    /// so zero-monitor headless GNOME hosts work cleanly.
    pub fn displays(&self) -> Result<Vec<LinuxDisplay>> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::Displays(reply_tx))
            .map_err(|_| MediaError::Other("mutter-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("mutter-dbus thread dropped reply".into()))?
    }

    /// Returns a cloned handle to the **owning** D-Bus connection, the active
    /// RemoteDesktop session object path, and whether Mutter enabled clipboard.
    pub fn remote_desktop_clipboard_handle(&self) -> Result<(Connection, String, bool)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::ClipboardHandle(reply_tx))
            .map_err(|_| MediaError::Other("mutter-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("mutter-dbus thread dropped reply".into()))?
    }

    /// Opens an EIS socket fd via `RemoteDesktop.Session.ConnectToEIS`.
    pub fn connect_eis(&self) -> Result<OwnedFd> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::ConnectEis(reply_tx))
            .map_err(|_| MediaError::Other("mutter-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("mutter-dbus thread dropped reply".into()))?
    }

    /// Ensures a Mutter ScreenCast PipeWire stream exists for `display_id` (index into
    /// `displays()`), returning its PipeWire node ID and EIS `mapping-id`.
    pub fn ensure_stream(&self, display_id: u32) -> Result<StreamTarget> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::EnsureStream(display_id, reply_tx))
            .map_err(|_| MediaError::Other("mutter-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("mutter-dbus thread dropped reply".into()))?
    }

    /// Cleanly tears down the Mutter session on agent shutdown.
    pub fn shutdown(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(MutterCmd::Shutdown(reply_tx)).is_ok() {
            let _ = reply_rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

impl SessionBroker for LinuxDesktopSession {
    fn kind(&self) -> BrokerKind {
        BrokerKind::MutterDirect
    }

    fn displays(&self) -> Result<Vec<LinuxDisplay>> {
        LinuxDesktopSession::displays(self)
    }

    fn ensure_stream(&self, display_id: u32) -> Result<StreamTarget> {
        LinuxDesktopSession::ensure_stream(self, display_id)
    }

    fn connect_eis(&self) -> Result<OwnedFd> {
        LinuxDesktopSession::connect_eis(self)
    }

    fn clipboard_channel(&self) -> Result<ClipboardChannel> {
        let (conn, session_path, enabled) = self.remote_desktop_clipboard_handle()?;
        if enabled {
            Ok(ClipboardChannel::Mutter { conn, session_path })
        } else {
            Ok(ClipboardChannel::None)
        }
    }

    fn shutdown(&self) {
        LinuxDesktopSession::shutdown(self);
    }
}

fn run_mutter_actor(use_virtual: bool, rx: mpsc::Receiver<MutterCmd>) {
    let mut state: Option<SessionInner> = None;
    let mut display_conn: Option<Connection> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            MutterCmd::Displays(reply) => {
                let res = if use_virtual {
                    actor_virtual_displays(&mut state)
                } else {
                    let r = (|| {
                        if display_conn.is_none() {
                            display_conn = Some(Connection::session().map_err(|e| {
                                MediaError::Other(format!("session D-Bus connect: {e}"))
                            })?);
                        }
                        query_display_config(display_conn.as_ref().unwrap())
                    })();
                    if r.is_err() {
                        display_conn = None;
                    }
                    r
                };
                let _ = reply.send(res);
            }
            MutterCmd::ClipboardHandle(reply) => {
                let res = ensure_session(&mut state)
                    .map(|s| (s.conn.clone(), s.rd_path.to_string(), s.clipboard_enabled));
                let _ = reply.send(res);
            }
            MutterCmd::ConnectEis(reply) => {
                let res = actor_connect_eis(&mut state);
                let _ = reply.send(res);
            }
            MutterCmd::EnsureStream(display_id, reply) => {
                let res = actor_ensure_stream(use_virtual, display_id, &mut state);
                let _ = reply.send(res);
            }
            MutterCmd::Shutdown(reply) => {
                stop_session(&mut state);
                let _ = reply.send(());
                break;
            }
        }
    }
    stop_session(&mut state);
}

fn actor_virtual_displays(state: &mut Option<SessionInner>) -> Result<Vec<LinuxDisplay>> {
    let target = actor_ensure_stream(true, 0, state)?;
    Ok(vec![LinuxDisplay {
        display_id: 0,
        connector: target.connector,
        name: "Virtual Display".to_owned(),
        origin_points: (0.0, 0.0),
        size_points: (f64::from(target.width), f64::from(target.height)),
        size_pixels: (target.width, target.height),
        scale: 1.0,
        refresh_hz: 60,
        primary: true,
        mapping_id: target.mapping_id,
    }])
}

fn stop_session(state: &mut Option<SessionInner>) {
    if let Some(sess) = state.take() {
        if let Ok(rd) = Proxy::new(&sess.conn, BUS_RD, sess.rd_path.as_str(), IFACE_RD_SESSION) {
            let _ = rd.call::<_, _, ()>("Stop", &());
        }
        if let Ok(sc) = Proxy::new(&sess.conn, BUS_SC, sess.sc_path.as_str(), IFACE_SC_SESSION) {
            let _ = sc.call::<_, _, ()>("Stop", &());
        }
    }
}

/// Ensures the paired Mutter RemoteDesktop + ScreenCast session exists.
fn ensure_session<'a>(guard: &'a mut Option<SessionInner>) -> Result<&'a mut SessionInner> {
    if let Some(s) = guard.as_ref() {
        let ok = Proxy::new(&s.conn, BUS_RD, s.rd_path.as_str(), IFACE_RD_SESSION)
            .and_then(|p| p.get_property::<String>("SessionId"))
            .is_ok();
        if !ok {
            *guard = None;
        }
    }
    if guard.is_none() {
        let conn = Connection::session()
            .map_err(|e| MediaError::Other(format!("session D-Bus connect: {e}")))?;

        let rd_mgr = Proxy::new(&conn, BUS_RD, PATH_RD, BUS_RD)
            .map_err(|e| MediaError::Other(format!("Mutter RemoteDesktop proxy: {e}")))?;
        let rd_path: OwnedObjectPath = rd_mgr
            .call("CreateSession", &())
            .map_err(|e| MediaError::Other(format!("RemoteDesktop.CreateSession: {e}")))?;

        let rd_sess = Proxy::new(&conn, BUS_RD, rd_path.as_str(), IFACE_RD_SESSION)
            .map_err(|e| MediaError::Other(format!("RemoteDesktop.Session proxy: {e}")))?;
        let session_id: String = rd_sess
            .get_property("SessionId")
            .map_err(|e| MediaError::Other(format!("RemoteDesktop SessionId: {e}")))?;

        let sc_mgr = Proxy::new(&conn, BUS_SC, PATH_SC, BUS_SC)
            .map_err(|e| MediaError::Other(format!("Mutter ScreenCast proxy: {e}")))?;
        let mut sc_props: HashMap<&str, Value<'_>> = HashMap::new();
        sc_props.insert("remote-desktop-session-id", Value::from(session_id.as_str()));
        let sc_path: OwnedObjectPath = sc_mgr
            .call("CreateSession", &(sc_props,))
            .map_err(|e| MediaError::Other(format!("ScreenCast.CreateSession: {e}")))?;

        // Enable clipboard before Start() with empty options (Mutter rejects bare `as` for
        // `mime-types` because its GVariant format is `(as)`, and empty `{}` cleanly enables
        // clipboard without claiming initial selection).
        let clip_props: HashMap<&str, Value<'_>> = HashMap::new();
        let clipboard_enabled = match rd_sess.call::<_, _, ()>("EnableClipboard", &(clip_props,)) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[nexa-media/mutter] EnableClipboard before Start failed: {e}");
                false
            }
        };
        drop(rd_sess);
        drop(rd_mgr);
        drop(sc_mgr);

        *guard = Some(SessionInner {
            conn,
            rd_path,
            sc_path,
            started: false,
            clipboard_enabled,
            streams: HashMap::new(),
        });
    }
    Ok(guard.as_mut().unwrap())
}

fn actor_connect_eis(guard: &mut Option<SessionInner>) -> Result<OwnedFd> {
    let sess = ensure_session(guard)?;
    if !sess.started {
        let rd_sess = Proxy::new(&sess.conn, BUS_RD, sess.rd_path.as_str(), IFACE_RD_SESSION)
            .map_err(|e| MediaError::Other(format!("RD session proxy: {e}")))?;
        rd_sess
            .call::<_, _, ()>("Start", &())
            .map_err(|e| MediaError::Other(format!("RemoteDesktop.Session.Start: {e}")))?;
        sess.started = true;
    }
    let rd_sess = Proxy::new(&sess.conn, BUS_RD, sess.rd_path.as_str(), IFACE_RD_SESSION)
        .map_err(|e| MediaError::Other(format!("RD session proxy: {e}")))?;
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = rd_sess
        .call("ConnectToEIS", &(opts,))
        .map_err(|e| MediaError::Other(format!("ConnectToEIS: {e}")))?;
    Ok(OwnedFd::from(fd))
}

fn actor_ensure_stream(
    use_virtual: bool,
    display_id: u32,
    guard: &mut Option<SessionInner>,
) -> Result<StreamTarget> {
    let sess = ensure_session(guard)?;

    // In `--virtual-monitor` mode, skip DisplayConfig precondition so zero-monitor
    // headless GNOME sessions work cleanly without failing before RecordVirtual.
    let disp = if use_virtual {
        None
    } else {
        let displays = query_display_config(&sess.conn)?;
        displays
            .iter()
            .find(|d| d.display_id == display_id)
            .or_else(|| displays.first())
            .cloned()
    };

    let key = if use_virtual || disp.is_none() {
        "__virtual__".to_owned()
    } else {
        disp.as_ref().unwrap().connector.clone()
    };

    if let Some(existing) = sess.streams.get(&key) {
        let alive = Proxy::new(
            &sess.conn,
            BUS_SC,
            existing.stream_path.as_str(),
            IFACE_SC_STREAM,
        )
        .and_then(|p| p.get_property::<HashMap<String, OwnedValue>>("Parameters"))
        .is_ok();
        if alive {
            return Ok(existing.target.clone());
        }
        sess.streams.remove(&key);
    }

    let sc_sess = Proxy::new(&sess.conn, BUS_SC, sess.sc_path.as_str(), IFACE_SC_SESSION)
        .map_err(|e| MediaError::Other(format!("SC session proxy: {e}")))?;

    let mut props: HashMap<&str, Value<'_>> = HashMap::new();
    props.insert("cursor-mode", Value::from(CURSOR_MODE_METADATA));
    props.insert("is-recording", Value::from(false));

    let stream_path: OwnedObjectPath = if key == "__virtual__" {
        sc_sess
            .call("RecordVirtual", &(props,))
            .map_err(|e| MediaError::Other(format!("RecordVirtual: {e}")))?
    } else {
        sc_sess
            .call("RecordMonitor", &(key.as_str(), props))
            .map_err(|e| MediaError::Other(format!("RecordMonitor({key}): {e}")))?
    };

    // Subscribe to `PipeWireStreamAdded` BEFORE calling `Start()`, and receive it on a
    // helper waiter thread with a real `recv_timeout` so `mutter-dbus` can never hang forever.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE_SC_STREAM)
        .map_err(|e| MediaError::Other(format!("match rule iface: {e}")))?
        .member("PipeWireStreamAdded")
        .map_err(|e| MediaError::Other(format!("match rule member: {e}")))?
        .path(stream_path.as_str())
        .map_err(|e| MediaError::Other(format!("match rule path: {e}")))?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &sess.conn, Some(8))
        .map_err(|e| MediaError::Other(format!("subscribe PipeWireStreamAdded: {e}")))?;

    let (sig_tx, sig_rx) = mpsc::channel::<u32>();
    let _waiter = thread::Builder::new()
        .name("mutter-pw-wait".into())
        .spawn(move || {
            for msg in signals {
                if let Ok(msg) = msg
                    && let Ok(id) = msg.body().deserialize::<u32>()
                {
                    let _ = sig_tx.send(id);
                    break;
                }
            }
        });

    let was_started = sess.started;
    if !sess.started {
        let rd_sess = Proxy::new(&sess.conn, BUS_RD, sess.rd_path.as_str(), IFACE_RD_SESSION)
            .map_err(|e| MediaError::Other(format!("RD session proxy: {e}")))?;
        rd_sess
            .call::<_, _, ()>("Start", &())
            .map_err(|e| MediaError::Other(format!("RemoteDesktop.Session.Start: {e}")))?;
        sess.started = true;
    }
    let stream_proxy = Proxy::new(&sess.conn, BUS_SC, stream_path.as_str(), IFACE_SC_STREAM)
        .map_err(|e| MediaError::Other(format!("SC stream proxy: {e}")))?;
    if was_started {
        stream_proxy
            .call::<_, _, ()>("Start", &())
            .map_err(|e| MediaError::Other(format!("ScreenCast.Stream.Start: {e}")))?;
    } else {
        let _ = stream_proxy.call::<_, _, ()>("Start", &());
    }

    let node_id = match sig_rx.recv_timeout(STREAM_ADDED_TIMEOUT) {
        Ok(id) => id,
        Err(_) => {
            let _ = stream_proxy.call::<_, _, ()>("Stop", &());
            return Err(MediaError::Other(
                "timed out waiting for PipeWireStreamAdded from Mutter".into(),
            ));
        }
    };

    let params: HashMap<String, OwnedValue> = stream_proxy
        .get_property("Parameters")
        .unwrap_or_default();
    drop(stream_proxy);
    drop(sc_sess);
    let mapping_id = params
        .get("mapping-id")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or_default()
        .to_owned();

    let param_size = params
        .get("size")
        .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
        .filter(|&(w, h)| w > 0 && h > 0)
        .map(|(w, h)| (w as u32, h as u32));

    let (width, height) = param_size
        .or_else(|| disp.as_ref().map(|d| d.size_pixels))
        .unwrap_or((1920, 1080));

    let target = StreamTarget {
        backend: StreamBackend::PipeWire {
            pipewire_fd: None,
            node_id,
        },
        mapping_id,
        connector: key.clone(),
        width,
        height,
    };
    sess.streams.insert(
        key,
        ActiveStream {
            stream_path,
            target: target.clone(),
        },
    );
    Ok(target)
}

impl Drop for LinuxDesktopSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// D-Bus types for `org.gnome.Mutter.DisplayConfig.GetCurrentState`:
// (u serial,
//  a((ssss)a(siiddada{sv})a{sv}) monitors,
//  a(iiduba(ssss)a{sv}) logical_monitors,
//  a{sv} properties)
type MonitorId = (String, String, String, String);
type ModeInfo = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type MonitorEntry = (MonitorId, Vec<ModeInfo>, HashMap<String, OwnedValue>);
type LogicalMonitor = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<MonitorId>,
    HashMap<String, OwnedValue>,
);
type DisplayState = (
    u32,
    Vec<MonitorEntry>,
    Vec<LogicalMonitor>,
    HashMap<String, OwnedValue>,
);

/// Computes effective pixel dimensions and logical stage points given physical
/// mode `(pw, ph)`, Mutter `transform`, `scale`, and `layout_mode` (`1`=logical, `2`=physical).
pub(crate) fn resolve_monitor_geometry(
    pw: u32,
    ph: u32,
    scale: f64,
    transform: u32,
    layout_mode: u32,
) -> ((u32, u32), (f64, f64)) {
    // Mutter transforms 1 (90), 3 (270), 5 (flipped-90), 7 (flipped-270) swap width and height.
    let (rot_w, rot_h) = if matches!(transform, 1 | 3 | 5 | 7) {
        (ph, pw)
    } else {
        (pw, ph)
    };
    let s = if scale > 0.1 { scale } else { 1.0 };
    // layout_mode == 2 is physical (default GNOME without scale-monitor-framebuffer):
    // stage coordinates equal physical pixels; layout_mode == 1 is logical (divided by scale).
    let size_points = if layout_mode == 2 {
        (f64::from(rot_w), f64::from(rot_h))
    } else {
        (f64::from(rot_w) / s, f64::from(rot_h) / s)
    };
    ((rot_w, rot_h), size_points)
}

fn query_display_config(conn: &Connection) -> Result<Vec<LinuxDisplay>> {
    let proxy = Proxy::new(conn, BUS_DISPLAY, PATH_DISPLAY, BUS_DISPLAY)
        .map_err(|e| MediaError::Other(format!("DisplayConfig proxy: {e}")))?;
    let (_serial, monitors, logicals, props): DisplayState = proxy
        .call("GetCurrentState", &())
        .map_err(|e| MediaError::Other(format!("DisplayConfig.GetCurrentState: {e}")))?;

    let layout_mode = props
        .get("layout-mode")
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);

    let mut mon_map: HashMap<String, (u32, u32, u32, String)> = HashMap::new();
    for ((connector, vendor, product, _serial), modes, mprops) in &monitors {
        let mut chosen = None;
        for m in modes {
            let is_cur = m
                .6
                .get("is-current")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if is_cur {
                chosen = Some((m.1.max(1) as u32, m.2.max(1) as u32, m.3.round().max(1.0) as u32));
                break;
            }
        }
        if chosen.is_none()
            && let Some(m) = modes.first()
        {
            chosen = Some((m.1.max(1) as u32, m.2.max(1) as u32, m.3.round().max(1.0) as u32));
        }
        if let Some((w, h, hz)) = chosen {
            let display_name = mprops
                .get("display-name")
                .and_then(|v| <&str>::try_from(v).ok())
                .map(|s| s.to_owned())
                .filter(|s| !s.is_empty() && s != "MetaVendor")
                .unwrap_or_else(|| {
                    if !product.is_empty() {
                        format!("{product} ({connector})")
                    } else if !vendor.is_empty() {
                        format!("{vendor} ({connector})")
                    } else {
                        connector.clone()
                    }
                });
            mon_map.insert(connector.clone(), (w, h, hz, display_name));
        }
    }

    let mut out = Vec::new();
    for (x, y, scale, transform, primary, members, _lprops) in &logicals {
        for (connector, _, _, _) in members {
            if let Some((pw, ph, hz, name)) = mon_map.get(connector) {
                let s = if *scale > 0.1 { *scale } else { 1.0 };
                let (size_pixels, size_points) =
                    resolve_monitor_geometry(*pw, *ph, s, *transform, layout_mode);
                out.push(LinuxDisplay {
                    display_id: 0,
                    connector: connector.clone(),
                    name: name.clone(),
                    origin_points: (f64::from(*x), f64::from(*y)),
                    size_points,
                    size_pixels,
                    scale: s,
                    refresh_hz: *hz,
                    primary: *primary,
                    mapping_id: String::new(),
                });
            }
        }
    }

    // Primary display first (§6.7), then assign dense indices.
    out.sort_by_key(|d| !d.primary);
    for (i, d) in out.iter_mut().enumerate() {
        d.display_id = i as u32;
    }

    if out.is_empty() {
        if let Some((connector, (pw, ph, hz, name))) = mon_map.into_iter().next() {
            out.push(LinuxDisplay {
                display_id: 0,
                connector,
                name,
                origin_points: (0.0, 0.0),
                size_points: (f64::from(pw), f64::from(ph)),
                size_pixels: (pw, ph),
                scale: 1.0,
                refresh_hz: hz,
                primary: true,
                mapping_id: String::new(),
            });
        } else {
            return Err(MediaError::Unavailable(
                "no active GNOME displays available".into(),
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_config_geometry_honors_layout_mode_and_rotation() {
        // Logical mode (layout-mode = 1), 2x scale, unrotated.
        assert_eq!(
            resolve_monitor_geometry(3840, 2160, 2.0, 0, 1),
            ((3840, 2160), (1920.0, 1080.0))
        );
        // Physical mode (layout-mode = 2), 2x scale, unrotated: stage coords are physical pixels.
        assert_eq!(
            resolve_monitor_geometry(3840, 2160, 2.0, 0, 2),
            ((3840, 2160), (3840.0, 2160.0))
        );
        // Rotated 90 deg (transform = 1), logical mode, 1.5x fractional scale.
        assert_eq!(
            resolve_monitor_geometry(2560, 1440, 1.5, 1, 1),
            ((1440, 2560), (960.0, 2560.0 / 1.5))
        );
        // Flipped-270 deg (transform = 7), physical mode.
        assert_eq!(
            resolve_monitor_geometry(1920, 1080, 2.0, 7, 2),
            ((1080, 1920), (1080.0, 1920.0))
        );
    }
}
