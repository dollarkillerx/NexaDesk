//! The viewer core: connection, handshake and the session's lifetime.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{
            AtomicBool, AtomicU8, AtomicU32, AtomicU64,
            Ordering::{Relaxed, SeqCst},
        },
        mpsc::{self, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use nexa_auth::{
    DeviceIdentity, DevicePublicKey, PairingStore, PeerPolicy, Perms, client_config,
    peer_public_key, store::unix_now, tls::SERVER_NAME,
};
use nexa_clip::{ClipPolicy, GateStats};
use nexa_input::{FocusClass, Hid, PhysKey, Rewriter};
use nexa_media::PresentMode;
use nexa_net::{
    check::{PathClass, is_tailnet},
    path::CandKind,
    tailscale::{TailnetMonitor, TailscaleInfo},
    vsock::{VIRTUAL_PEER, bind_media_socket},
};
use nexa_session::{
    SessionError,
    bulk::{BulkLimiter, UplinkScavenger},
    clip::{
        ClipCallbacks, ClipChannel, ClipDirection, ClipHandle, ClipProgress, ClipSession, ClipStage,
    },
    framed::{FramedSend, accept_bi, open_bi, open_uni},
    handshake::{
        ControlChannel, FLUSH_TIMEOUT, Timeouts, ViewerAccepted, ViewerAuth, ViewerConfig,
        viewer_handshake,
    },
    proto::{
        AudioControl, CandidateUpdate, CloseReason, ControlBody, ControlMsg, Goodbye, InputMsg,
        RejectReason, StreamQuality, StreamRequest,
    },
    reconnect::Backoff,
    rendezvous::{
        self, DialError, Stage,
        link::{Link, describe},
        seal::SignalKeys,
        signal::SignalConfig,
    },
    transfer::{self, CONFIRM_TIMEOUT, TransferConfig, TransferLimits, Transfers},
    viewer::{AudioSink, ViewerOptions, ViewerParams, ViewerStreamHandle, ViewerTransport},
};
use nexa_wire::signal::normalize_short_id;
use nexa_wire::{
    control::{Caps, Codec, DEFAULT_MAX_STREAMS, Mode, Os, StreamConfig},
    framing::StreamType,
};
use quinn::{Connection, ConnectionError, Endpoint, EndpointConfig, TokioRuntime};
use tokio::{
    runtime::{Handle, Runtime},
    sync::{OnceCell, mpsc as async_mpsc, watch},
};
use zeroize::Zeroizing;

use crate::{
    audio::AudioPlayback,
    cursor::CursorState,
    deps::{CursorDisplay, Deps, KeySource},
    input::{self, InputCmd, InputThreadConfig, LockStats, ViewGeometry},
    presenter::PresenterSlot,
    proto::{
        ClipboardCode, ClipboardNotice, Command, ConnectAuth, ConnectRequest, ConnectStage,
        Connected, Connecting, DisconnectReason, Disconnected, DisplayInfo, DisplaysChangedEvent,
        Event, EventBody, KnownHost, LanDevice, LanDevices, PathKind, Permissions, Ready,
        Reconnecting, SessionCommand, Stats, StreamChanged, StreamClosedEvent, TailnetDevice,
        TailnetDevices, TailscaleState, Transfer, Warning, WarningCode,
    },
};

/// The port NexaDesk hosts listen on by default (the UI's suggestion).
pub const NEXADESK_PORT: u16 = 47800;
const TAILNET_REFRESH: Duration = Duration::from_secs(15);
/// The LAN list is local state, so checking it often costs nothing.
const LAN_REFRESH: Duration = Duration::from_secs(2);
const TAILNET_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
/// Probing every peer of a large tailnet is not worth it.
const TAILNET_MAX_PROBES: usize = 32;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
const INPUT_STREAM_QUEUE: usize = 1024;
const CLOSE_LINGER: Duration = Duration::from_millis(500);
const FRAME_DEADLINE_MIN: Duration = Duration::from_millis(8);

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serializes events onto the callback thread's queue.
/// What mute and unmute last asked for, and the turn the workers applying it take.
#[derive(Default)]
struct AudioSwitch {
    wanted: AtomicBool,
    turn: Mutex<()>,
}

/// Starts or stops the output device without holding `audio` while it does. A session
/// that ended meanwhile (`audio` taken) just drops the new device.
fn apply_audio(
    deps: &dyn Deps,
    audio: &Mutex<Option<AudioPlayback>>,
    enabled: bool,
) -> Result<(), String> {
    if enabled {
        let Some(render) = lock(audio).as_mut().and_then(AudioPlayback::prepare_enable) else {
            return Ok(());
        };
        let output = deps.audio_output(render)?;
        let unused = match lock(audio).as_mut() {
            Some(a) => {
                a.install(output);
                None
            }
            None => Some(output),
        };
        drop(unused);
    } else {
        let stopped = lock(audio).as_mut().and_then(AudioPlayback::disable);
        drop(stopped);
    }
    Ok(())
}

#[derive(Clone)]
pub struct EventTx(Sender<Vec<u8>>);

impl EventTx {
    pub fn new(tx: Sender<Vec<u8>>) -> Self {
        Self(tx)
    }

    pub fn send(&self, tag: u64, body: EventBody) {
        use prost::Message;
        let event = Event {
            tag,
            body: Some(body),
        };
        let _ = self.0.send(event.encode_to_vec());
    }
}

struct Device {
    identity: Arc<DeviceIdentity>,
    store: Mutex<PairingStore>,
    /// Signaling keys, made on first use of an ID (§4.3).
    keys: OnceLock<Arc<SignalKeys>>,
}

impl Device {
    fn signal_keys(&self) -> Arc<SignalKeys> {
        self.keys
            .get_or_init(|| Arc::new(SignalKeys::new(self.identity.clone())))
            .clone()
    }
}

struct LanState {
    generation: u64,
    enabled: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

pub struct Core {
    deps: Arc<dyn Deps>,
    rt: Mutex<Option<Runtime>>,
    handle: Handle,
    events: EventTx,
    device_name: String,
    data_dir: PathBuf,
    /// Where files from hosts are saved (§3.1 stream 4).
    downloads: PathBuf,
    /// Extra roots for a self-hosted signaling server (signal-ca.pem), used if it exists.
    signal_ca: PathBuf,
    device: OnceCell<Arc<Device>>,
    caps: OnceCell<Caps>,
    lan: Mutex<LanState>,
}

impl Core {
    pub fn new(
        deps: Arc<dyn Deps>,
        device_name: String,
        data_dir: PathBuf,
        downloads: PathBuf,
        signal_ca: PathBuf,
        events: EventTx,
        lan_discovery: bool,
    ) -> std::io::Result<Arc<Self>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("net")
            .enable_all()
            .build()?;
        let handle = rt.handle().clone();
        let core = Arc::new(Self {
            deps,
            rt: Mutex::new(Some(rt)),
            handle,
            events,
            device_name,
            data_dir,
            downloads,
            signal_ca,
            device: OnceCell::new(),
            caps: OnceCell::new(),
            lan: Mutex::new(LanState {
                generation: 0,
                enabled: false,
                task: None,
            }),
        });
        // nexa_init must not block on the Keychain or the disk.
        if let Some(tailnet) = core.deps.tailnet() {
            core.handle
                .spawn(report_tailnet(core.events.clone(), tailnet));
        }
        if lan_discovery {
            core.set_lan_discovery(true);
        }
        let c = core.clone();
        core.handle.spawn(async move {
            match c.device().await {
                Ok(_) => c.report_ready().await,
                Err(error) => c.events.send(
                    0,
                    EventBody::Ready(Ready {
                        this_device_key: String::new(),
                        hosts: Vec::new(),
                        error,
                    }),
                ),
            }
        });
        Ok(core)
    }

    /// Starts or stops LAN mDNS discovery (§4.11). Non-blocking; aborting drops the
    /// mDNS browser so its UDP 5353 socket closes immediately.
    pub fn set_lan_discovery(self: &Arc<Self>, enabled: bool) {
        let (old_task, spawn_gen) = {
            let mut st = lock(&self.lan);
            if st.enabled == enabled {
                return;
            }
            st.generation = st.generation.wrapping_add(1);
            st.enabled = enabled;
            let old = st.task.take();
            if enabled {
                let my_gen = st.generation;
                let this = Arc::clone(self);
                let task = self.handle.spawn(async move {
                    let deps = Arc::clone(&this.deps);
                    let browser = tokio::task::spawn_blocking(move || deps.lan())
                        .await
                        .ok()
                        .flatten();
                    let Some(browser) = browser else {
                        return;
                    };
                    let still_active = {
                        let st = lock(&this.lan);
                        st.generation == my_gen && st.enabled
                    };
                    if !still_active {
                        return;
                    }
                    report_lan(this.events.clone(), browser).await;
                });
                st.task = Some(task);
                (old, Some(my_gen))
            } else {
                (old, None)
            }
        };
        let _ = spawn_gen;
        if let Some(task) = old_task {
            task.abort();
        }
    }

    /// Stops the runtime in the background. Never blocks the caller.
    pub fn shut_down(self: &Arc<Self>) {
        self.set_lan_discovery(false);
        if let Some(rt) = lock(&self.rt).take() {
            let _ = std::thread::Builder::new()
                .name("nexa-shutdown".into())
                .spawn(move || {
                    rt.shutdown_timeout(Duration::from_secs(3));
                });
        }
    }

    async fn device(&self) -> Result<Arc<Device>, String> {
        self.device
            .get_or_try_init(|| async {
                let deps = self.deps.clone();
                let dir = self.data_dir.clone();
                tokio::task::spawn_blocking(move || -> Result<Arc<Device>, String> {
                    std::fs::create_dir_all(&dir).map_err(|e| format!("data directory: {e}"))?;
                    let identity = DeviceIdentity::load_or_create(&*deps.key_store())
                        .map_err(|e| format!("device key: {e}"))?;
                    let store =
                        PairingStore::open(dir.join("known_hosts.json"), identity.store_mac_key())
                            .map_err(|e| format!("known hosts: {e}"))?;
                    Ok(Arc::new(Device {
                        identity: Arc::new(identity),
                        store: Mutex::new(store),
                        keys: OnceLock::new(),
                    }))
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .await
            .cloned()
    }

    async fn caps(&self) -> Caps {
        self.caps
            .get_or_init(|| async {
                let deps = self.deps.clone();
                let mut caps = tokio::task::spawn_blocking(move || deps.caps())
                    .await
                    .unwrap_or(Caps {
                        encode: Vec::new(),
                        decode: Vec::new(),
                        rfi: false,
                        ltr: false,
                        max_fps: 0,
                        max_streams: 0,
                    });
                if caps.max_streams == 0 {
                    caps.max_streams = DEFAULT_MAX_STREAMS;
                }
                caps
            })
            .await
            .clone()
    }

    async fn report_ready(&self) {
        let Ok(device) = self.device().await else {
            return;
        };
        let hosts = lock(&device.store)
            .records()
            .iter()
            .map(|r| KnownHost {
                key: r.pubkey.to_hex(),
                name: r.name.clone(),
                last_seen: r.last_seen,
            })
            .collect();
        self.events.send(
            0,
            EventBody::Ready(Ready {
                this_device_key: device.identity.public_key().to_hex(),
                hosts,
                error: String::new(),
            }),
        );
    }

    /// Starts a session. Returns immediately; progress arrives as events.
    pub fn connect(self: &Arc<Self>, request: ConnectRequest) -> Arc<Session> {
        let (input_tx, input_rx) = mpsc::channel();
        let session = Arc::new(Session {
            tag: request.tag,
            core: self.clone(),
            presenter: Arc::new(PresenterSlot::default()),
            view: Arc::new(Mutex::new(ViewGeometry::default())),
            stream_views: Arc::new(Mutex::new(HashMap::new())),
            stream_cursors: Arc::new(Mutex::new(HashMap::new())),
            extra_streams: Mutex::new(HashMap::new()),
            next_stream_gen: AtomicU64::new(0),
            host_max_streams: AtomicU32::new(1),
            focused_stream: AtomicU8::new(0),
            input_tx,
            input_rx: Mutex::new(Some(input_rx)),
            input_started: AtomicBool::new(false),
            input_granted: OnceLock::new(),
            want_active: AtomicBool::new(false),
            command: Mutex::new(None),
            transport: Mutex::new(None),
            primary_handle: Mutex::new(None),
            fallback: Arc::new(Mutex::new(None)),
            clip: Arc::new(Mutex::new(None)),
            close: watch::channel(false).0,
            stream: Mutex::new(StreamRequest {
                mode: request.mode,
                fps: request.fps,
                ..Default::default()
            }),
            cursor: Arc::new(Mutex::new(CursorState::default())),
            audio: Arc::new(Mutex::new(None)),
            audio_switch: Arc::new(AudioSwitch::default()),
            lock_stats: Arc::new(Mutex::new(LockStats::default())),
            transfers: Mutex::new(None),
            match_debounce: Mutex::new(HashMap::new()),
        });
        let s = session.clone();
        let core = self.clone();
        self.handle.spawn(async move {
            let tag = s.tag;
            // A panic in the session must end it, not leave the keyboard captured.
            let task = core
                .handle
                .spawn(run_session(core.clone(), s.clone(), request));
            if task.await.is_err() {
                s.stop_input();
                core.events.send(
                    tag,
                    EventBody::Disconnected(Disconnected {
                        reason: DisconnectReason::Internal as i32,
                        message: "internal error".into(),
                    }),
                );
            }
        });
        session
    }
}

pub enum SessionCtl {
    Stream {
        request: StreamRequest,
        /// Generation token of the secondary stream slot (`0` for primary stream 0).
        generation: u64,
    },
    Control(ControlBody),
    /// A terminal the app opened: its stream, on this connection.
    Terminal(crate::terminal::TermLink),
    /// An agent's look at the host, answered on `reply`.
    Look(
        nexa_session::agent::ObserveRequest,
        mpsc::Sender<crate::agent::Look>,
    ),
    /// An agent's action on a ref, answered on `reply`.
    Act(
        nexa_session::agent::ActRequest,
        mpsc::Sender<Result<(), String>>,
    ),
}

/// Per-stream state for secondary multi-monitor windows (`stream_id >= 1`) sharing one
/// session and QUIC connection.
struct SecondaryStream {
    generation: u64,
    closing: bool,
    presenter: Arc<PresenterSlot>,
    view: Arc<Mutex<ViewGeometry>>,
    request: StreamRequest,
    cursor: Arc<Mutex<CursorState>>,
    handle: Option<ViewerStreamHandle>,
}

/// The handle behind `NexaSession*`. All methods return immediately.
pub struct Session {
    tag: u64,
    core: Arc<Core>,
    presenter: Arc<PresenterSlot>,
    view: Arc<Mutex<ViewGeometry>>,
    /// Per-stream view geometries shared with `InputThread` (`stream_id >= 1`).
    stream_views: Arc<Mutex<HashMap<u8, Arc<Mutex<ViewGeometry>>>>>,
    /// Per-stream cursor states shared with `InputThread` (`stream_id >= 1`).
    stream_cursors: Arc<Mutex<HashMap<u8, Arc<Mutex<CursorState>>>>>,
    extra_streams: Mutex<HashMap<u8, SecondaryStream>>,
    /// Monotonic generation counter preventing stale debounce/close callbacks from
    /// affecting a reused secondary stream slot.
    next_stream_gen: AtomicU64,
    /// Effective concurrent streams allowed by the host (`1` for legacy hosts).
    host_max_streams: AtomicU32,
    /// Which stream window currently has pointer focus (only this window draws remote cursor).
    focused_stream: AtomicU8,
    /// Always the same channel, so a capture created before the input thread starts
    /// (on the main thread, in `attach_view`) reaches it too.
    input_tx: Sender<InputCmd>,
    input_rx: Mutex<Option<mpsc::Receiver<InputCmd>>>,
    input_started: AtomicBool,
    input_granted: OnceLock<bool>,
    want_active: AtomicBool,
    command: Mutex<Option<async_mpsc::UnboundedSender<SessionCtl>>>,
    transport: Mutex<Option<Arc<ViewerTransport>>>,
    primary_handle: Mutex<Option<ViewerStreamHandle>>,
    fallback: Arc<Mutex<Option<Box<dyn KeySource>>>>,
    clip: Arc<Mutex<Option<ClipHandle>>>,
    close: watch::Sender<bool>,
    /// What the viewer last asked of the host for stream 0 (§6.7).
    stream: Mutex<StreamRequest>,
    /// The host's cursor over stream 0 (§6.9).
    cursor: Arc<Mutex<CursorState>>,
    /// Only in sessions granted the audio permission.
    audio: Arc<Mutex<Option<AudioPlayback>>>,
    /// Mute and unmute, applied in turn off the caller's thread: see `set_audio`.
    audio_switch: Arc<AudioSwitch>,
    lock_stats: Arc<Mutex<LockStats>>,
    /// Only while connected, and only if the host granted `file`.
    transfers: Mutex<Option<Transfers>>,
    /// Per-stream 600 ms debounce timers for `match_display` window resizes (Phase 3).
    match_debounce: Mutex<HashMap<u8, tokio::task::AbortHandle>>,
}

const MATCH_DISPLAY_DEBOUNCE: Duration = Duration::from_millis(600);

fn scale_to_x100(scale: f32) -> u32 {
    if scale.is_finite() && scale > 0.1 {
        (scale * 100.0).round().clamp(50.0, 400.0) as u32
    } else {
        100
    }
}

impl Session {
    /// Sends the file at `path` to the host. Its transfer id: progress and the
    /// outcome arrive as `Transfer` events. Only with the `file` permission.
    pub(crate) fn send_file(&self, path: PathBuf) -> Result<u64, &'static str> {
        let transfers = lock(&self.transfers)
            .clone()
            .ok_or("the host did not allow file transfer")?;
        let _runtime = self.core.handle.enter();
        Ok(transfers.send_file(path))
    }

    /// Asks the host for the file at `path` there, saved into the downloads
    /// folder. Its transfer id, as for [`send_file`](Self::send_file). The host
    /// hands files out only to a session that also has the command line.
    pub(crate) fn request_file(&self, path: String) -> Result<u64, &'static str> {
        let transfers = lock(&self.transfers)
            .clone()
            .ok_or("the host did not allow file transfer")?;
        let _runtime = self.core.handle.enter();
        Ok(transfers.request_file(path))
    }

    /// Stops a transfer, either way; false if there is no such one.
    pub(crate) fn cancel_transfer(&self, id: u64) -> bool {
        lock(&self.transfers).as_ref().is_some_and(|t| t.cancel(id))
    }

    /// What game mode's pointer lock did in this session (engaged, released).
    pub fn lock_stats(&self) -> LockStats {
        *lock(&self.lock_stats)
    }

    /// Whether system audio is playing (unmuted, with the permission).
    pub fn audio_playing(&self) -> bool {
        lock(&self.audio).as_ref().is_some_and(|a| a.enabled())
    }

    fn update_view(&self, f: impl FnOnce(&mut ViewGeometry)) {
        let view = {
            let mut view = lock(&self.view);
            f(&mut view);
            *view
        };
        lock(&self.cursor).set_view(view);
    }

    fn cancel_match_debounce(&self, stream_id: u8) {
        if let Some(handle) = lock(&self.match_debounce).remove(&stream_id) {
            handle.abort();
        }
    }

    fn schedule_match_display_resize(&self, stream_id: u8, w: u32, h: u32, scale_x100: u32) {
        let (request, expected_gen) = if stream_id == 0 {
            let mut r = lock(&self.stream);
            r.window_w = w;
            r.window_h = h;
            r.scale_x100 = scale_x100;
            r.stream_id = 0;
            r.close_stream = false;
            (r.clone(), 0u64)
        } else {
            let mut extras = lock(&self.extra_streams);
            let Some(slot) = extras.get_mut(&stream_id).filter(|s| !s.closing) else {
                return;
            };
            slot.request.window_w = w;
            slot.request.window_h = h;
            slot.request.scale_x100 = scale_x100;
            slot.request.stream_id = u32::from(stream_id);
            slot.request.close_stream = false;
            (slot.request.clone(), slot.generation)
        };
        let Some(ctl) = lock(&self.command).clone() else {
            return;
        };
        let mut timers = lock(&self.match_debounce);
        if let Some(prev) = timers.remove(&stream_id) {
            prev.abort();
        }
        let task = self.core.handle.spawn(async move {
            tokio::time::sleep(MATCH_DISPLAY_DEBOUNCE).await;
            let _ = ctl.send(SessionCtl::Stream {
                request,
                generation: expected_gen,
            });
        });
        timers.insert(stream_id, task.abort_handle());
    }

    fn send_stream_request(&self, f: impl FnOnce(&mut StreamRequest)) {
        self.send_stream_request_for(0, f);
    }

    fn send_stream_request_for(&self, stream_id: u8, f: impl FnOnce(&mut StreamRequest)) {
        let host_max = self.host_max_streams.load(Relaxed);
        if stream_id != 0 && host_max <= 1 {
            return;
        }
        // Any superseding display, mode, quality, or resolution change cancels a stale
        // debounced resize so an older snapshot can never revert the change or reopen a slot.
        self.cancel_match_debounce(stream_id);
        let (request, generation) = if stream_id == 0 {
            let mut r = lock(&self.stream);
            f(&mut r);
            r.stream_id = 0;
            r.close_stream = false;
            (r.clone(), 0u64)
        } else {
            let mut extras = lock(&self.extra_streams);
            let Some(slot) = extras.get_mut(&stream_id).filter(|s| !s.closing) else {
                return;
            };
            f(&mut slot.request);
            slot.request.stream_id = u32::from(stream_id);
            slot.request.close_stream = false;
            (slot.request.clone(), slot.generation)
        };
        if let Some(ctl) = lock(&self.command).as_ref() {
            let _ = ctl.send(SessionCtl::Stream {
                request,
                generation,
            });
        }
    }

    /// Maximum concurrent streams supported by the connected host (`1` for legacy hosts).
    pub fn host_max_streams(&self) -> u32 {
        self.host_max_streams.load(Relaxed)
    }

    /// Marks which stream window holds pointer focus so only one viewer window renders the
    /// tracked remote cursor at a time (preventing dual-cursor artifacts across windows).
    pub fn set_focused_stream(&self, stream_id: u8) {
        let prev = self.focused_stream.swap(stream_id, Relaxed);
        if prev == stream_id {
            return;
        }
        let has_extras = !lock(&self.extra_streams).is_empty();
        if !has_extras {
            lock(&self.cursor).set_unfocused(false);
            return;
        }
        lock(&self.cursor).set_unfocused(stream_id != 0);
        let extras = lock(&self.extra_streams);
        for (&sid, slot) in extras.iter() {
            lock(&slot.cursor).set_unfocused(sid != stream_id);
        }
    }

    /// Opens an additional display stream (`stream_id` in `1..host_max_streams`) on this
    /// session for multi-monitor viewing in a secondary window.
    pub fn open_stream(
        &self,
        display: u32,
        display_uid: u64,
        window_w: u32,
        window_h: u32,
    ) -> Result<u8, &'static str> {
        let host_max = self.host_max_streams.load(Relaxed);
        if host_max <= 1 {
            return Err("the host does not support multiple simultaneous streams");
        }
        let Some(ctl) = lock(&self.command).clone() else {
            return Err("session is not connected");
        };
        let base_req = lock(&self.stream).clone();
        let mut extras = lock(&self.extra_streams);
        // Slots remain in `extras` while `closing == true` until host `StreamClosed`
        // and decoder teardown complete, so an ID is never reused mid-teardown.
        let Some(stream_id) = (1..host_max.min(255) as u8).find(|id| !extras.contains_key(id))
        else {
            return Err("maximum concurrent streams reached");
        };
        let generation = self.next_stream_gen.fetch_add(1, Relaxed) + 1;
        let req = StreamRequest {
            mode: base_req.mode,
            fps: base_req.fps,
            display,
            quality: base_req.quality,
            lines: base_req.lines,
            window_w,
            window_h,
            stream_id: u32::from(stream_id),
            close_stream: false,
            scale_x100: base_req.scale_x100,
            match_display: false,
            display_uid,
        };
        let view = Arc::new(Mutex::new(ViewGeometry {
            display,
            ..Default::default()
        }));
        let mut cursor_state = CursorState::default();
        cursor_state.seed_from(&lock(&self.cursor));
        cursor_state.set_stream_id_override(Some(u32::from(stream_id)));
        cursor_state.set_unfocused(true);
        let cursor_arc = Arc::new(Mutex::new(cursor_state));
        let slot = SecondaryStream {
            generation,
            closing: false,
            presenter: Arc::new(PresenterSlot::default()),
            view: view.clone(),
            request: req.clone(),
            cursor: cursor_arc.clone(),
            handle: None,
        };
        extras.insert(stream_id, slot);
        lock(&self.stream_views).insert(stream_id, view);
        lock(&self.stream_cursors).insert(stream_id, cursor_arc);
        drop(extras);
        if ctl
            .send(SessionCtl::Stream {
                request: req,
                generation,
            })
            .is_err()
        {
            // Connection command channel already closed: roll back slot allocation so no
            // ghost secondary stream remains registered while disconnected.
            lock(&self.extra_streams).remove(&stream_id);
            lock(&self.stream_views).remove(&stream_id);
            lock(&self.stream_cursors).remove(&stream_id);
            return Err("session is disconnected".into());
        }
        Ok(stream_id)
    }

    /// Closes a secondary stream (`stream_id >= 1`) without ending the session.
    pub fn close_stream(&self, stream_id: u8) {
        if stream_id == 0 || self.host_max_streams.load(Relaxed) <= 1 {
            return;
        }
        self.cancel_match_debounce(stream_id);
        lock(&self.stream_views).remove(&stream_id);
        lock(&self.stream_cursors).remove(&stream_id);
        let (close_gen, has_active_extras) = {
            let mut extras = lock(&self.extra_streams);
            let mut gen_opt = None;
            if let Some(slot) = extras.get_mut(&stream_id) {
                if slot.closing {
                    return;
                }
                slot.closing = true;
                slot.presenter.detach();
                if let Some(mut disp) = lock(&slot.cursor).detach() {
                    disp.reset();
                }
                slot.handle = None;
                gen_opt = Some(slot.generation);
            }
            (gen_opt, extras.values().any(|s| !s.closing))
        };
        let Some(close_gen) = close_gen else {
            return;
        };
        if self.focused_stream.load(Relaxed) == stream_id {
            self.set_focused_stream(0);
        } else if !has_active_extras {
            lock(&self.cursor).set_unfocused(false);
        }
        if let Some(ctl) = lock(&self.command).as_ref() {
            if ctl
                .send(SessionCtl::Stream {
                    request: StreamRequest {
                        stream_id: u32::from(stream_id),
                        close_stream: true,
                        ..Default::default()
                    },
                    generation: close_gen,
                })
                .is_err()
            {
                lock(&self.extra_streams).remove(&stream_id);
            }
        } else {
            // Not connected: no host ACK will arrive, so release the closing slot now.
            lock(&self.extra_streams).remove(&stream_id);
        }
    }

    /// Asks the connection for a terminal stream (the page is ready for it).
    /// An AI agent's session (docs/MCP.md §13): marks that its input so far went
    /// through, in order with keys and text, so a look can wait for it.
    pub fn mark(&self, id: u64) {
        self.to_input(InputCmd::Mark(id));
    }

    /// An AI agent's session: asks the host for a look and waits up to `timeout`.
    pub fn observe(
        &self,
        request: nexa_session::agent::ObserveRequest,
        timeout: Duration,
    ) -> crate::agent::Look {
        let (tx, rx) = mpsc::channel();
        let ctl = lock(&self.command)
            .clone()
            .ok_or_else(|| "not connected".to_owned())?;
        ctl.send(SessionCtl::Look(request, tx))
            .map_err(|_| "the session has ended".to_owned())?;
        rx.recv_timeout(timeout)
            .map_err(|_| "the host did not answer in time".to_owned())?
    }

    /// An AI agent's session: asks the host to act on a ref without the pointer, and
    /// waits up to `timeout` for it to be done.
    pub fn act(
        &self,
        request: nexa_session::agent::ActRequest,
        timeout: Duration,
    ) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        let ctl = lock(&self.command)
            .clone()
            .ok_or_else(|| "not connected".to_owned())?;
        ctl.send(SessionCtl::Act(request, tx))
            .map_err(|_| "the session has ended".to_owned())?;
        rx.recv_timeout(timeout)
            .map_err(|_| "the host did not answer in time".to_owned())?
    }

    pub fn open_terminal(&self, link: crate::terminal::TermLink) {
        if let Some(ctl) = lock(&self.command).as_ref() {
            let _ = ctl.send(SessionCtl::Terminal(link));
        }
    }

    /// Mutes or unmutes system audio, locally first and then at the host.
    ///
    /// Returns at once: starting or stopping the output device can take a while (a
    /// Bluetooth or AirPlay output), and this is called on the UI thread. The work runs
    /// on a worker, without the lock the stats read; requests apply in turn, the last
    /// one winning.
    fn set_audio(&self, enabled: bool) -> Result<(), &'static str> {
        if lock(&self.audio).is_none() {
            return Err("the host did not share its audio");
        }
        self.audio_switch.wanted.store(enabled, Relaxed);
        let (switch, audio, core, tag) = (
            self.audio_switch.clone(),
            self.audio.clone(),
            self.core.clone(),
            self.tag,
        );
        let ctl = lock(&self.command).clone();
        self.core.handle.spawn_blocking(move || {
            let _turn = lock(&switch.turn);
            let enabled = switch.wanted.load(Relaxed);
            if apply_audio(&*core.deps, &audio, enabled).is_err() {
                core.events.send(
                    tag,
                    EventBody::Warning(Warning::new(
                        WarningCode::AudioOutput,
                        "this Mac's audio output could not start",
                        "",
                    )),
                );
                return;
            }
            if let Some(ctl) = ctl {
                let _ = ctl.send(SessionCtl::Control(ControlBody::Audio(AudioControl {
                    enabled,
                })));
            }
        });
        Ok(())
    }
    pub fn tag(&self) -> u64 {
        self.tag
    }

    fn stop_input(&self) {
        let _ = self.input_tx.send(InputCmd::Stop);
    }

    fn to_input(&self, cmd: InputCmd) {
        if self.input_started.load(SeqCst) {
            let _ = self.input_tx.send(cmd);
        }
    }

    /// Ends the session. The view stops being drawn before this returns.
    pub fn close(&self) {
        self.presenter.detach();
        // The view's cursor too: the UI closes before it detaches the view, and a detach
        // after close never reaches here, which kept the view and its tracking area.
        // The ordinary cursor comes back first, as when the session ends by itself.
        let display: Option<Box<dyn CursorDisplay>> = lock(&self.cursor).detach();
        if let Some(mut display) = display {
            display.reset();
        }
        let extras = std::mem::take(&mut *lock(&self.extra_streams));
        lock(&self.stream_views).clear();
        for (_, slot) in extras {
            slot.presenter.detach();
            if let Some(mut d) = lock(&slot.cursor).detach() {
                d.reset();
            }
        }
        self.stop_input();
        for (_, h) in std::mem::take(&mut *lock(&self.match_debounce)) {
            h.abort();
        }
        let _ = self.close.send(true);
    }

    fn repaint_stream(&self, stream_id: u8) {
        if stream_id == 0 {
            if let Some(h) = lock(&self.primary_handle).as_ref() {
                h.repaint();
            }
        } else if let Some(h) = lock(&self.extra_streams)
            .get(&stream_id)
            .and_then(|s| s.handle.clone())
        {
            h.repaint();
        }
    }

    /// # Safety
    /// See [`Deps::attach_view`].
    pub unsafe fn attach_view(
        &self,
        handle: *mut std::ffi::c_void,
        kind: u32,
        w: u32,
        h: u32,
        scale: f32,
    ) -> Result<(), String> {
        // SAFETY: forwarded from the caller.
        unsafe { self.attach_stream_view(0, handle, kind, w, h, scale) }
    }

    /// Attaches a native view to stream slot `stream_id` (`0` = primary window, `1..` = secondary).
    ///
    /// # Safety
    /// See [`Deps::attach_view`].
    pub unsafe fn attach_stream_view(
        &self,
        stream_id: u8,
        handle: *mut std::ffi::c_void,
        kind: u32,
        w: u32,
        h: u32,
        scale: f32,
    ) -> Result<(), String> {
        if stream_id == 0 {
            // SAFETY: forwarded from the caller.
            let presenter = unsafe {
                self.core
                    .deps
                    .attach_view(handle, kind, w, h, scale, self.presenter.current_mode())
            }
            .inspect_err(|e| nexa_media::diag!("view could not be attached: {e}"))?;
            self.presenter.attach(presenter);
            // SAFETY: forwarded from the caller, like the presenter's.
            let display = unsafe { self.core.deps.cursor_display(handle, kind) };
            lock(&self.cursor).attach(display);
            self.update_view(|view| {
                view.view_w = w;
                view.view_h = h;
                view.scale = scale;
            });
            let should_send_size = {
                let r = lock(&self.stream);
                let sx = scale_to_x100(scale);
                w > 0
                    && h > 0
                    && (window_changed((r.window_w, r.window_h), (w, h))
                        || (r.match_display && r.scale_x100 != sx))
            };
            if should_send_size {
                self.send_stream_request(|r| {
                    r.window_w = w;
                    r.window_h = h;
                    r.scale_x100 = scale_to_x100(scale);
                });
            }
            if self.input_granted.get().copied().unwrap_or(true) {
                let mut slot = lock(&self.fallback);
                if slot.is_none() {
                    *slot = self.core.deps.fallback_key_source(self.input_tx.clone());
                }
            }
            self.repaint_stream(0);
            return Ok(());
        }

        let (presenter_slot, view_arc, cursor_arc) = {
            let extras = lock(&self.extra_streams);
            let slot = extras
                .get(&stream_id)
                .filter(|s| !s.closing)
                .ok_or_else(|| format!("unknown stream {stream_id}"))?;
            (slot.presenter.clone(), slot.view.clone(), slot.cursor.clone())
        };
        // SAFETY: forwarded from the caller.
        let presenter = unsafe {
            self.core
                .deps
                .attach_view(handle, kind, w, h, scale, presenter_slot.current_mode())
        }
        .inspect_err(|e| nexa_media::diag!("stream {stream_id} view could not be attached: {e}"))?;
        presenter_slot.attach(presenter);
        // SAFETY: forwarded from the caller.
        let display = unsafe { self.core.deps.cursor_display(handle, kind) };
        lock(&cursor_arc).attach(display);
        let updated = {
            let mut view = lock(&view_arc);
            view.view_w = w;
            view.view_h = h;
            view.scale = scale;
            *view
        };
        lock(&cursor_arc).set_view(updated);
        self.repaint_stream(stream_id);
        if w > 0 && h > 0 {
            let scale_x100 = scale_to_x100(scale);
            self.send_stream_request_for(stream_id, |r| {
                r.window_w = w;
                r.window_h = h;
                r.scale_x100 = scale_x100;
            });
        }
        Ok(())
    }

    /// Where the picture sits in the view, as pointer commands are mapped.
    pub fn view(&self) -> ViewGeometry {
        *lock(&self.view)
    }

    pub fn resize_view(&self, w: u32, h: u32, scale: f32) {
        self.resize_stream_view(0, w, h, scale);
    }

    pub fn resize_stream_view(&self, stream_id: u8, w: u32, h: u32, scale: f32) {
        let scale_x100 = scale_to_x100(scale);
        if stream_id == 0 {
            self.presenter.resize(w, h, scale);
            self.update_view(|view| {
                view.view_w = w;
                view.view_h = h;
                view.scale = scale;
            });
            self.repaint_stream(0);
            let (sent_w, sent_h, sent_scale, match_disp) = {
                let r = lock(&self.stream);
                (r.window_w, r.window_h, r.scale_x100, r.match_display)
            };
            if w > 0
                && h > 0
                && (window_changed((sent_w, sent_h), (w, h)) || (match_disp && sent_scale != scale_x100))
            {
                if match_disp {
                    self.schedule_match_display_resize(0, w, h, scale_x100);
                } else {
                    self.send_stream_request(|r| {
                        r.window_w = w;
                        r.window_h = h;
                        r.scale_x100 = scale_x100;
                    });
                }
            }
            return;
        }
        let info = {
            let extras = lock(&self.extra_streams);
            extras.get(&stream_id).map(|s| {
                (
                    s.presenter.clone(),
                    s.view.clone(),
                    s.cursor.clone(),
                    (
                        s.request.window_w,
                        s.request.window_h,
                        s.request.scale_x100,
                        s.request.match_display,
                    ),
                )
            })
        };
        if let Some((presenter, view_arc, cursor_arc, (sent_w, sent_h, sent_scale, match_disp))) = info {
            presenter.resize(w, h, scale);
            let updated = {
                let mut view = lock(&view_arc);
                view.view_w = w;
                view.view_h = h;
                view.scale = scale;
                *view
            };
            lock(&cursor_arc).set_view(updated);
            self.repaint_stream(stream_id);
            if w > 0
                && h > 0
                && (window_changed((sent_w, sent_h), (w, h)) || (match_disp && sent_scale != scale_x100))
            {
                if match_disp {
                    self.schedule_match_display_resize(stream_id, w, h, scale_x100);
                } else {
                    self.send_stream_request_for(stream_id, |r| {
                        r.window_w = w;
                        r.window_h = h;
                        r.scale_x100 = scale_x100;
                    });
                }
            }
        }
    }

    pub fn detach_view(&self) {
        self.detach_stream_view(0);
    }

    pub fn detach_stream_view(&self, stream_id: u8) {
        if stream_id == 0 {
            self.presenter.detach();
            let display: Option<Box<dyn CursorDisplay>> = lock(&self.cursor).detach();
            drop(display);
            self.update_view(|view| {
                view.view_w = 0;
                view.view_h = 0;
            });
            return;
        }
        let info = {
            let extras = lock(&self.extra_streams);
            extras
                .get(&stream_id)
                .map(|s| (s.presenter.clone(), s.view.clone(), s.cursor.clone()))
        };
        if let Some((presenter, view_arc, cursor_arc)) = info {
            presenter.detach();
            let display: Option<Box<dyn CursorDisplay>> = lock(&cursor_arc).detach();
            drop(display);
            let updated = {
                let mut view = lock(&view_arc);
                view.view_w = 0;
                view.view_h = 0;
                *view
            };
            lock(&cursor_arc).set_view(updated);
        }
    }

    /// `Err` if the host refused input for this session.
    pub fn set_input_active(&self, active: bool) -> Result<(), &'static str> {
        if active && self.input_granted.get() == Some(&false) {
            return Err("the host did not grant input");
        }
        // SeqCst with `start_input`: either it sees this, or this sees it started.
        self.want_active.store(active, SeqCst);
        self.to_input(InputCmd::SetActive(active));
        Ok(())
    }

    pub fn command(&self, command: SessionCommand) -> Result<(), &'static str> {
        let Some(command) = command.cmd else {
            return Err("empty command");
        };
        let cmd = match command {
            Command::Move(m) => {
                let sid = m.stream_id.min(255) as u8;
                self.set_focused_stream(sid);
                if sid == 0 {
                    InputCmd::Move(m.x, m.y)
                } else {
                    InputCmd::MoveOn(sid, m.x, m.y)
                }
            }
            Command::Button(b) => {
                let sid = b.stream_id.min(255) as u8;
                self.set_focused_stream(sid);
                if sid == 0 {
                    InputCmd::Button(b.button, b.down)
                } else {
                    InputCmd::ButtonOn(sid, b.button, b.down)
                }
            }
            Command::Wheel(w) => InputCmd::Wheel(w.dx, w.dy),
            Command::Text(t) => InputCmd::Text(t.utf8),
            Command::System(s) => InputCmd::System(
                nexa_session::proto::SystemAction::try_from(s.action)
                    .map_err(|_| "unknown system action")?,
            ),
            Command::Key(k) => {
                let usage = u16::try_from(k.usage).map_err(|_| "key usage out of range")?;
                let key = PhysKey {
                    hid: Hid::key(usage),
                    down: k.down,
                    repeat: false,
                };
                if k.exact {
                    InputCmd::ExactKey(key)
                } else {
                    InputCmd::Key(key)
                }
            }
            Command::Mode(m) => {
                let sid = m.stream_id.min(255) as u8;
                self.send_stream_request_for(sid, |r| {
                    r.mode = m.mode;
                    r.fps = m.fps;
                });
                return Ok(());
            }
            Command::Quality(q) => {
                let quality =
                    StreamQuality::try_from(q.quality as i32).map_err(|_| "unknown quality")?;
                let sid = q.stream_id.min(255) as u8;
                self.send_stream_request_for(sid, |r| r.quality = quality as i32);
                return Ok(());
            }
            Command::Resolution(res) => {
                let sid = res.stream_id.min(255) as u8;
                self.send_stream_request_for(sid, |r| r.lines = res.lines);
                return Ok(());
            }
            Command::MatchDisplay(md) => {
                let sid = md.stream_id.min(255) as u8;
                self.cancel_match_debounce(sid);
                let (vw, vh, scale_x100) = if sid == 0 {
                    let v = *lock(&self.view);
                    (v.view_w, v.view_h, scale_to_x100(v.scale))
                } else {
                    lock(&self.extra_streams)
                        .get(&sid)
                        .map(|s| {
                            let v = *lock(&s.view);
                            (v.view_w, v.view_h, scale_to_x100(v.scale))
                        })
                        .unwrap_or((0, 0, 100))
                };
                self.send_stream_request_for(sid, |r| {
                    r.match_display = md.enabled;
                    if vw > 0 && vh > 0 {
                        r.window_w = vw;
                        r.window_h = vh;
                    }
                    r.scale_x100 = scale_x100;
                });
                return Ok(());
            }
            Command::Display(d) => {
                let sid = d.stream_id.min(255) as u8;
                self.send_stream_request_for(sid, |r| {
                    r.display = d.display;
                    r.display_uid = d.display_uid;
                });
                return Ok(());
            }
            Command::Audio(a) => return self.set_audio(a.enabled),
            Command::SendFiles(f) => {
                const MAX_FILES: usize = 100;
                let transfers = lock(&self.transfers)
                    .clone()
                    .ok_or("the host did not allow file transfer")?;
                if f.paths.is_empty() || f.paths.len() > MAX_FILES {
                    return Err("send between 1 and 100 files at a time");
                }
                let _runtime = self.core.handle.enter();
                for p in f.paths {
                    transfers.send_file(PathBuf::from(p));
                }
                return Ok(());
            }
            Command::CancelTransfer(c) => {
                if let Some(t) = lock(&self.transfers).as_ref() {
                    t.cancel(c.id);
                }
                return Ok(());
            }
            Command::AnswerTransfer(a) => {
                let answered = lock(&self.transfers)
                    .as_ref()
                    .is_some_and(|t| t.answer(a.id, a.accept));
                return if answered {
                    Ok(())
                } else {
                    Err("no such transfer is waiting for an answer")
                };
            }
            Command::Clipboard(p) => {
                if let Some(clip) = lock(&self.clip).as_ref() {
                    clip.set_policy(ClipPolicy {
                        outbound: p.outbound,
                        inbound: p.inbound,
                        sync_sensitive: false,
                    });
                }
                return Ok(());
            }
        };
        self.to_input(cmd);
        Ok(())
    }
}

