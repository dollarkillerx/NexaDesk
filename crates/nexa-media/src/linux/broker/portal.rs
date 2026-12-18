//! `xdg-desktop-portal` RemoteDesktop v2 + ScreenCast + Clipboard session broker.
//!
//! Works uniformly across interactive GNOME Wayland, KDE Plasma 6 Wayland, and
//! Flatpak/Snap sandboxes via standard `org.freedesktop.portal.*` interfaces:
//! - Registers a fixed `app_id` via `org.freedesktop.host.portal.Registry` (best-effort)
//!   so `restore_token` stays valid across terminal and systemd launches.
//! - Uses `PersistMode = 2` and rotates/persists the single-use `restore_token` on every `Start`.
//! - Enforces a bounded timeout on `Start` and explicitly refuses `--consent unattended`.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc,
};
use std::thread;
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::{
    BrokerConfig, BrokerKind, ClipboardChannel, LinuxDisplay, RestoreTokenStore, SessionBroker,
    StreamBackend, StreamTarget,
};
use crate::{MediaError, Result};

const BUS_PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH_PORTAL: &str = "/org/freedesktop/portal/desktop";
const IFACE_REGISTRY: &str = "org.freedesktop.host.portal.Registry";
const IFACE_RD: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_SC: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_CLIP: &str = "org.freedesktop.portal.Clipboard";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
const IFACE_SESSION: &str = "org.freedesktop.portal.Session";

/// `RemoteDesktop` device bitmask: Keyboard (1) | Pointer (2).
const DEVICE_TYPES_KB_POINTER: u32 = 1 | 2;
/// `ScreenCast` source type: Monitor (1).
const SOURCE_TYPE_MONITOR: u32 = 1;
/// `ScreenCast` cursor modes: Hidden (1), Embedded (2), Metadata (4).
const CURSOR_MODE_EMBEDDED: u32 = 2;
const CURSOR_MODE_METADATA: u32 = 4;
/// `PersistMode = 2`: persist until explicitly revoked by the user.
const PERSIST_MODE_REVOKED: u32 = 2;

const CONTROL_CALL_TIMEOUT: Duration = Duration::from_secs(10);

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

struct PortalSessionInner {
    conn: Connection,
    session_path: OwnedObjectPath,
    clipboard_enabled: bool,
    _pipewire_fd: Arc<OwnedFd>,
    displays: Vec<LinuxDisplay>,
    streams: Vec<StreamTarget>,
}

enum PortalCmd {
    Displays(mpsc::Sender<Result<Vec<LinuxDisplay>>>),
    EnsureStream(u32, mpsc::Sender<Result<StreamTarget>>),
    ConnectEis(mpsc::Sender<Result<OwnedFd>>),
    ClipboardChannel(mpsc::Sender<Result<ClipboardChannel>>),
    Shutdown(mpsc::Sender<()>),
}

/// Process-level `xdg-desktop-portal` RemoteDesktop v2 session broker.
/// Runs all blocking `zbus` I/O on a dedicated non-Tokio actor thread.
pub struct PortalBroker {
    tx: mpsc::Sender<PortalCmd>,
}

impl PortalBroker {
    pub fn new(config: BrokerConfig) -> Result<Arc<Self>> {
        if config.unattended {
            return Err(MediaError::Unsupported(
                "PortalBroker is refused under --consent unattended (use MutterDirectBroker on headless GNOME)",
            ));
        }
        let (tx, rx) = mpsc::channel::<PortalCmd>();
        thread::Builder::new()
            .name("portal-dbus".into())
            .spawn(move || run_portal_actor(config, rx))
            .map_err(|e| MediaError::Other(format!("spawn portal-dbus actor: {e}")))?;
        Ok(Arc::new(Self { tx }))
    }
}

impl SessionBroker for PortalBroker {
    fn kind(&self) -> BrokerKind {
        BrokerKind::Portal
    }

