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
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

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

#[derive(Clone, Debug, PartialEq)]
pub struct LinuxDisplay {
    pub display_id: u32,
    pub connector: String,
    pub name: String,
    pub origin_points: (f64, f64),
    pub size_points: (f64, f64),
    pub size_pixels: (u32, u32),
    pub scale: f64,
    pub refresh_hz: u32,
    pub primary: bool,
}

#[derive(Clone, Debug)]
pub struct StreamTarget {
    pub node_id: u32,
    pub mapping_id: String,
    pub connector: String,
    pub width: u32,
    pub height: u32,
}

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
    RemoteDesktopSessionPath(mpsc::Sender<Result<(String, bool)>>),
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
    /// primary display first.
    pub fn displays(&self) -> Result<Vec<LinuxDisplay>> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::Displays(reply_tx))
            .map_err(|_| MediaError::Other("mutter-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("mutter-dbus thread dropped reply".into()))?
    }

    /// Returns the active RemoteDesktop session object path (for clipboard D-Bus bridge).
    pub fn remote_desktop_session_path(&self) -> Result<(String, bool)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(MutterCmd::RemoteDesktopSessionPath(reply_tx))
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

fn run_mutter_actor(use_virtual: bool, rx: mpsc::Receiver<MutterCmd>) {
    let mut state: Option<SessionInner> = None;
    let mut display_conn: Option<Connection> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            MutterCmd::Displays(reply) => {
                let res = (|| {
                    if display_conn.is_none() {
                        display_conn = Some(Connection::session().map_err(|e| {
                            MediaError::Other(format!("session D-Bus connect: {e}"))
                        })?);
                    }
                    query_display_config(display_conn.as_ref().unwrap())
                })();
                if res.is_err() {
                    display_conn = None;
                }
                let _ = reply.send(res);
            }
            MutterCmd::RemoteDesktopSessionPath(reply) => {
                let res = ensure_session(&mut state)
                    .map(|s| (s.rd_path.to_string(), s.clipboard_enabled));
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

        // Enable clipboard before Start() if supported (Mutter allows before/after Start).
        let mut clip_props: HashMap<&str, Value<'_>> = HashMap::new();
        let empty_mimes: Vec<String> = Vec::new();
        clip_props.insert("mime-types", Value::from(empty_mimes));
        let clipboard_enabled = rd_sess
            .call::<_, _, ()>("EnableClipboard", &(clip_props,))
            .is_ok();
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
    let displays = query_display_config(&sess.conn)?;
    let disp = displays
        .iter()
        .find(|d| d.display_id == display_id)
        .or_else(|| displays.first())
        .cloned();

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

    // Subscribe to `PipeWireStreamAdded` BEFORE calling `Start()` so we never miss it.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE_SC_STREAM)
        .map_err(|e| MediaError::Other(format!("match rule iface: {e}")))?
        .member("PipeWireStreamAdded")
        .map_err(|e| MediaError::Other(format!("match rule member: {e}")))?
        .path(stream_path.as_str())
        .map_err(|e| MediaError::Other(format!("match rule path: {e}")))?
        .build();
    let mut signals = MessageIterator::for_match_rule(rule, &sess.conn, Some(8))
        .map_err(|e| MediaError::Other(format!("subscribe PipeWireStreamAdded: {e}")))?;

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
        // Streams added to an already-started ScreenCast session must be started explicitly.
        stream_proxy
            .call::<_, _, ()>("Start", &())
            .map_err(|e| MediaError::Other(format!("ScreenCast.Stream.Start: {e}")))?;
    } else {
        // `RemoteDesktop.Session.Start` starts the coupled ScreenCast session and any
        // streams recorded before it; calling Stream.Start is either a no-op or starts it
        // on older Mutter versions.
        let _ = stream_proxy.call::<_, _, ()>("Start", &());
    }

    // Wait up to 5 seconds for `PipeWireStreamAdded(u32)`.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut node_id = None;
    while Instant::now() < deadline {
        if let Some(Ok(msg)) = signals.next()
            && let Ok(id) = msg.body().deserialize::<u32>()
        {
            node_id = Some(id);
            break;
        }
    }
    let node_id = node_id
        .ok_or_else(|| MediaError::Other("timed out waiting for PipeWireStreamAdded".into()))?;

    let params: HashMap<String, OwnedValue> = stream_proxy
        .get_property("Parameters")
        .unwrap_or_default();
    drop(stream_proxy);
    drop(sc_sess);
    drop(signals);
    let mapping_id = params
        .get("mapping-id")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or_default()
        .to_owned();

    let (width, height) = disp
        .as_ref()
        .map(|d| d.size_pixels)
        .unwrap_or((1920, 1080));

    let target = StreamTarget {
        node_id,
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

fn query_display_config(conn: &Connection) -> Result<Vec<LinuxDisplay>> {
    let proxy = Proxy::new(conn, BUS_DISPLAY, PATH_DISPLAY, BUS_DISPLAY)
        .map_err(|e| MediaError::Other(format!("DisplayConfig proxy: {e}")))?;
    let (_serial, monitors, logicals, _props): DisplayState = proxy
        .call("GetCurrentState", &())
        .map_err(|e| MediaError::Other(format!("DisplayConfig.GetCurrentState: {e}")))?;

    let mut mon_map: HashMap<String, (u32, u32, u32, String)> = HashMap::new();
    for ((connector, vendor, product, _serial), modes, props) in &monitors {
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
            let display_name = props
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
    for (x, y, scale, _transform, primary, members, _lprops) in &logicals {
        for (connector, _, _, _) in members {
            if let Some((pw, ph, hz, name)) = mon_map.get(connector) {
                let s = if *scale > 0.1 { *scale } else { 1.0 };
                out.push(LinuxDisplay {
                    display_id: 0,
                    connector: connector.clone(),
                    name: name.clone(),
                    origin_points: (f64::from(*x), f64::from(*y)),
                    size_points: (f64::from(*pw) / s, f64::from(*ph) / s),
                    size_pixels: (*pw, *ph),
                    scale: s,
                    refresh_hz: *hz,
                    primary: *primary,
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
        // Headless GNOME with 0 active logical monitors: report first known monitor or default.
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
            });
        } else {
            return Err(MediaError::Unavailable(
                "no active GNOME displays available".into(),
            ));
        }
    }
    Ok(out)
}