fn reason_of_rejection(reason: RejectReason) -> DisconnectReason {
    match reason {
        RejectReason::VersionMismatch => DisconnectReason::VersionMismatch,
        RejectReason::AuthFailed => DisconnectReason::AuthFailed,
        RejectReason::RateLimited => DisconnectReason::RateLimited,
        RejectReason::NotPaired => DisconnectReason::NotPaired,
        RejectReason::ConsentDenied => DisconnectReason::ConsentDenied,
        RejectReason::NoCommonCodec => DisconnectReason::NoCommonCodec,
        RejectReason::Timeout => DisconnectReason::TimedOut,
        RejectReason::MethodUnavailable => DisconnectReason::AuthFailed,
        RejectReason::Internal | RejectReason::Unspecified => DisconnectReason::Internal,
    }
}

fn reason_of_close(reason: CloseReason) -> DisconnectReason {
    match reason {
        CloseReason::HostEnded | CloseReason::Shutdown => DisconnectReason::HostEnded,
        CloseReason::Replaced => DisconnectReason::Replaced,
        CloseReason::PipelineFailed => DisconnectReason::PipelineFailed,
        CloseReason::ViewerEnded => DisconnectReason::ClosedLocally,
        CloseReason::Unspecified => DisconnectReason::Unspecified,
    }
}