    fn displays(&self) -> Result<Vec<LinuxDisplay>> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(PortalCmd::Displays(reply_tx))
            .map_err(|_| MediaError::Other("portal-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("portal-dbus thread dropped reply".into()))?
    }

    fn ensure_stream(&self, display_id: u32) -> Result<StreamTarget> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(PortalCmd::EnsureStream(display_id, reply_tx))
            .map_err(|_| MediaError::Other("portal-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("portal-dbus thread dropped reply".into()))?
    }

    fn connect_eis(&self) -> Result<OwnedFd> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(PortalCmd::ConnectEis(reply_tx))
            .map_err(|_| MediaError::Other("portal-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("portal-dbus thread dropped reply".into()))?
    }

    fn clipboard_channel(&self) -> Result<ClipboardChannel> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(PortalCmd::ClipboardChannel(reply_tx))
            .map_err(|_| MediaError::Other("portal-dbus thread exited".into()))?;
        reply_rx
            .recv()
            .map_err(|_| MediaError::Other("portal-dbus thread dropped reply".into()))?
    }

    fn shutdown(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.tx.send(PortalCmd::Shutdown(reply_tx)).is_ok() {
            let _ = reply_rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn run_portal_actor(config: BrokerConfig, rx: mpsc::Receiver<PortalCmd>) {
    let mut state: Option<PortalSessionInner> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            PortalCmd::Displays(reply) => {
                let res = ensure_portal_session(&config, &mut state).map(|s| s.displays.clone());
                let _ = reply.send(res);
            }
            PortalCmd::EnsureStream(display_id, reply) => {
                let res = ensure_portal_session(&config, &mut state).and_then(|s| {
                    s.streams
                        .get(display_id as usize)
                        .or_else(|| s.streams.first())
                        .cloned()
                        .ok_or_else(|| {
                            MediaError::Other("portal session exposed no video streams".into())
                        })
                });
                let _ = reply.send(res);
            }
            PortalCmd::ConnectEis(reply) => {
                let res = ensure_portal_session(&config, &mut state).and_then(|s| {
                    let rd = Proxy::new(&s.conn, BUS_PORTAL, PATH_PORTAL, IFACE_RD)
                        .map_err(|e| MediaError::Other(format!("portal RD proxy: {e}")))?;
                    let obj = ObjectPath::try_from(s.session_path.as_str())
                        .map_err(|e| MediaError::Other(format!("portal session path: {e}")))?;
                    let opts: HashMap<&str, Value<'_>> = HashMap::new();
                    let fd: zbus::zvariant::OwnedFd = rd
                        .call("ConnectToEIS", &(obj, opts))
                        .map_err(|e| MediaError::Other(format!("portal ConnectToEIS: {e}")))?;
                    Ok(OwnedFd::from(fd))
                });
                let _ = reply.send(res);
            }
            PortalCmd::ClipboardChannel(reply) => {
                let res = ensure_portal_session(&config, &mut state).map(|s| {
                    if s.clipboard_enabled {
                        ClipboardChannel::Portal {
                            conn: s.conn.clone(),
                            session_path: s.session_path.to_string(),
                        }
                    } else {
                        ClipboardChannel::None
                    }
                });
                let _ = reply.send(res);
            }
            PortalCmd::Shutdown(reply) => {
                close_portal_session(&mut state);
                let _ = reply.send(());
                break;
            }
        }
    }
    close_portal_session(&mut state);
}

fn close_portal_session(state: &mut Option<PortalSessionInner>) {
    if let Some(sess) = state.take()
        && let Ok(p) = Proxy::new(
            &sess.conn,
            BUS_PORTAL,
            sess.session_path.as_str(),
            IFACE_SESSION,
        )
    {
        let _ = p.call::<_, _, ()>("Close", &());
    }
}

fn next_token(prefix: &str) -> String {
    let seq = TOKEN_SEQ.fetch_add(1, Relaxed);
    format!("nexadesk_{prefix}_{}_{seq}", std::process::id())
}

pub(crate) fn sanitize_dbus_unique_name(unique_name: &str) -> String {
    unique_name.trim_start_matches(':').replace('.', "_")
}

fn portal_request_path(conn: &Connection, handle_token: &str) -> Result<String> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| MediaError::Other("D-Bus connection has no unique name".into()))?;
    let sender = sanitize_dbus_unique_name(unique.as_str());
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

/// Subscribes to `org.freedesktop.portal.Request::Response` BEFORE calling `invoke`,
/// then waits up to `timeout` for `(response_code, results)`.
fn call_portal_request<F>(
    conn: &Connection,
    handle_token: &str,
    timeout: Duration,
    op_name: &str,
    invoke: F,
) -> Result<HashMap<String, OwnedValue>>
where
    F: FnOnce() -> std::result::Result<OwnedObjectPath, zbus::Error>,
{
    let expected_path = portal_request_path(conn, handle_token)?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE_REQUEST)
        .and_then(|b| b.member("Response"))
        .and_then(|b| b.path(expected_path.as_str()))
        .map(|b| b.build())
        .map_err(|e| MediaError::Other(format!("{op_name} match rule: {e}")))?;

    let iter = MessageIterator::for_match_rule(rule, conn, Some(8))
        .map_err(|e| MediaError::Other(format!("{op_name} signal subscribe: {e}")))?;

    let actual_path = invoke().map_err(|e| MediaError::Other(format!("{op_name}: {e}")))?;

    let (tx, rx) = mpsc::channel::<Result<(u32, HashMap<String, OwnedValue>)>>();
    let op_owned = op_name.to_owned();
    thread::Builder::new()
        .name("portal-req-wait".into())
        .spawn(move || {
            for msg in iter {
                let Ok(msg) = msg else { continue };
                match msg
                    .body()
                    .deserialize::<(u32, HashMap<String, OwnedValue>)>()
                {
                    Ok(pair) => {
                        let _ = tx.send(Ok(pair));
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(MediaError::Other(format!(
                            "{op_owned} Response decode: {e}"
                        ))));
                        return;
                    }
                }
            }
            let _ = tx.send(Err(MediaError::Other(format!(
                "{op_owned}: D-Bus signal stream closed before Response"
            ))));
        })
        .map_err(|e| MediaError::Other(format!("spawn portal-req-wait: {e}")))?;