/// A TLS failure on a connection that pinned the host means it is not who it was.
fn is_tls_failure(e: &ConnectionError) -> bool {
    let ConnectionError::TransportError(t) = e else {
        return false;
    };
    (0x100..0x200).contains(&u64::from(t.code))
}

fn ended(tag: u64, core: &Core, reason: DisconnectReason, message: impl Into<String>) {
    let message = message.into();
    nexa_media::diag!("session {tag} ended: {reason:?}: {message}");
    core.events.send(
        tag,
        EventBody::Disconnected(Disconnected {
            reason: reason as i32,
            message,
        }),
    );
}

fn perms_message(p: &nexa_wire::control::Permissions) -> Permissions {
    Permissions {
        view: p.view,
        input: p.input,
        clipboard: p.clipboard,
        file: p.file,
        audio: p.audio,
        terminal: p.terminal,
    }
}

async fn control_writer(mut send: FramedSend, mut rx: async_mpsc::UnboundedReceiver<ControlBody>) {
    while let Some(body) = rx.recv().await {
        if send.send(&ControlMsg::from(body)).await.is_err() {
            return;
        }
    }
    send.finish_and_flush(FLUSH_TIMEOUT).await;
}

async fn input_stream_writer(mut send: FramedSend, mut rx: async_mpsc::Receiver<InputMsg>) {
    while let Some(msg) = rx.recv().await {
        if send.send(&msg).await.is_err() {
            return;
        }
    }
}

fn frame_deadline(mode: Mode, fps: u32) -> Duration {
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let deadline = if mode == Mode::Game {
        interval.mul_f64(1.5)
    } else {
        interval * 3
    };
    deadline.max(FRAME_DEADLINE_MIN)
}

fn parse_auth(auth: ConnectAuth) -> Result<(ViewerAuth, Option<DevicePublicKey>), String> {
    match auth {
        ConnectAuth::KnownHost(hex) => {
            let key = DevicePublicKey::from_hex(&hex).map_err(|_| "bad host key".to_owned())?;
            Ok((ViewerAuth::Known, Some(key)))
        }
        ConnectAuth::Code(code) => Ok((ViewerAuth::Code(Zeroizing::new(code)), None)),
        ConnectAuth::Password(p) => Ok((ViewerAuth::Password(Zeroizing::new(p)), None)),
        ConnectAuth::Request(_) => Ok((ViewerAuth::Request, None)),
    }
}

/// A local address for reaching `addr`: never wider than it needs to be.
fn local_address_for(addr: SocketAddr) -> SocketAddr {
    let ip = match (addr.is_ipv4(), addr.ip().is_loopback()) {
        (true, true) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        (true, false) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        (false, true) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        (false, false) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    SocketAddr::new(ip, 0)
}

async fn connect_quic(
    address: &str,
    config: quinn::ClientConfig,
) -> Result<(Endpoint, Connection), (DisconnectReason, String)> {
    let addr = tokio::net::lookup_host(address)
        .await
        .map_err(|e| {
            (
                DisconnectReason::Network,
                format!("cannot resolve {address}: {e}"),
            )
        })?
        .next()
        .ok_or_else(|| {
            (
                DisconnectReason::Network,
                format!("no address for {address}"),
            )
        })?;
    let socket = bind_media_socket(local_address_for(addr))
        .map_err(|e| (DisconnectReason::Network, e.to_string()))?;
    let endpoint = Endpoint::new(
        EndpointConfig::default(),
        None,
        socket,
        Arc::new(TokioRuntime),
    )
    .map_err(|e| (DisconnectReason::Network, e.to_string()))?;
    let connecting = endpoint
        .connect_with(config, addr, SERVER_NAME)
        .map_err(|e| (DisconnectReason::Network, e.to_string()))?;
    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            let reason = if is_tls_failure(&e) {
                DisconnectReason::PinMismatch
            } else {
                DisconnectReason::Network
            };
            return Err((reason, e.to_string()));
        }
        Err(_) => {
            return Err((
                DisconnectReason::TimedOut,
                "connection timed out".to_owned(),
            ));
        }
    };
    Ok((endpoint, conn))
}

struct Accepted {
    endpoint: Endpoint,
    conn: Connection,
    accepted: ViewerAccepted,
    /// Present for connections by ID: the path layer under QUIC.
    link: Option<Arc<Link>>,
    _trickle: Option<TrickleGuard>,
}

/// Stops the rendezvous' trickle pump with the session.
struct TrickleGuard(tokio::task::JoinHandle<()>);

impl Drop for TrickleGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// §4.4 QuicHandshake: 3 s per path, then the next validated one.
const QUIC_PATH_TIMEOUT: Duration = Duration::from_secs(3);
const QUIC_PATH_TRIES: u32 = 3;

fn reason_of_dial(e: &DialError) -> DisconnectReason {
    match e {
        DialError::Offline => DisconnectReason::Offline,
        DialError::RateLimited => DisconnectReason::RateLimited,
        DialError::WrongDevice => DisconnectReason::PinMismatch,
        DialError::NoPath | DialError::NoAnswer => DisconnectReason::NoPath,
        DialError::BadPeer(_) => DisconnectReason::AuthFailed,
        DialError::Signal(_) | DialError::Refused(_) => DisconnectReason::SignalServer,
        DialError::Io(_) => DisconnectReason::Network,
    }
}

/// Rendezvous through the signaling server, then QUIC over the validated path.
async fn connect_by_id(
    core: &Arc<Core>,
    session: &Arc<Session>,
    device: &Device,
    request: &ConnectRequest,
    short_id: &str,
    pinned: Option<DevicePublicKey>,
    config: quinn::ClientConfig,
) -> Result<(Endpoint, Connection, Arc<Link>, TrickleGuard), (DisconnectReason, String)> {
    if request.signal_server.trim().is_empty() {
        return Err((
            DisconnectReason::InvalidRequest,
            "no signaling server is set, so a device ID cannot be used".to_owned(),
        ));
    }
    let mut server = SignalConfig::new(request.signal_server.trim().to_owned())
        .with_access_secret(&request.signal_secret);
    let ca = &core.signal_ca;
    if ca.exists() {
        server = server
            .with_ca_file(ca)
            .map_err(|e| (DisconnectReason::InvalidRequest, e))?;
    }
    let keys = device.signal_keys();
    let tag = session.tag;
    let events = core.events.clone();
    let progress = move |stage: Stage| {
        let stage = match stage {
            Stage::Resolving => ConnectStage::Resolving,
            Stage::Gathering => ConnectStage::Gathering,
            Stage::Checking => ConnectStage::Checking,
        };
        events.send(
            tag,
            EventBody::Connecting(Connecting {
                stage: stage as i32,
            }),
        );
    };
    let mut close = session.close.subscribe();
    let dialed = tokio::select! {
        d = rendezvous::dial(&server, &keys, short_id, pinned, core.deps.link_options(), &progress) => d,
        _ = close.wait_for(|c| *c) => {
            return Err((DisconnectReason::ClosedLocally, "closed by the application".to_owned()));
        }
    };
    let dialed = dialed.map_err(|e| (reason_of_dial(&e), e.to_string()))?;
    core.events.send(
        tag,
        EventBody::Connecting(Connecting {
            stage: ConnectStage::Quic as i32,
        }),
    );
    let endpoint = dialed.link.endpoint.clone();
    let connecting = endpoint
        .connect_with(config, VIRTUAL_PEER, SERVER_NAME)
        .map_err(|e| (DisconnectReason::Network, e.to_string()))?;
    tokio::pin!(connecting);
    let mut tries = 0;
    let conn = loop {
        tokio::select! {
            r = &mut connecting => match r {
                Ok(c) => break c,
                Err(e) => {
                    let reason = if is_tls_failure(&e) {
                        DisconnectReason::PinMismatch
                    } else {
                        DisconnectReason::Network
                    };
                    return Err((reason, e.to_string()));
                }
            },
            _ = tokio::time::sleep(QUIC_PATH_TIMEOUT) => {
                tries += 1;
                if tries >= QUIC_PATH_TRIES {
                    return Err((DisconnectReason::TimedOut, "connection timed out".to_owned()));
                }
                dialed.link.rotate();
            }
            _ = close.wait_for(|c| *c) => {
                return Err((DisconnectReason::ClosedLocally, "closed by the application".to_owned()));
            }
        }
    };
    // The QUIC peer must be the device the rendezvous was sealed with.
    if peer_public_key(&conn).ok() != Some(dialed.host_key) {
        conn.close(3u32.into(), b"identity mismatch");
        return Err((
            DisconnectReason::PinMismatch,
            "the device that answered is not the one at this ID".to_owned(),
        ));
    }
    Ok((endpoint, conn, dialed.link, TrickleGuard(dialed.trickle)))
}

/// What a reconnect (§4.4) holds on to: the device of the dropped session, and
/// how much of the 30 s window the transport may take.
struct Again {
    host: DevicePublicKey,
    budget: Duration,
}