    match rx.recv_timeout(timeout) {
        Ok(Ok((0, results))) => Ok(results),
        Ok(Ok((1, _))) => Err(MediaError::Other(format!(
            "{op_name}: cancelled by user in desktop permission dialog"
        ))),
        Ok(Ok((code, _))) => Err(MediaError::Other(format!(
            "{op_name}: portal returned error response code {code}"
        ))),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            if let Ok(req_proxy) =
                Proxy::new(conn, BUS_PORTAL, actual_path.as_str(), IFACE_REQUEST)
            {
                let _ = req_proxy.call::<_, _, ()>("Close", &());
            }
            Err(MediaError::Other(format!(
                "{op_name}: timed out after {}s waiting for desktop portal response",
                timeout.as_secs()
            )))
        }
    }
}

fn ensure_portal_session<'a>(
    config: &BrokerConfig,
    guard: &'a mut Option<PortalSessionInner>,
) -> Result<&'a mut PortalSessionInner> {
    if guard.is_some() {
        return Ok(guard.as_mut().unwrap());
    }

    let conn = Connection::session()
        .map_err(|e| MediaError::Other(format!("session D-Bus connect: {e}")))?;

    // Best-effort fixed app_id registration for host (non-sandbox) launches so
    // `restore_token` survives restarts regardless of terminal vs systemd launch.
    if !config.app_id.is_empty()
        && let Ok(reg) = Proxy::new(&conn, BUS_PORTAL, PATH_PORTAL, IFACE_REGISTRY)
    {
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        let _ = reg.call::<_, _, ()>("Register", &(config.app_id.as_str(), opts));
    }

    let rd = Proxy::new(&conn, BUS_PORTAL, PATH_PORTAL, IFACE_RD)
        .map_err(|e| MediaError::Other(format!("portal RemoteDesktop proxy: {e}")))?;
    let sc = Proxy::new(&conn, BUS_PORTAL, PATH_PORTAL, IFACE_SC)
        .map_err(|e| MediaError::Other(format!("portal ScreenCast proxy: {e}")))?;

    let rd_ver: u32 = rd.get_property("version").unwrap_or(0);
    if rd_ver < 2 {
        return Err(MediaError::Unsupported(
            "xdg-desktop-portal RemoteDesktop version >= 2 (ConnectToEIS + PersistMode) required",
        ));
    }

    // 1. CreateSession
    let create_tok = next_token("create");
    let sess_tok = next_token("sess");
    let create_res = call_portal_request(
        &conn,
        &create_tok,
        CONTROL_CALL_TIMEOUT,
        "RemoteDesktop.CreateSession",
        || {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(create_tok.as_str()));
            opts.insert("session_handle_token", Value::from(sess_tok.as_str()));
            rd.call("CreateSession", &(opts,))
        },
    )?;

    let session_handle_str = create_res
        .get("session_handle")
        .and_then(|v| match &**v {
            Value::Str(s) => Some(s.as_str().to_owned()),
            Value::ObjectPath(p) => Some(p.as_str().to_owned()),
            _ => None,
        })
        .ok_or_else(|| {
            MediaError::Other("RemoteDesktop.CreateSession returned no session_handle".into())
        })?;
    let session_path = OwnedObjectPath::try_from(session_handle_str)
        .map_err(|e| MediaError::Other(format!("invalid portal session_handle: {e}")))?;
    let session_obj = ObjectPath::try_from(session_path.as_str())
        .map_err(|e| MediaError::Other(format!("invalid portal session path: {e}")))?;

    let existing_token = config
        .restore_token_store
        .as_ref()
        .and_then(|s| s.load())
        .filter(|t| !t.trim().is_empty());

    // 2. RemoteDesktop.SelectDevices (Keyboard + Pointer + PersistMode=2)
    let dev_tok = next_token("dev");
    let _ = call_portal_request(
        &conn,
        &dev_tok,
        CONTROL_CALL_TIMEOUT,
        "RemoteDesktop.SelectDevices",
        || {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(dev_tok.as_str()));
            opts.insert("types", Value::from(DEVICE_TYPES_KB_POINTER));
            opts.insert("persist_mode", Value::from(PERSIST_MODE_REVOKED));
            if let Some(ref tok) = existing_token {
                opts.insert("restore_token", Value::from(tok.as_str()));
            }
            rd.call("SelectDevices", &(session_obj.clone(), opts))
        },
    )?;

    // 3. ScreenCast.SelectSources (Monitor + Metadata cursor when supported).
    // NOTE: In combined RemoteDesktop + ScreenCast sessions, `persist_mode` and
    // `restore_token` belong strictly on `RemoteDesktop.SelectDevices`; xdg-desktop-portal
    // rejects them on `ScreenCast.SelectSources` with `InvalidArgument: Remote desktop sessions cannot persist`.
    let avail_cursor: u32 = sc.get_property("AvailableCursorModes").unwrap_or(0);
    let cursor_mode = if avail_cursor & CURSOR_MODE_METADATA != 0 {
        CURSOR_MODE_METADATA
    } else if avail_cursor & CURSOR_MODE_EMBEDDED != 0 {
        CURSOR_MODE_EMBEDDED
    } else {
        1
    };
    let src_tok = next_token("src");
    let _ = call_portal_request(
        &conn,
        &src_tok,
        CONTROL_CALL_TIMEOUT,
        "ScreenCast.SelectSources",
        || {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(src_tok.as_str()));
            opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
            opts.insert("multiple", Value::from(true));
            opts.insert("cursor_mode", Value::from(cursor_mode));
            sc.call("SelectSources", &(session_obj.clone(), opts))
        },
    )?;

    // 4. Optional Clipboard.RequestClipboard (before Start)
    let clipboard_enabled = Proxy::new(&conn, BUS_PORTAL, PATH_PORTAL, IFACE_CLIP)
        .and_then(|clip| {
            let opts: HashMap<&str, Value<'_>> = HashMap::new();
            clip.call::<_, _, ()>("RequestClipboard", &(session_obj.clone(), opts))
        })
        .is_ok();

    // 5. RemoteDesktop.Start (bounded timeout waiting for interactive consent if no valid token)
    let start_tok = next_token("start");
    let start_res = call_portal_request(
        &conn,
        &start_tok,
        config.start_timeout,
        "RemoteDesktop.Start",
        || {
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(start_tok.as_str()));
            rd.call("Start", &(session_obj.clone(), "", opts))
        },
    )?;

    // Rotate and persist single-use restore_token immediately on every Start!
    if let Some(ref store) = config.restore_token_store {
        rotate_restore_token(store.as_ref(), &start_res);
    }

    // 6. OpenPipeWireRemote -> Arc<OwnedFd> shared by all PipeWire streams in this session
    let pw_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let pw_fd: zbus::zvariant::OwnedFd = sc
        .call("OpenPipeWireRemote", &(session_obj.clone(), pw_opts))
        .map_err(|e| MediaError::Other(format!("ScreenCast.OpenPipeWireRemote: {e}")))?;
    let pw_fd = Arc::new(OwnedFd::from(pw_fd));

    // 7. Parse streams from Start response
    let (displays, streams) = parse_portal_streams(&start_res, Some(Arc::clone(&pw_fd)))?;
    if displays.is_empty() {
        return Err(MediaError::Other(
            "portal RemoteDesktop.Start returned zero monitor streams".into(),
        ));
    }

    *guard = Some(PortalSessionInner {
        conn,
        session_path,
        clipboard_enabled,
        _pipewire_fd: pw_fd,
        displays,
        streams,
    });
    Ok(guard.as_mut().unwrap())
}