async fn establish(
    core: &Arc<Core>,
    session: &Arc<Session>,
    request: &ConnectRequest,
    again: Option<&Again>,
) -> Result<Accepted, (DisconnectReason, String)> {
    let auth = request.auth.clone().ok_or_else(|| {
        (
            DisconnectReason::InvalidRequest,
            "no authentication method".to_owned(),
        )
    })?;
    let (auth, pinned) = parse_auth(auth).map_err(|m| (DisconnectReason::InvalidRequest, m))?;
    // Without a secret, only the key the signaling server holds for a device ID says
    // who answers; an address alone would let anyone answer.
    if matches!(auth, ViewerAuth::Request) && normalize_short_id(&request.address).is_none() {
        return Err((
            DisconnectReason::InvalidRequest,
            "asking without a code needs a device ID".to_owned(),
        ));
    }
    let device = core
        .device()
        .await
        .map_err(|m| (DisconnectReason::Internal, m))?;
    let caps = core.caps().await;

    // Known-host connections are pinned; anything else must prove itself with a
    // secret. There is no third way to reach a host.
    let (auth, policy, pinned) = match (again, pinned) {
        // A reconnect only ever goes to the device of the session that dropped.
        // If it is paired by now, it is asked as a known host; otherwise with the
        // same secret as the first time. Either way the host decides afresh:
        // a paired unattended device is let in, anything else is asked again.
        (Some(a), _) => {
            let known = lock(&device.store).pinned(&a.host).is_some();
            let auth = if known { ViewerAuth::Known } else { auth };
            (auth, PeerPolicy::Pinned(a.host), Some(a.host))
        }
        (None, Some(key)) => {
            if lock(&device.store).pinned(&key).is_none() {
                return Err((
                    DisconnectReason::NotPaired,
                    "that host is not paired".to_owned(),
                ));
            }
            (auth, PeerPolicy::Pinned(key), Some(key))
        }
        (None, None) => (auth, PeerPolicy::AcceptUnknown, None),
    };
    let config = client_config(&device.identity, policy)
        .map_err(|e| (DisconnectReason::Internal, e.to_string()))?;
    let transport = async {
        match normalize_short_id(&request.address) {
            Some(id) => {
                let (e, c, l, t) =
                    connect_by_id(core, session, &device, request, &id, pinned, config).await?;
                Ok::<_, (DisconnectReason, String)>((e, c, Some(l), Some(t)))
            }
            None => {
                let (e, c) = connect_quic(&request.address, config).await?;
                Ok((e, c, None, None))
            }
        }
    };
    let (endpoint, conn, link, trickle) = match again {
        Some(a) => tokio::time::timeout(a.budget, transport)
            .await
            .map_err(|_| {
                (
                    DisconnectReason::TimedOut,
                    "the host did not answer".to_owned(),
                )
            })??,
        None => transport.await?,
    };
    if let Some(a) = again
        && peer_public_key(&conn).ok() != Some(a.host)
    {
        conn.close(3u32.into(), b"identity mismatch");
        return Err((
            DisconnectReason::PinMismatch,
            "a different device answered the reconnect".to_owned(),
        ));
    }

    let handshake = viewer_handshake(
        &conn,
        ViewerConfig {
            me: device.identity.public_key(),
            device_name: core.device_name.clone(),
            os: core.deps.os(),
            caps,
            auth,
            timeouts: Timeouts::default(),
            agent: core.deps.is_agent(),
        },
    );
    let mut close = session.close.subscribe();
    let accepted = tokio::select! {
        r = handshake => r,
        _ = close.wait_for(|c| *c) => {
            conn.close(3u32.into(), b"closed");
            return Err((DisconnectReason::ClosedLocally, "closed by the application".to_owned()));
        }
    };
    let accepted = match accepted {
        Ok(a) => a,
        Err(SessionError::Rejected { reason, message }) => {
            // The host has no pairing for this device (it never saved one, or it was
            // removed there): this side's is stale. Forgetting it clears the app's
            // "paired" mark, so the next connection asks for a code or uses a password.
            if reason == RejectReason::NotPaired
                && let Some(host) = pinned
                && lock(&device.store).revoke(&host).unwrap_or(false)
            {
                core.report_ready().await;
            }
            return Err((reason_of_rejection(reason), message));
        }
        Err(SessionError::Auth(e)) => return Err((DisconnectReason::AuthFailed, e.to_string())),
        Err(SessionError::Timeout) => {
            return Err((
                DisconnectReason::TimedOut,
                "the host did not answer".to_owned(),
            ));
        }
        Err(e) => return Err((DisconnectReason::Network, e.to_string())),
    };
    Ok(Accepted {
        endpoint,
        conn,
        accepted,
        link,
        _trickle: trickle,
    })
}

fn store_pairing(device: &Device, accepted: &ViewerAccepted, name: &str) -> Result<bool, String> {
    // The host keeps no pairing for its fixed password (it lets the owner in without a
    // prompt, so nobody chose to save one): pinning it here would make the next
    // connection try a pairing the host refuses, ahead of the kept password.
    let proof = accepted
        .proof
        .as_ref()
        .filter(|p| p.method() != nexa_auth::AuthMethod::Password);
    let Some(proof) = proof else {
        lock(&device.store)
            .touch(&accepted.host, unix_now())
            .map_err(|e| e.to_string())?;
        return Ok(false);
    };
    let p = accepted.accept.perms.as_ref();
    let perms = Perms {
        view: p.is_some_and(|p| p.view),
        input: p.is_some_and(|p| p.input),
        clipboard: p.is_some_and(|p| p.clipboard),
        file: p.is_some_and(|p| p.file),
        audio: p.is_some_and(|p| p.audio),
        terminal: p.is_some_and(|p| p.terminal),
    };
    lock(&device.store)
        .add(proof, name, perms, unix_now())
        .map_err(|e| e.to_string())?;
    Ok(true)
}

struct Running {
    codecs: HashMap<u8, Codec>,
    last_config: Option<StreamConfig>,
    audio: Option<AudioSink>,
}

fn ensure_transport(
    core: &Arc<Core>,
    session: &Arc<Session>,
    conn: &Connection,
    audio: &Option<AudioSink>,
) -> Arc<ViewerTransport> {
    let mut slot = lock(&session.transport);
    if let Some(t) = slot.as_ref() {
        return Arc::clone(t);
    }
    let t = Arc::new(ViewerTransport::new(
        conn.clone(),
        ViewerOptions {
            thread_init: core.deps.thread_init(),
            audio: audio.clone(),
        },
    ));
    *slot = Some(Arc::clone(&t));
    t
}

fn apply_config(
    core: &Arc<Core>,
    session: &Arc<Session>,
    conn: &Connection,
    running: &mut Running,
    config: StreamConfig,
) -> Result<(), String> {
    let Ok(codec) = Codec::try_from(config.codec) else {
        return Err("unknown codec".to_owned());
    };
    let mode = Mode::try_from(config.mode).unwrap_or(Mode::Balanced);
    let sid = config.stream_id.min(255) as u8;
    let present_mode = if mode == Mode::Game {
        PresentMode::Immediate
    } else {
        PresentMode::Vsync
    };

    if sid == 0 {
        session.update_view(|view| {
            view.stream_w = config.w;
            view.stream_h = config.h;
            view.display = config.display;
        });
        // The host's StreamConfig is what both ends act on (§6.7), whoever asked.
        {
            let mut r = lock(&session.stream);
            r.mode = config.mode;
            r.display = config.display;
            r.display_uid = config.display_uid;
        }
        lock(&session.cursor).set_game(mode == Mode::Game);
        session.presenter.set_mode(present_mode);
        session.to_input(InputCmd::GameMode(mode == Mode::Game));
        if running.codecs.get(&0) != Some(&codec) {
            let decoder = core.deps.decoder(codec)?;
            let transport = ensure_transport(core, session, conn, &running.audio);
            let params = ViewerParams {
                stream: 0,
                frame_deadline: frame_deadline(mode, config.fps),
                reorder_grace: Duration::from_millis(2),
            };
            let handle = transport.attach_stream(decoder, session.presenter.proxy(), params);
            *lock(&session.primary_handle) = Some(handle);
            running.codecs.insert(0, codec);
        }
        running.last_config = Some(config.clone());
    } else {
        let slot_info = {
            let mut extras = lock(&session.extra_streams);
            extras.get_mut(&sid).filter(|s| !s.closing).map(|slot| {
                slot.request.mode = config.mode;
                slot.request.display = config.display;
                slot.request.display_uid = config.display_uid;
                (
                    slot.presenter.clone(),
                    slot.view.clone(),
                    slot.cursor.clone(),
                )
            })
        };
        if let Some((presenter_slot, view_arc, cursor_arc)) = slot_info {
            let updated = {
                let mut view = lock(&view_arc);
                view.stream_w = config.w;
                view.stream_h = config.h;
                view.display = config.display;
                *view
            };
            {
                let mut c = lock(&cursor_arc);
                c.set_view(updated);
                c.set_game(mode == Mode::Game);
            }
            presenter_slot.set_mode(present_mode);
            if running.codecs.get(&sid) != Some(&codec) {
                let decoder = core.deps.decoder(codec)?;
                let transport = ensure_transport(core, session, conn, &running.audio);
                let params = ViewerParams {
                    stream: sid,
                    frame_deadline: frame_deadline(mode, config.fps),
                    reorder_grace: Duration::from_millis(2),
                };
                let handle = transport.attach_stream(decoder, presenter_slot.proxy(), params);
                if let Some(slot) = lock(&session.extra_streams).get_mut(&sid) {
                    slot.handle = Some(handle);
                }
                running.codecs.insert(sid, codec);
            }
        }
    }
    core.events.send(
        session.tag,
        EventBody::Stream(StreamChanged {
            codec: config.codec as u32,
            mode: config.mode,
            w: config.w,
            h: config.h,
            fps: config.fps,
            display: config.display,
            stream_id: config.stream_id,
            display_uid: config.display_uid,
        }),
    );
    Ok(())
}

/// An AI agent's session has no video (docs/MCP.md §13): the host's `StreamConfig`
/// only says how large its pixels of the display are, which pointer input uses.
fn apply_agent_config(
    core: &Arc<Core>,
    session: &Arc<Session>,
    running: &mut Running,
    config: StreamConfig,
) {
    session.update_view(|view| {
        view.stream_w = config.w;
        view.stream_h = config.h;
        view.display = config.display;
    });
    lock(&session.stream).display = config.display;
    core.events.send(
        session.tag,
        EventBody::Stream(StreamChanged {
            codec: config.codec as u32,
            mode: config.mode,
            w: config.w,
            h: config.h,
            fps: 0,
            display: config.display,
            stream_id: config.stream_id,
            display_uid: config.display_uid,
        }),
    );
    running.last_config = Some(config);
}

fn start_input(
    core: &Arc<Core>,
    session: &Arc<Session>,
    conn: &Connection,
    host_os: Os,
    stream: async_mpsc::Sender<InputMsg>,
    gate_stats: Arc<Mutex<GateStats>>,
) -> Option<JoinHandle<mpsc::Receiver<InputCmd>>> {
    let rx = lock(&session.input_rx).take()?;
    let tx = session.input_tx.clone();
    let (keymap, problem) = crate::keymap::for_sessions(&core.data_dir);
    crate::keymap::apply_symbols(crate::keymap::symbols_as_printed(&core.data_dir));
    if let Some(reason) = problem {
        core.events.send(
            session.tag,
            EventBody::Warning(Warning::new(
                WarningCode::KeymapInvalid,
                format!(
                    "keymap.toml has a problem, so the built-in keyboard rules are used: {reason}"
                ),
                reason,
            )),
        );
    }
    let profile = if core.deps.rewrites_keys() {
        keymap.for_session(core.deps.os(), host_os)
    } else {
        nexa_input::Compiled::passthrough()
    };
    let start_active = session.want_active.load(SeqCst);
    let handle = input::spawn(
        InputThreadConfig {
            conn: conn.clone(),
            stream,
            rewriter: Rewriter::new(profile),
            key_source: core.deps.key_source(tx.clone()),
            fallback: session.fallback.clone(),
            clip: session.clip.clone(),
            commands: tx.clone(),
            view: session.view.clone(),
            stream_views: session.stream_views.clone(),
            stream_cursors: session.stream_cursors.clone(),
            multi_stream: session.host_max_streams.load(Relaxed) > 1,
            events: core.events.clone(),
            tag: session.tag,
            start_active,
            gate_stats,
            pointer_lock: {
                let (deps, tx) = (core.deps.clone(), tx.clone());
                Box::new(move || deps.pointer_lock(tx.clone()))
            },
            cursor: session.cursor.clone(),
            lock_stats: session.lock_stats.clone(),
            input_sources: core.deps.input_source_watcher(tx.clone()),
        },
        rx,
    );
    session.input_started.store(true, SeqCst);
    // A `set_input_active` between reading `want_active` above and marking the thread
    // started was dropped by `to_input`: catch up. (The session is reported connected
    // before the thread starts, and a viewer without a window, nexa-mcp, activates
    // input the moment it hears so; a lost activation left every click ignored.)
    // Sending it twice is harmless.
    let now = session.want_active.load(SeqCst);
    if now != start_active {
        let _ = session.input_tx.send(InputCmd::SetActive(now));
    }
    Some(handle)
}

async fn run_session(core: Arc<Core>, session: Arc<Session>, request: ConnectRequest) {
    let tag = session.tag;
    let stage = if normalize_short_id(&request.address).is_some() {
        ConnectStage::Resolving
    } else {
        ConnectStage::Quic
    };
    core.events.send(
        tag,
        EventBody::Connecting(Connecting {
            stage: stage as i32,
        }),
    );
    let mut established = match establish(&core, &session, &request, None).await {
        Ok(e) => e,
        Err((reason, message)) => {
            let _ = session.input_granted.set(false);
            ended(tag, &core, reason, message);
            return;
        }
    };
    let mut granted: Option<nexa_wire::control::Permissions> = None;
    loop {
        let Accepted {
            endpoint,
            conn,
            accepted,
            link,
            _trickle,
        } = established;
        let host = accepted.host;
        let (reason, message, dropped) = match core.device().await {
            Ok(device) => {
                stream_session(
                    &core,
                    &session,
                    device,
                    &conn,
                    accepted,
                    &request,
                    link.as_ref(),
                    &mut granted,
                )
                .await
            }
            Err(m) => (DisconnectReason::Internal, m, false),
        };
        conn.close(3u32.into(), b"session ended");
        let _ = tokio::time::timeout(CLOSE_LINGER, endpoint.wait_idle()).await;
        drop((link, _trickle));
        if !dropped || *session.close.borrow() {
            ended(tag, &core, reason, message);
            return;
        }
        // §4.4 Reconnecting: the window stays; a new connection, same rules.
        match reconnect(&core, &session, &request, host, &message).await {
            Ok(e) => established = e,
            Err((reason, message)) => {
                session.presenter.detach();
                ended(tag, &core, reason, message);
                return;
            }
        }
    }
}

/// Whether a dial failure is worth another try inside the window.
fn worth_retrying(reason: DisconnectReason) -> bool {
    matches!(
        reason,
        DisconnectReason::Network
            | DisconnectReason::TimedOut
            | DisconnectReason::NoPath
            | DisconnectReason::Offline
            | DisconnectReason::SignalServer
            | DisconnectReason::RateLimited
    )
}

/// The transport went away under a running session, rather than anyone ending it.
fn transport_dropped(e: &ConnectionError) -> bool {
    matches!(
        e,
        ConnectionError::TimedOut
            | ConnectionError::Reset
            | ConnectionError::TransportError(_)
            | ConnectionError::ConnectionClosed(_)
    )
}

/// §4.4: new connections to the same device with exponential backoff, for at
/// most 30 s. Each goes through the full handshake.
async fn reconnect(
    core: &Arc<Core>,
    session: &Arc<Session>,
    request: &ConnectRequest,
    host: DevicePublicKey,
    why: &str,
) -> Result<Accepted, (DisconnectReason, String)> {
    let tag = session.tag;
    let mut backoff = Backoff::new(Instant::now());
    let mut close = session.close.subscribe();
    let closed = || {
        (
            DisconnectReason::ClosedLocally,
            "closed by the application".to_owned(),
        )
    };
    let mut last = why.to_owned();
    loop {
        let Some(delay) = backoff.next_delay(Instant::now()) else {
            return Err((
                DisconnectReason::Network,
                format!("could not reconnect within 30 s: {last}"),
            ));
        };
        core.events.send(
            tag,
            EventBody::Reconnecting(Reconnecting {
                attempt: backoff.attempts(),
                reason: why.to_owned(),
                remaining_ms: backoff.remaining(Instant::now()).as_millis() as u32,
            }),
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = close.wait_for(|c| *c) => return Err(closed()),
        }
        let budget = backoff.remaining(Instant::now());
        if budget.is_zero() {
            continue;
        }
        let again = Again { host, budget };
        let r = tokio::select! {
            r = establish(core, session, request, Some(&again)) => r,
            _ = close.wait_for(|c| *c) => return Err(closed()),
        };
        match r {
            Ok(a) => return Ok(a),
            Err((reason, message)) if worth_retrying(reason) => last = message,
            Err(e) => return Err(e),
        }
    }
}

/// Runs one connection of the session. The flag says the transport dropped
/// under it (§4.4: reconnect) rather than anyone ending it.
#[allow(clippy::too_many_arguments)]
async fn stream_session(
    core: &Arc<Core>,
    session: &Arc<Session>,
    device: Arc<Device>,
    conn: &Connection,
    accepted: ViewerAccepted,
    request: &ConnectRequest,
    link: Option<&Arc<Link>>,
    granted: &mut Option<nexa_wire::control::Permissions>,
) -> (DisconnectReason, String, bool) {
    let tag = session.tag;
    let perms = accepted
        .accept
        .perms
        .clone()
        .unwrap_or(nexa_wire::control::Permissions {
            view: false,
            input: false,
            clipboard: false,
            file: false,
            audio: false,
            terminal: false,
        });
    // The window was built for what the first connection granted; a reconnect
    // that was given something else (the person at the host decided again)
    // starts over as a new session instead.
    if granted.as_ref().is_some_and(|g| *g != perms) {
        return (
            DisconnectReason::Unspecified,
            "the host granted different permissions after reconnecting; connect again".to_owned(),
            false,
        );
    }
    *granted = Some(perms.clone());
    // Older hosts sent their name as the first display's.
    let host_name = Some(accepted.accept.host_name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| accepted.accept.displays.first().map(|d| d.name.clone()))
        .unwrap_or_default();
    let local_max = core.caps().await.effective_max_streams();
    let host_max_streams = if core.deps.is_agent() {
        1
    } else {
        accepted
            .accept
            .caps
            .as_ref()
            .map_or(1, Caps::effective_max_streams)
            .min(local_max)
            .min(nexa_session::host::MAX_STREAMS as u32)
            .max(1)
    };
    session.host_max_streams.store(host_max_streams, Relaxed);
    lock(&session.cursor).set_stream_id_override((host_max_streams > 1).then_some(0));
    let displays: Vec<DisplayInfo> = accepted
        .accept
        .displays
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            w: d.w,
            h: d.h,
            uid: d.uid,
            resizable: d.resizable,
            scale_x100: d.scale_x100,
        })
        .collect();
    let paired_now = match store_pairing(&device, &accepted, &host_name) {
        Ok(p) => p,
        Err(e) => {
            core.events.send(
                tag,
                EventBody::Warning(Warning::new(
                    WarningCode::RememberHost,
                    format!("could not remember this host: {e}"),
                    e.to_string(),
                )),
            );
            false
        }
    };
    if paired_now {
        core.report_ready().await;
    }
    let host_os = Os::try_from(accepted.accept.os).unwrap_or(Os::Unknown);
    let host_key = accepted.host.to_hex();
    let ViewerAccepted {
        control: ControlChannel { send, mut recv },
        ..
    } = accepted;

    let (ctl_tx, ctl_rx) = async_mpsc::unbounded_channel();
    let writer = tokio::spawn(control_writer(send, ctl_rx));
    // §4.5: the path manager's decisions go to the host on this authenticated stream.
    let switch_pump = link.and_then(|l| l.take_switches()).map(|mut switches| {
        let ctl = ctl_tx.clone();
        tokio::spawn(async move {
            while let Some(path_id) = switches.recv().await {
                if ctl
                    .send(ControlBody::PathSwitch(nexa_wire::control::PathSwitch {
                        path_id,
                    }))
                    .is_err()
                {
                    break;
                }
            }
        })
    });
    // §4.5: after a network change, our new candidates go on the same stream.
    let update_pump = link
        .and_then(|l| l.take_candidate_updates())
        .map(|mut updates| {
            let ctl = ctl_tx.clone();
            tokio::spawn(async move {
                while let Some(candidates) = updates.recv().await {
                    if ctl
                        .send(ControlBody::Candidates(CandidateUpdate { candidates }))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
    // What was asked for so far (quality, size, display), kept across reconnects.
    let _ = ctl_tx.send(ControlBody::Request(StreamRequest {
        mode: request.mode,
        fps: request.fps,
        ..lock(&session.stream).clone()
    }));
    // Replay active secondary streams across reconnects, and cleanly close any slot that
    // was closing or is no longer supported after renegotiating capabilities.
    {
        let mut to_replay = Vec::new();
        let mut to_close = Vec::new();
        {
            let mut extras = lock(&session.extra_streams);
            let sids: Vec<u8> = extras.keys().copied().collect();
            for sid in sids {
                let unsupported = u32::from(sid) >= host_max_streams;
                let closing = extras.get(&sid).is_none_or(|s| s.closing);
                if unsupported || closing {
                    if let Some(slot) = extras.remove(&sid) {
                        slot.presenter.detach();
                        if let Some(mut d) = lock(&slot.cursor).detach() {
                            d.reset();
                        }
                    }
                    lock(&session.stream_views).remove(&sid);
                    lock(&session.stream_cursors).remove(&sid);
                    to_close.push((
                        sid,
                        if unsupported {
                            "host no longer supports this secondary stream after reconnect"
                                .to_owned()
                        } else {
                            "closed before reconnect".to_owned()
                        },
                    ));
                } else if let Some(slot) = extras.get_mut(&sid) {
                    slot.handle = None;
                    to_replay.push(slot.request.clone());
                }
            }
        }
        for req in to_replay {
            let _ = ctl_tx.send(ControlBody::Request(req));
        }
        for (sid, reason) in to_close {
            core.events.send(
                tag,
                EventBody::StreamClosed(StreamClosedEvent {
                    stream_id: u32::from(sid),
                    reason,
                }),
            );
        }
    }

    let (cmd_tx, mut cmd_rx) = async_mpsc::unbounded_channel();
    *lock(&session.command) = Some(cmd_tx);
    // Guarantee `session.command` is cleared on every exit path (including early errors
    // such as `open_uni` failure) so `open_stream` never sees a dead sender while
    // disconnected.
    struct CommandClearGuard<'a>(&'a Mutex<Option<async_mpsc::UnboundedSender<SessionCtl>>>);
    impl Drop for CommandClearGuard<'_> {
        fn drop(&mut self) {
            *lock(self.0) = None;
        }
    }
    let _command_guard = CommandClearGuard(&session.command);

    // Set before the Connected event, so the UI can never activate capture it lacks.
    let _ = session.input_granted.set(perms.input);
    core.events.send(
        tag,
        EventBody::Connected(Connected {
            host_key,
            host_name,
            perms: Some(perms_message(&perms)),
            host_os: host_os as u32,
            paired_now,
            displays,
            max_streams: host_max_streams,
        }),
    );

    let gate_stats = Arc::new(Mutex::new(GateStats::default()));
    let mut input_thread = None;
    let mut input_writer = None;
    if perms.input {
        match open_uni(conn, StreamType::Input).await {
            Ok(stream) => {
                let (stream_tx, stream_rx) = async_mpsc::channel(INPUT_STREAM_QUEUE);
                input_writer = Some(tokio::spawn(input_stream_writer(stream, stream_rx)));
                input_thread =
                    start_input(core, session, conn, host_os, stream_tx, gate_stats.clone());
            }
            Err(e) => {
                let dropped = conn.close_reason().as_ref().is_some_and(transport_dropped);
                return (DisconnectReason::Network, e.to_string(), dropped);
            }
        }
    }

    // §4.9: the clipboard and every file transfer share one bulk budget. This side
    // has no rate controller for its uplink, so the budget follows the round trip.
    let bulk = BulkLimiter::new(Arc::new(UplinkScavenger::new(conn.clone())));
    // Files only with the permission, in both directions.
    let transfers = perms.file.then(|| {
        let events = core.events.clone();
        Transfers::new(
            conn.clone(),
            TransferConfig {
                downloads: core.downloads.clone(),
                limits: TransferLimits::default(),
                bulk: bulk.clone(),
                confirm_timeout: CONFIRM_TIMEOUT,
                // A viewer never hands out its own files on request.
                serve_requests: false,
            },
            Arc::new(move |e| events.send(tag, EventBody::Transfer(Transfer::of(&e)))),
        )
    });
    *lock(&session.transfers) = transfers.clone();
    let acceptor = tokio::spawn(accept_host_streams(conn.clone(), transfers.clone()));

    let mut clipboard: Option<ClipSession> = None;
    if perms.clipboard {
        match (
            core.deps.clipboard(),
            open_bi(conn, StreamType::Clipboard).await,
        ) {
            (Ok(backend), Ok(streams)) => {
                let channel = ClipChannel::default();
                let device_id = nexa_clip::DeviceId(*device.identity.device_id().as_bytes());
                let release_to = session.input_tx.clone();
                let progress_to = session.input_tx.clone();
                let events = core.events.clone();
                let progress_events = core.events.clone();
                let started = channel.spawn(
                    backend,
                    device_id,
                    streams,
                    ClipCallbacks {
                        on_gate_release: Box::new(move |generation| {
                            let _ = release_to.send(InputCmd::GateRelease(generation));
                        }),
                        on_gate_progress: Box::new(move |generation| {
                            let _ = progress_to.send(InputCmd::GateProgress(generation));
                        }),
                        on_notice: Box::new(move |notice| {
                            events.send(tag, EventBody::Clipboard(clipboard_notice(notice)));
                        }),
                        on_progress: Box::new(move |progress| {
                            progress_events
                                .send(tag, EventBody::Clipboard(clipboard_progress(progress)));
                        }),
                    },
                    bulk.clone(),
                );
                *lock(&session.clip) = Some(started.handle.clone());
                clipboard = Some(started);
            }
            (Err(e), _) | (_, Err(SessionError::Stream(e))) => {
                core.events.send(
                    tag,
                    EventBody::Clipboard(ClipboardNotice {
                        text: format!("clipboard unavailable: {e}"),
                        code: ClipboardCode::Unavailable as i32,
                        detail: e.to_string(),
                        ..Default::default()
                    }),
                );
            }
            _ => {}
        }
    }

    // Audio only with the permission; it starts unmuted and the UI can mute it.
    let mut audio_sink = None;
    if perms.audio {
        match core.deps.audio_decoder() {
            Ok(decoder) => {
                let playback = AudioPlayback::new(decoder);
                audio_sink = Some(playback.sink());
                *lock(&session.audio) = Some(playback);
                let _ = session.set_audio(true);
            }
            Err(e) => core.events.send(
                tag,
                EventBody::Warning(Warning::new(
                    WarningCode::AudioPlayback,
                    format!("the host's audio cannot be played here: {e}"),
                    e.to_string(),
                )),
            ),
        }
    }

    let mut running = Running {
        codecs: HashMap::new(),
        last_config: None,
        audio: audio_sink,
    };
    let mut close_rx = session.close.subscribe();
    let mut stats = tokio::time::interval(STATS_INTERVAL);
    let mut warned_path: Option<PathKind> = None;
    let mut logged_stats: Option<(Instant, Stats)> = None;
    let (reason, message): (DisconnectReason, String) = loop {
        tokio::select! {
            changed = close_rx.wait_for(|c| *c) => {
                let _ = changed;
                let _ = ctl_tx.send(ControlBody::Bye(Goodbye {
                    reason: CloseReason::ViewerEnded as i32,
                    message: "closed by the application".to_owned(),
                }));
                break (DisconnectReason::ClosedLocally, "closed by the application".to_owned());
            }
            e = conn.closed() => {
                let reason = match &e {
                    ConnectionError::ApplicationClosed(c) => reason_of_close_code(c.error_code.into_inner()),
                    ConnectionError::TimedOut => DisconnectReason::Network,
                    _ => DisconnectReason::Network,
                };
                break (reason, e.to_string());
            }
            msg = recv.next::<ControlMsg>() => match msg {
                Ok(Some(ControlMsg { body: Some(ControlBody::Config(config)) })) => {
                    nexa_media::diag!(
                        "stream: codec {} {}x{} at {} fps",
                        config.codec,
                        config.w,
                        config.h,
                        config.fps
                    );
                    let config_sid = config.stream_id;
                    if config.codec == Codec::Unknown as i32 && core.deps.is_agent() {
                        apply_agent_config(core, session, &mut running, config);
                    } else if let Err(e) = apply_config(core, session, conn, &mut running, config) {
                        nexa_media::diag!("stream {config_sid} could not start: {e}");
                        if config_sid > 0 {
                            let sid = config_sid.min(255) as u8;
                            running.codecs.remove(&sid);
                            session.close_stream(sid);
                            core.events.send(
                                tag,
                                EventBody::StreamClosed(StreamClosedEvent {
                                    stream_id: config_sid,
                                    reason: e,
                                }),
                            );
                        } else {
                            break (DisconnectReason::PipelineFailed, e);
                        }
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::CursorShape(shape)) })) => {
                    lock(&session.cursor).on_shape(shape.clone());
                    for slot in lock(&session.extra_streams).values() {
                        lock(&slot.cursor).on_shape(shape.clone());
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::CursorSet(set)) })) => {
                    lock(&session.cursor).on_set(set.clone());
                    for slot in lock(&session.extra_streams).values() {
                        lock(&slot.cursor).on_set(set.clone());
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::CursorMoved(moved)) })) => {
                    let active = session.want_active.load(Relaxed) && perms.input;
                    let mut warped = lock(&session.cursor).on_moved(&moved, active).is_some();
                    if !warped {
                        for slot in lock(&session.extra_streams).values() {
                            if lock(&slot.cursor).on_moved(&moved, active).is_some() {
                                warped = true;
                                break;
                            }
                        }
                    }
                    if warped {
                        session.to_input(InputCmd::Warped(moved.x, moved.y));
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::DisplaysChanged(dc)) })) => {
                    let displays: Vec<DisplayInfo> = dc
                        .displays
                        .into_iter()
                        .map(|d| DisplayInfo {
                            id: d.id,
                            name: d.name,
                            w: d.w,
                            h: d.h,
                            uid: d.uid,
                            resizable: d.resizable,
                            scale_x100: d.scale_x100,
                        })
                        .collect();
                    core.events.send(
                        tag,
                        EventBody::DisplaysChanged(DisplaysChangedEvent { displays }),
                    );
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::StreamClosed(sc)) })) => {
                    let sid = sc.stream_id.min(255) as u8;
                    running.codecs.remove(&sid);
                    // Wait for decoder teardown BEFORE releasing the slot ID so an immediate
                    // reopen cannot race with a stale detach thread.
                    let transport_to_detach = { lock(&session.transport).clone() };
                    if let Some(t) = transport_to_detach {
                        tokio::task::block_in_place(|| t.detach_stream(sid));
                    }
                    if sid == 0 {
                        *lock(&session.primary_handle) = None;
                    } else {
                        session.cancel_match_debounce(sid);
                        lock(&session.stream_views).remove(&sid);
                        lock(&session.stream_cursors).remove(&sid);
                        if let Some(slot) = lock(&session.extra_streams).remove(&sid) {
                            slot.presenter.detach();
                            if let Some(mut d) = lock(&slot.cursor).detach() {
                                d.reset();
                            }
                        }
                        if session.focused_stream.load(Relaxed) == sid {
                            session.set_focused_stream(0);
                        } else if lock(&session.extra_streams).is_empty() {
                            lock(&session.cursor).set_unfocused(false);
                        }
                    }
                    core.events.send(
                        tag,
                        EventBody::StreamClosed(StreamClosedEvent {
                            stream_id: sc.stream_id,
                            reason: sc.reason,
                        }),
                    );
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Focus(focus)) })) => {
                    let class = FocusClass::try_from(focus.cls).unwrap_or(FocusClass::Default);
                    session.to_input(InputCmd::Focus(class));
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Bye(bye)) })) => {
                    let reason = CloseReason::try_from(bye.reason).unwrap_or(CloseReason::Unspecified);
                    break (reason_of_close(reason), bye.message);
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Candidates(c)) })) => {
                    if let Some(l) = link {
                        l.apply_candidate_update(&c.candidates);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break (DisconnectReason::HostEnded, "the host closed the stream".to_owned()),
                Err(e) => break (DisconnectReason::Network, e.to_string()),
            },
            Some(cmd) = cmd_rx.recv() => match cmd {
                SessionCtl::Stream {
                    request,
                    generation,
                } => {
                    if request.stream_id > 0 {
                        let sid = request.stream_id.min(255) as u8;
                        let valid = lock(&session.extra_streams).get(&sid).is_some_and(|s| {
                            s.generation == generation && (request.close_stream || !s.closing)
                        });
                        if !valid {
                            continue;
                        }
                    }
                    let _ = ctl_tx.send(ControlBody::Request(request));
                }
                SessionCtl::Control(body) => {
                    let _ = ctl_tx.send(body);
                }
                SessionCtl::Terminal(link) => {
                    tokio::spawn(crate::terminal::run(conn.clone(), link));
                }
                SessionCtl::Look(request, reply) => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(crate::agent::observe(conn, request).await);
                    });
                }
                SessionCtl::Act(request, reply) => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(crate::agent::act(conn, request).await);
                    });
                }
            },
            _ = stats.tick() => {
                let (path, _, _) = path_stats(link, conn, core.deps.tailnet().as_deref());
                let game = running
                    .last_config
                    .as_ref()
                    .is_some_and(|c| Mode::try_from(c.mode) == Ok(Mode::Game));
                if let Some((code, text)) = path_warning(path, game)
                    && warned_path != Some(path)
                {
                    warned_path = Some(path);
                    core.events.send(tag, EventBody::Warning(Warning::new(code, text, "")));
                }
                if let Some(media) = lock(&session.primary_handle).as_ref() {
                    use std::sync::atomic::Ordering::Relaxed as R;
                    let s = &media.stats;
                    let g = *lock(&gate_stats);
                    let (path, path_detail, path_rtt_us) = path_stats(link, conn, core.deps.tailnet().as_deref());
                    let a = lock(&session.audio).as_ref().map(|a| a.stats()).unwrap_or_default();
                    let now = Stats {
                        complete: s.complete.load(R),
                        lost: s.lost.load(R),
                        fec_recovered: s.fec_recovered.load(R),
                        decoded: s.decoded.load(R),
                        decode_errors: s.decode_errors.load(R),
                        presented: s.presented.load(R),
                        rtt_us: s.rtt_us.load(R),
                        gate_pastes: g.pastes as u32,
                        gate_held: g.held as u32,
                        gate_timeouts: g.released_by_deadline as u32,
                        rx_bytes: conn.stats().udp_rx.bytes,
                        path: path as i32,
                        path_detail,
                        path_rtt_us,
                        audio_played: a.played,
                        audio_concealed: a.concealed,
                        audio_buffer_us: a.mean_delay().as_micros().min(u128::from(u32::MAX)) as u32,
                        latency: latency_of(&media.latency),
                    };
                    log_stats(tag, &mut logged_stats, &now);
                    core.events.send(tag, EventBody::Stats(now));
                }
            }
        }
    };

    // The transport dropped (§4.4): the window stays and shows the last frame
    // while we reconnect. Anything else ends the session.
    let dropped = reason == DisconnectReason::Network
        && conn.close_reason().as_ref().is_some_and(transport_dropped);

    // Teardown. Local capture ends first; the keyboard must never stay captured.
    session.stop_input();
    acceptor.abort();
    *lock(&session.transfers) = None;
    if let Some(t) = &transfers {
        t.shutdown();
    }
    // No sound and no host cursor once the session is over.
    let playback = lock(&session.audio).take();
    drop(playback);
    {
        let mut cursor = lock(&session.cursor);
        cursor.set_locked(false);
        cursor.set_game(true);
    }
    if let Some(p) = switch_pump {
        p.abort();
    }
    if let Some(p) = update_pump {
        p.abort();
    }
    if !dropped {
        session.presenter.detach();
    }
    drop(ctl_tx);
    let _ = tokio::time::timeout(FLUSH_TIMEOUT, writer).await;
    if let Some(writer) = input_writer.take() {
        writer.abort();
    }
    *lock(&session.command) = None;
    *lock(&session.clip) = None;
    *lock(&session.primary_handle) = None;
    for slot in lock(&session.extra_streams).values_mut() {
        slot.handle = None;
    }
    let transport = lock(&session.transport).take();
    let rx = tokio::task::spawn_blocking(move || {
        // The clipboard first: the input thread may be asking it about a paste.
        if let Some(c) = clipboard {
            c.stop();
        }
        let rx = input_thread.and_then(|thread| thread.join().ok());
        if let Some(t) = transport {
            t.shutdown();
        }
        rx
    })
    .await
    .ok()
    .flatten();
    // A reconnected session starts a new input thread on the same channel.
    if let Some(rx) = rx {
        *lock(&session.input_rx) = Some(rx);
    }
    session.input_started.store(false, Relaxed);
    (reason, message, dropped)
}