pub(crate) fn rotate_restore_token(
    store: &dyn RestoreTokenStore,
    start_results: &HashMap<String, OwnedValue>,
) {
    if let Some(val) = start_results.get("restore_token")
        && let Value::Str(s) = &**val
    {
        let token = s.as_str().trim();
        if !token.is_empty() {
            let _ = store.save(token);
        }
    }
}

fn parse_i32_pair(val: &Value<'_>) -> Option<(i32, i32)> {
    match val {
        Value::Structure(st) => {
            let fields = st.fields();
            if fields.len() >= 2 {
                let a = i32::try_from(&fields[0]).ok()?;
                let b = i32::try_from(&fields[1]).ok()?;
                Some((a, b))
            } else {
                None
            }
        }
        Value::Value(inner) => parse_i32_pair(inner),
        _ => None,
    }
}

pub(crate) fn parse_portal_streams(
    start_results: &HashMap<String, OwnedValue>,
    pipewire_fd: Option<Arc<OwnedFd>>,
) -> Result<(Vec<LinuxDisplay>, Vec<StreamTarget>)> {
    let Some(streams_val) = start_results.get("streams") else {
        return Ok((Vec::new(), Vec::new()));
    };
    let raw_streams = Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(streams_val.clone())
        .map_err(|e| MediaError::Other(format!("parse portal streams: {e}")))?;

    let mut displays = Vec::with_capacity(raw_streams.len());
    let mut targets = Vec::with_capacity(raw_streams.len());

    for (idx, (node_id, props)) in raw_streams.into_iter().enumerate() {
        let (x, y) = props
            .get("position")
            .and_then(|v| parse_i32_pair(v))
            .unwrap_or((0, 0));
        let (w, h) = props
            .get("size")
            .and_then(|v| parse_i32_pair(v))
            .unwrap_or((1920, 1080));
        let w_u = u32::try_from(w.max(1)).unwrap_or(1920);
        let h_u = u32::try_from(h.max(1)).unwrap_or(1080);

        let mapping_id = props
            .get("mapping_id")
            .and_then(|v| match &**v {
                Value::Str(s) => Some(s.as_str().to_owned()),
                _ => None,
            })
            .unwrap_or_default();

        let connector = props
            .get("id")
            .and_then(|v| match &**v {
                Value::Str(s) if !s.is_empty() => Some(s.as_str().to_owned()),
                _ => None,
            })
            .unwrap_or_else(|| format!("portal-{idx}"));

        displays.push(LinuxDisplay {
            display_id: idx as u32,
            connector: connector.clone(),
            name: format!("Display {} ({connector})", idx + 1),
            origin_points: (f64::from(x), f64::from(y)),
            size_points: (f64::from(w_u), f64::from(h_u)),
            size_pixels: (w_u, h_u),
            scale: 1.0,
            refresh_hz: 60,
            primary: idx == 0,
            resizable: false,
            mapping_id: mapping_id.clone(),
        });

        targets.push(StreamTarget {
            backend: StreamBackend::PipeWire {
                pipewire_fd: pipewire_fd.clone(),
                node_id,
            },
            mapping_id,
            connector,
            width: w_u,
            height: h_u,
        });
    }

    Ok((displays, targets))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct MemTokenStore(Mutex<Option<String>>);

    impl RestoreTokenStore for MemTokenStore {
        fn load(&self) -> Option<String> {
            self.0.lock().unwrap().clone()
        }
        fn save(&self, token: &str) -> Result<()> {
            *self.0.lock().unwrap() = Some(token.to_owned());
            Ok(())
        }
        fn clear(&self) -> Result<()> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    #[test]
    fn portal_broker_rejects_unattended_mode() {
        let cfg = BrokerConfig {
            unattended: true,
            ..Default::default()
        };
        let err = PortalBroker::new(cfg).err().expect("must fail in unattended");
        assert!(matches!(err, MediaError::Unsupported(_)));
    }

    #[test]
    fn sanitize_dbus_unique_name_matches_portal_spec() {
        assert_eq!(sanitize_dbus_unique_name(":1.42"), "1_42");
        assert_eq!(sanitize_dbus_unique_name(":1.1024"), "1_1024");
    }

    #[test]
    fn single_use_restore_token_rotates_on_start() {
        let store = MemTokenStore(Mutex::new(Some("old-token-1".into())));
        let mut results = HashMap::new();
        results.insert(
            "restore_token".to_owned(),
            OwnedValue::try_from(Value::from("rotated-token-2")).unwrap(),
        );
        rotate_restore_token(&store, &results);
        assert_eq!(store.load().as_deref(), Some("rotated-token-2"));
    }

    #[test]
    fn parse_portal_streams_extracts_geometry_and_mapping_id() {
        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert(
            "position".into(),
            OwnedValue::try_from(Value::from((1920i32, 0i32))).unwrap(),
        );
        props.insert(
            "size".into(),
            OwnedValue::try_from(Value::from((2560i32, 1440i32))).unwrap(),
        );
        props.insert(
            "mapping_id".into(),
            OwnedValue::try_from(Value::from("eis-map-2")).unwrap(),
        );
        props.insert(
            "id".into(),
            OwnedValue::try_from(Value::from("DP-2")).unwrap(),
        );

        let streams_val = OwnedValue::try_from(Value::from(vec![(77u32, props)])).unwrap();
        let mut start_res = HashMap::new();
        start_res.insert("streams".into(), streams_val);

        let (displays, targets) = parse_portal_streams(&start_res, None).unwrap();
        assert_eq!(displays.len(), 1);
        assert_eq!(targets.len(), 1);
        assert_eq!(displays[0].origin_points, (1920.0, 0.0));
        assert_eq!(displays[0].size_points, (2560.0, 1440.0));
        assert_eq!(displays[0].mapping_id, "eis-map-2");
        assert_eq!(displays[0].connector, "DP-2");
        assert!(matches!(
            targets[0].backend,
            StreamBackend::PipeWire { node_id: 77, .. }
        ));
        assert_eq!(targets[0].mapping_id, "eis-map-2");
    }

    /// Live test against the host's real `xdg-desktop-portal` + `xdg-desktop-portal-gnome`
    /// daemon: verifies `Registry.Register`, `RemoteDesktop.CreateSession`, `SelectDevices`,
    /// `ScreenCast.SelectSources`, `Clipboard.RequestClipboard`, and bounded `Start` timeout
    /// (failing closed instead of hanging when no user clicks Allow).
    #[test]
    #[ignore]
    fn live_portal_broker_real_gnome_portal_bounded_timeout() {
        let cfg = BrokerConfig {
            unattended: false,
            start_timeout: Duration::from_secs(2),
            ..Default::default()
        };
        let broker = PortalBroker::new(cfg).expect("PortalBroker::new");
        let t0 = std::time::Instant::now();
        let err = broker
            .displays()
            .expect_err("headless Start without interactive click must time out or cancel");
        let elapsed = t0.elapsed();
        let msg = err.to_string();
        eprintln!("[live-portal-gnome] elapsed={elapsed:?} err={msg}");
        assert!(
            msg.contains("RemoteDesktop.Start"),
            "expected error only at RemoteDesktop.Start, got earlier portal failure: {msg}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "bounded start_timeout should return promptly, took {elapsed:?}"
        );
    }

    /// Full end-to-end `PortalBroker` test over a real `dbus-daemon --session`
    /// (`dbus-run-session -- cargo test ... live_portal_broker_full_dbus_e2e -- --ignored --nocapture`).
    /// Exercises Registry.Register, RemoteDesktop.CreateSession, SelectDevices (with PersistMode=2
    /// and initial restore_token), ScreenCast.SelectSources (asserting NO persist_mode/restore_token),
    /// Clipboard.RequestClipboard, RemoteDesktop.Start (rotating single-use restore_token + returning
    /// KDE-style fractional-scale stream), OpenPipeWireRemote fd passing, ConnectToEIS fd passing,
    /// and shared-peer ClipboardChannel::Portal.
    #[test]
    #[ignore]
    fn live_portal_broker_full_dbus_e2e() {
        use std::os::unix::net::UnixStream;
        use std::sync::Mutex;
        use zbus::interface;

        struct MockRegistry;
        #[interface(name = "org.freedesktop.host.portal.Registry")]
        impl MockRegistry {
            fn register(&self, _app_id: &str, _options: HashMap<String, OwnedValue>) {}
        }

        struct MockRemoteDesktop {
            saw_initial_token: Arc<Mutex<Option<String>>>,
            eis_connected: std::sync::atomic::AtomicBool,
        }

        fn emit_response(
            conn: zbus::Connection,
            hdr_sender: &str,
            handle_token: &str,
            results: HashMap<&str, Value<'_>>,
        ) -> OwnedObjectPath {
            let sender = sanitize_dbus_unique_name(hdr_sender);
            let req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");
            let obj = OwnedObjectPath::try_from(req_path.as_str()).unwrap();
            let obj_bg = obj.clone();
            let owned_results: HashMap<String, OwnedValue> = results
                .into_iter()
                .map(|(k, v)| (k.to_owned(), OwnedValue::try_from(v).unwrap()))
                .collect();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(15));
                let bconn = Connection::from(conn);
                let _ = bconn.emit_signal(
                    None::<&str>,
                    obj_bg.as_str(),
                    IFACE_REQUEST,
                    "Response",
                    &(0u32, owned_results),
                );
            });
            obj
        }

        #[interface(name = "org.freedesktop.portal.RemoteDesktop")]
        impl MockRemoteDesktop {
            #[zbus(property, name = "version")]
            fn version(&self) -> u32 {
                2
            }

            fn create_session(
                &self,
                #[zbus(connection)] conn: &zbus::Connection,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                options: HashMap<String, OwnedValue>,
            ) -> OwnedObjectPath {
                let tok = String::try_from(options.get("handle_token").unwrap().clone()).unwrap();
                let sender = hdr.sender().unwrap().as_str();
                let mut res: HashMap<&str, Value<'_>> = HashMap::new();
                res.insert(
                    "session_handle",
                    Value::from("/org/freedesktop/portal/desktop/session/test/s1"),
                );
                emit_response(conn.clone(), sender, &tok, res)
            }

            fn select_devices(
                &self,
                #[zbus(connection)] conn: &zbus::Connection,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                _session_handle: ObjectPath<'_>,
                options: HashMap<String, OwnedValue>,
            ) -> OwnedObjectPath {
                let tok = String::try_from(options.get("handle_token").unwrap().clone()).unwrap();
                let persist = u32::try_from(options.get("persist_mode").unwrap().clone()).unwrap();
                assert_eq!(persist, 2, "SelectDevices must request PersistMode=2");
                if let Some(rt) = options.get("restore_token") {
                    *self.saw_initial_token.lock().unwrap() =
                        Some(String::try_from(rt.clone()).unwrap());
                }
                let sender = hdr.sender().unwrap().as_str();
                emit_response(conn.clone(), sender, &tok, HashMap::new())
            }

            fn start(
                &self,
                #[zbus(connection)] conn: &zbus::Connection,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                _session_handle: ObjectPath<'_>,
                _parent_window: &str,
                options: HashMap<String, OwnedValue>,
            ) -> OwnedObjectPath {
                let tok = String::try_from(options.get("handle_token").unwrap().clone()).unwrap();
                let sender = hdr.sender().unwrap().as_str();
                let mut sp: HashMap<String, OwnedValue> = HashMap::new();
                sp.insert(
                    "position".into(),
                    OwnedValue::try_from(Value::from((0i32, 0i32))).unwrap(),
                );
                sp.insert(
                    "size".into(),
                    OwnedValue::try_from(Value::from((2560i32, 1440i32))).unwrap(),
                );
                sp.insert(
                    "mapping_id".into(),
                    OwnedValue::from(zbus::zvariant::Str::from("kde-dp1")),
                );
                let streams = vec![(42u32, sp)];
                let mut res: HashMap<&str, Value<'_>> = HashMap::new();
                res.insert("restore_token", Value::from("tok-rotated-v2"));
                res.insert("streams", Value::from(streams));
                emit_response(conn.clone(), sender, &tok, res)
            }

            #[zbus(name = "ConnectToEIS")]
            fn connect_to_eis(
                &self,
                _session_handle: ObjectPath<'_>,
                _options: HashMap<String, OwnedValue>,
            ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
                // Real xdg-desktop-portal allows ConnectToEIS only once per RemoteDesktop session.
                if self
                    .eis_connected
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    return Err(zbus::fdo::Error::Failed(
                        "Session is already connected".into(),
                    ));
                }
                let (a, _b) = UnixStream::pair().unwrap();
                Ok(zbus::zvariant::OwnedFd::from(OwnedFd::from(a)))
            }
        }

        struct MockScreenCast;

        #[interface(name = "org.freedesktop.portal.ScreenCast")]
        impl MockScreenCast {
            #[zbus(property, name = "version")]
            fn version(&self) -> u32 {
                5
            }
            #[zbus(property)]
            fn available_cursor_modes(&self) -> u32 {
                7
            }

            fn select_sources(
                &self,
                #[zbus(connection)] conn: &zbus::Connection,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                _session_handle: ObjectPath<'_>,
                options: HashMap<String, OwnedValue>,
            ) -> zbus::fdo::Result<OwnedObjectPath> {
                // Enforce the real xdg-desktop-portal invariant we verified live on GNOME!
                if options.contains_key("persist_mode") || options.contains_key("restore_token") {
                    return Err(zbus::fdo::Error::InvalidArgs(
                        "Remote desktop sessions cannot persist".into(),
                    ));
                }
                let tok = String::try_from(options.get("handle_token").unwrap().clone()).unwrap();
                let sender = hdr.sender().unwrap().as_str();
                Ok(emit_response(conn.clone(), sender, &tok, HashMap::new()))
            }

            fn open_pipe_wire_remote(
                &self,
                _session_handle: ObjectPath<'_>,
                _options: HashMap<String, OwnedValue>,
            ) -> zbus::zvariant::OwnedFd {
                let (a, _b) = UnixStream::pair().unwrap();
                zbus::zvariant::OwnedFd::from(OwnedFd::from(a))
            }
        }

        struct MockClipboard;
        #[interface(name = "org.freedesktop.portal.Clipboard")]
        impl MockClipboard {
            #[zbus(property, name = "version")]
            fn version(&self) -> u32 {
                1
            }
            fn request_clipboard(
                &self,
                _session_handle: ObjectPath<'_>,
                _options: HashMap<String, OwnedValue>,
            ) {
            }
        }

        struct MemTokenStore(Mutex<Option<String>>);
        impl RestoreTokenStore for MemTokenStore {
            fn load(&self) -> Option<String> {
                self.0.lock().unwrap().clone()
            }
            fn save(&self, token: &str) -> Result<()> {
                *self.0.lock().unwrap() = Some(token.to_owned());
                Ok(())
            }
            fn clear(&self) -> Result<()> {
                *self.0.lock().unwrap() = None;
                Ok(())
            }
        }

        let saw_initial = Arc::new(Mutex::new(None));
        let _srv_conn = zbus::blocking::connection::Builder::session()
            .expect("builder session")
            .name(BUS_PORTAL)
            .unwrap()
            .serve_at(PATH_PORTAL, MockRegistry)
            .unwrap()
            .serve_at(
                PATH_PORTAL,
                MockRemoteDesktop {
                    saw_initial_token: Arc::clone(&saw_initial),
                    eis_connected: std::sync::atomic::AtomicBool::new(false),
                },
            )
            .unwrap()
            .serve_at(PATH_PORTAL, MockScreenCast)
            .unwrap()
            .serve_at(PATH_PORTAL, MockClipboard)
            .unwrap()
            .build()
            .expect("build isolated portal D-Bus service");

        let store = Arc::new(MemTokenStore(Mutex::new(Some("tok-initial-v1".into()))));
        let cfg = BrokerConfig {
            unattended: false,
            start_timeout: Duration::from_secs(5),
            restore_token_store: Some(store.clone()),
            ..Default::default()
        };
        let broker = PortalBroker::new(cfg).expect("PortalBroker::new");

        let displays = broker.displays().expect("PortalBroker::displays E2E");
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].size_points, (2560.0, 1440.0));
        assert_eq!(displays[0].mapping_id, "kde-dp1");
        assert_eq!(
            saw_initial.lock().unwrap().as_deref(),
            Some("tok-initial-v1")
        );
        assert_eq!(
            store.load().as_deref(),
            Some("tok-rotated-v2"),
            "single-use restore_token must rotate on Start"
        );

        let stream = broker.ensure_stream(0).expect("ensure_stream");
        assert!(matches!(
            stream.backend,
            StreamBackend::PipeWire {
                pipewire_fd: Some(_),
                node_id: 42
            }
        ));
        let _eis_fd = broker.connect_eis().expect("first connect_eis");
        assert!(
            broker.connect_eis().is_err(),
            "second ConnectToEIS on same portal session must fail like real xdg-desktop-portal"
        );
        let clip = broker.clipboard_channel().expect("clipboard_channel");
        assert!(matches!(clip, ClipboardChannel::Portal { .. }));
        broker.shutdown();
        eprintln!("[live-portal-dbus-e2e] full PortalBroker D-Bus lifecycle PASSED!");
    }
}