/// §6.1 segments for the HUD, in the ABI's numbering.
/// How often a session's picture is summed up in viewer.log.
const STATS_LOG_EVERY: Duration = Duration::from_secs(10);

/// A line in viewer.log every [`STATS_LOG_EVERY`] while a session runs, as agent.log has
/// for the host: frames received, decoded and shown per second, what was lost, the
/// bitrate, and where the time goes (median and 99th percentile). A picture that slows
/// down after a while then shows whether the host, the network or this side did it.
fn log_stats(tag: u64, last: &mut Option<(Instant, Stats)>, now: &Stats) {
    let at = Instant::now();
    let Some((then, before)) = last.as_ref() else {
        *last = Some((at, now.clone()));
        return;
    };
    let secs = at.duration_since(*then).as_secs_f64();
    if secs < STATS_LOG_EVERY.as_secs_f64() {
        return;
    }
    let rate = |a: u64, b: u64| a.saturating_sub(b) as f64 / secs;
    let ms = |segment: crate::proto::Segment| {
        now.latency
            .iter()
            .find(|l| l.segment == segment as i32)
            .map_or_else(
                || "-".to_owned(),
                |l| {
                    format!(
                        "{:.0}/{:.0}",
                        f64::from(l.p50_us) / 1000.0,
                        f64::from(l.p99_us) / 1000.0
                    )
                },
            )
    };
    use crate::proto::Segment as S;
    nexa_media::diag!(
        "session {tag} picture: received {:.1} frames/s, decoded {:.1}, shown {:.1}, lost {}, \
         decode errors {}, {:.2} Mbit/s, round trip {} ms; ms (median/p99): host+network {}, \
         receive {}, decode queue {}, decode {}, present queue {}, present {}, total {}",
        rate(now.complete, before.complete),
        rate(now.decoded, before.decoded),
        rate(now.presented, before.presented),
        now.lost.saturating_sub(before.lost),
        now.decode_errors.saturating_sub(before.decode_errors),
        rate(now.rx_bytes, before.rx_bytes) * 8.0 / 1e6,
        now.rtt_us / 1000,
        ms(S::HostAndNetwork),
        ms(S::Receive),
        ms(S::DecodeQueue),
        ms(S::Decode),
        ms(S::PresentQueue),
        ms(S::Present),
        ms(S::Total),
    );
    *last = Some((at, now.clone()));
}

fn latency_of(l: &nexa_session::latency::LatencyStats) -> Vec<crate::proto::LatencySegment> {
    use crate::proto::Segment as P;
    use nexa_session::latency::Segment as S;
    l.summary()
        .into_iter()
        .map(|p| crate::proto::LatencySegment {
            segment: match p.segment {
                S::HostAndNetwork => P::HostAndNetwork,
                S::Receive => P::Receive,
                S::DecodeQueue => P::DecodeQueue,
                S::Decode => P::Decode,
                S::PresentQueue => P::PresentQueue,
                S::Present => P::Present,
                S::Total => P::Total,
            } as i32,
            p50_us: p.p50_us,
            p99_us: p.p99_us,
        })
        .collect()
}

/// Streams the host opens: only File (§3.1), and only into `transfers`. Without the
/// permission a File stream is refused unread; any other kind is stopped.
async fn accept_host_streams(conn: Connection, transfers: Option<Transfers>) {
    loop {
        match accept_bi(&conn).await {
            Ok((StreamType::File, send, recv)) => match &transfers {
                Some(t) => t.accept(send, recv),
                None => transfer::refuse(send, recv),
            },
            Ok((_, send, recv)) => {
                recv.stop();
                drop(send);
            }
            Err(SessionError::Connection(_)) => return,
            Err(_) => {}
        }
    }
}

fn clip_kind_name(kind: nexa_clip::ClipKind) -> &'static str {
    use nexa_clip::ClipKind;
    match kind {
        ClipKind::Text => "text",
        ClipKind::Html => "html",
        ClipKind::Rtf => "rtf",
        ClipKind::Png => "png",
    }
}

/// A large copy on its way, for the toolbar's clipboard line.
fn clipboard_progress(p: ClipProgress) -> ClipboardNotice {
    let code = match (p.stage, p.direction) {
        (ClipStage::Moving, ClipDirection::Receiving) => ClipboardCode::Receiving,
        (ClipStage::Moving, ClipDirection::Sending) => ClipboardCode::Sending,
        (ClipStage::Done, ClipDirection::Receiving) => ClipboardCode::Received,
        (ClipStage::Done, ClipDirection::Sending) => ClipboardCode::Sent,
        (ClipStage::Dropped, _) => ClipboardCode::Idle,
    };
    let kind = clip_kind_name(p.kind);
    let mb = |bytes: u64| bytes as f64 / 1_048_576.0;
    let text = match code {
        ClipboardCode::Receiving => format!(
            "receiving {kind} from the host: {:.1} of {:.1} MB",
            mb(p.done),
            mb(p.size)
        ),
        ClipboardCode::Sending => format!(
            "sending {kind} to the host: {:.1} of {:.1} MB",
            mb(p.done),
            mb(p.size)
        ),
        ClipboardCode::Received => format!("{kind} from the host is ready to paste"),
        ClipboardCode::Sent => format!("the host has the {kind}"),
        _ => "synced both ways".to_owned(),
    };
    ClipboardNotice {
        text,
        code: code as i32,
        kind: kind.to_owned(),
        size: p.size,
        done: p.done,
        ..Default::default()
    }
}

/// A clipboard status for the toolbar: a code the UI words, and an English fallback.
fn clipboard_notice(n: nexa_clip::ClipNotice) -> ClipboardNotice {
    use nexa_clip::ClipNotice as N;
    let kind_name = clip_kind_name;
    let (code, kind, size) = match n {
        N::SensitiveKeptLocal => (ClipboardCode::SensitiveKeptLocal, "", 0),
        N::TooLarge { kind, size } => (ClipboardCode::TooLarge, kind_name(kind), size),
        N::PeerRejected { .. } => (ClipboardCode::PeerRejected, "", 0),
        N::WriteFailed { .. } => (ClipboardCode::WriteFailed, "", 0),
        N::FetchFailed { kind, .. } => (ClipboardCode::FetchFailed, kind_name(kind), 0),
    };
    ClipboardNotice {
        text: format!("{n:?}"),
        code: code as i32,
        kind: kind.into(),
        size,
        detail: String::new(),
        done: 0,
    }
}

/// What to tell someone in game mode about the path (§4.6, §5.2). The UI words
/// it from the code; the text is the English fallback.
fn path_warning(path: PathKind, game: bool) -> Option<(WarningCode, &'static str)> {
    if !game {
        return None;
    }
    match path {
        PathKind::RelayWss => Some((
            WarningCode::GameWssRelay,
            "game mode: UDP is blocked, so the session goes through the WSS (TCP) relay; expect more latency and stutter",
        )),
        PathKind::TailscaleDerp => Some((
            WarningCode::GameDerp,
            "game mode: Tailscale is relaying through DERP, which limits latency and bandwidth",
        )),
        _ => None,
    }
}

/// What the diagnostics show about the path (§11).
fn path_stats(
    link: Option<&Arc<Link>>,
    conn: &Connection,
    tailnet: Option<&TailnetMonitor>,
) -> (PathKind, String, u64) {
    let kind_of = |c: PathClass, k: CandKind| match (c, k) {
        (_, CandKind::WssRelay) => PathKind::RelayWss,
        (_, CandKind::TailnetDerp) => PathKind::TailscaleDerp,
        (PathClass::Direct, _) => PathKind::Direct,
        (PathClass::Punched, _) => PathKind::Punched,
        (PathClass::Relay, _) => PathKind::Relay,
        (PathClass::Tailscale, _) => PathKind::Tailscale,
    };
    match link {
        Some(l) => match l.state().active {
            Some(a) => (
                kind_of(a.class, a.kind),
                describe(&a),
                a.rtt.map_or(0, |r| r.as_micros() as u64),
            ),
            None => (PathKind::Unknown, String::new(), 0),
        },
        None => {
            let remote = nexa_net::vsock::canonical(conn.remote_address());
            let kind = if is_tailnet(remote.ip()) {
                match tailnet.and_then(|t| t.direct(remote.ip())) {
                    Some(false) => PathKind::TailscaleDerp,
                    _ => PathKind::Tailscale,
                }
            } else {
                PathKind::Direct
            };
            (kind, remote.to_string(), 0)
        }
    }
}

/// The Tailscale peers worth listing in the connect card: online, with a
/// NexaDesk host answering on its port (§4.7, LocalAPI level).
pub fn tailnet_devices(
    info: &TailscaleInfo,
    port: u16,
    probe: &dyn Fn(SocketAddr) -> bool,
) -> Vec<TailnetDevice> {
    info.peers
        .iter()
        .filter(|p| p.online)
        .filter_map(|p| {
            let ip = p.ips.iter().find(|ip| ip.is_ipv4()).or(p.ips.first())?;
            Some((p, SocketAddr::new(*ip, port)))
        })
        .take(TAILNET_MAX_PROBES)
        .filter(|(_, addr)| probe(*addr))
        .map(|(p, addr)| TailnetDevice {
            name: if p.name.is_empty() {
                p.dns_name.clone()
            } else {
                p.name.clone()
            },
            address: addr.to_string(),
            direct: p.direct != Some(false),
            os: p.os.clone(),
            dns_name: p.dns_name.clone(),
        })
        .collect()
}

/// Connection IDs for the QUIC probe: unpredictable enough to match answers,
/// nothing secret rides on them.
fn probe_ids(buf: &mut [u8]) {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    for chunk in buf.chunks_mut(8) {
        h.write_u64(Instant::now().elapsed().as_nanos() as u64);
        let v = h.finish().to_ne_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}

/// This machine's Tailscale without the device list: what the status says,
/// or, when it cannot be read, whatever tailnet addresses the interfaces have.
pub fn tailnet_status(info: Option<&TailscaleInfo>, local: &[std::net::IpAddr]) -> TailnetDevices {
    match info {
        Some(i) => TailnetDevices {
            devices: Vec::new(),
            state: TailscaleState::Running as i32,
            self_name: i.self_name.clone(),
            self_dns_name: i.self_dns_name.clone(),
            self_ips: i.self_ips.iter().map(|ip| ip.to_string()).collect(),
        },
        None => TailnetDevices {
            devices: Vec::new(),
            state: if local.is_empty() {
                TailscaleState::Absent
            } else {
                TailscaleState::AddressOnly
            } as i32,
            self_ips: local.iter().map(|ip| ip.to_string()).collect(),
            ..Default::default()
        },
    }
}

/// Sends this machine's Tailscale and the tailnet device list (tag 0)
/// whenever either changes, and once at start even when there is no Tailscale.
async fn report_tailnet(events: EventTx, tailnet: Arc<TailnetMonitor>) {
    let mut last: Option<TailnetDevices> = None;
    loop {
        let info = tailnet.snapshot();
        let local = if info.is_none() {
            nexa_net::tailscale::discover_local()
        } else {
            Vec::new()
        };
        let mut status = tailnet_status(info.as_ref(), &local);
        if let Some(info) = info {
            status.devices = tokio::task::spawn_blocking(move || {
                tailnet_devices(&info, NEXADESK_PORT, &|addr| {
                    nexa_net::tailscale::probe_quic(addr, TAILNET_PROBE_TIMEOUT, &mut probe_ids)
                })
            })
            .await
            .unwrap_or_default();
        }
        if last.as_ref() != Some(&status) {
            events.send(0, EventBody::Tailnet(status.clone()));
            last = Some(status);
        }
        tokio::time::sleep(TAILNET_REFRESH).await;
    }
}

/// The LAN list for the connect card: what was heard, less this machine's own host.
pub fn lan_devices(
    peers: &[nexa_net::discovery::LanPeer],
    local: &[std::net::IpAddr],
) -> Vec<LanDevice> {
    peers
        .iter()
        .filter(|p| !p.is_this_machine(local))
        .map(|p| LanDevice {
            name: p.name.clone(),
            address: p.addrs[0].to_string(),
            os: p.os.clone(),
            device_id: p.id.clone(),
        })
        .collect()
}

/// Sends the LAN device list (tag 0) whenever it changes.
async fn report_lan(events: EventTx, browser: Arc<nexa_net::discovery::Browser>) {
    let mut last: Option<Vec<LanDevice>> = None;
    loop {
        let local = nexa_net::discovery::local_ips();
        let devices = lan_devices(&browser.peers(), &local);
        if last.as_ref() != Some(&devices) {
            events.send(
                0,
                EventBody::Lan(LanDevices {
                    devices: devices.clone(),
                }),
            );
            last = Some(devices);
        }
        tokio::time::sleep(LAN_REFRESH).await;
    }
}

fn reason_of_close_code(code: u64) -> DisconnectReason {
    use nexa_session::proto::close;
    match code as u32 {
        close::HOST_ENDED | close::SHUTDOWN => DisconnectReason::HostEnded,
        close::REPLACED => DisconnectReason::Replaced,
        close::PIPELINE_FAILED => DisconnectReason::PipelineFailed,
        close::REJECTED => DisconnectReason::ConsentDenied,
        _ => DisconnectReason::Unspecified,
    }
}

/// Whether the view changed enough (a tenth either way) to tell the host.
fn window_changed(sent: (u32, u32), now: (u32, u32)) -> bool {
    let far = |a: u32, b: u32| a == 0 || b.abs_diff(a) * 10 > a;
    far(sent.0, now.0) || far(sent.1, now.1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_host_hears_of_a_view_only_when_it_changed_enough() {
        assert!(super::window_changed((0, 0), (1440, 900)));
        assert!(!super::window_changed((1440, 900), (1450, 905)));
        assert!(super::window_changed((1440, 900), (1800, 900)));
        assert!(super::window_changed((1440, 900), (1440, 700)));
    }

    use super::*;
    use nexa_net::tailscale::TsPeer;

    fn peer(name: &str, ip: &str, online: bool, direct: Option<bool>) -> TsPeer {
        TsPeer {
            name: name.into(),
            dns_name: format!("{name}.tail1234.ts.net"),
            os: "macOS".into(),
            ips: vec![ip.parse().unwrap(), "fd7a:115c:a1e0::9".parse().unwrap()],
            online,
            direct,
            relay: "fra".into(),
        }
    }

    #[test]
    fn lan_list_leaves_out_this_machine_and_dials_the_best_address() {
        use nexa_net::discovery::LanPeer;
        let peer = |id: &str, addrs: &[&str]| LanPeer {
            id: id.into(),
            name: format!("host {id}"),
            os: "macos".into(),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        };
        let peers = [
            peer("a", &["192.168.1.5:47800", "[2001:db8::5]:47800"]),
            peer("me", &["192.168.1.9:47800"]),
        ];
        let local: Vec<std::net::IpAddr> =
            vec!["127.0.0.1".parse().unwrap(), "192.168.1.9".parse().unwrap()];
        let list = lan_devices(&peers, &local);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_id, "a");
        assert_eq!(list[0].address, "192.168.1.5:47800");
        assert_eq!(list[0].name, "host a");
    }

    #[test]
    fn tailnet_status_says_running_address_only_or_absent() {
        let info = TailscaleInfo {
            self_ips: vec!["100.64.0.1".parse().unwrap()],
            self_name: "me".into(),
            self_dns_name: "me.tail1234.ts.net".into(),
            ..Default::default()
        };
        let running = tailnet_status(Some(&info), &[]);
        assert_eq!(running.state, TailscaleState::Running as i32);
        assert_eq!(running.self_dns_name, "me.tail1234.ts.net");
        assert_eq!(running.self_ips, vec!["100.64.0.1"]);
        let local = ["100.101.22.7".parse().unwrap()];
        let address_only = tailnet_status(None, &local);
        assert_eq!(address_only.state, TailscaleState::AddressOnly as i32);
        assert_eq!(address_only.self_ips, vec!["100.101.22.7"]);
        assert!(address_only.self_dns_name.is_empty());
        assert_eq!(
            tailnet_status(None, &[]).state,
            TailscaleState::Absent as i32
        );
    }

    #[test]
    fn tailnet_list_has_online_peers_that_answer_on_the_port() {
        let info = TailscaleInfo {
            self_ips: vec![],
            peers: vec![
                peer("studio", "100.64.0.2", true, Some(true)),
                peer("laptop", "100.64.0.3", true, Some(false)),
                peer("asleep", "100.64.0.4", false, None),
                peer("no-nexadesk", "100.64.0.5", true, Some(true)),
            ],
            ..Default::default()
        };
        let asked = Mutex::new(Vec::new());
        let list = tailnet_devices(&info, NEXADESK_PORT, &|a| {
            lock(&asked).push(a);
            a.ip() != "100.64.0.5".parse::<std::net::IpAddr>().unwrap()
        });
        let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["studio", "laptop"]);
        assert_eq!(list[0].address, "100.64.0.2:47800", "IPv4 first");
        assert!(list[0].direct);
        assert!(!list[1].direct, "DERP");
        assert_eq!(lock(&asked).len(), 3, "offline peers are not probed");
    }

    #[test]
    fn game_mode_warns_about_wss_and_derp_only() {
        assert!(path_warning(PathKind::RelayWss, true).is_some());
        assert!(path_warning(PathKind::TailscaleDerp, true).is_some());
        assert!(path_warning(PathKind::Relay, true).is_none());
        assert!(path_warning(PathKind::RelayWss, false).is_none());
    }

    #[test]
    fn only_transport_failures_reconnect() {
        assert!(transport_dropped(&ConnectionError::TimedOut));
        assert!(transport_dropped(&ConnectionError::Reset));
        assert!(!transport_dropped(&ConnectionError::LocallyClosed));
        assert!(worth_retrying(DisconnectReason::NoPath));
        assert!(!worth_retrying(DisconnectReason::AuthFailed));
        assert!(!worth_retrying(DisconnectReason::PinMismatch));
        assert!(!worth_retrying(DisconnectReason::ConsentDenied));
    }
}
