//! The viewer behind the tools: one `Core` without windows, its agent sessions, and
//! the hosts it has paired with (docs/MCP.md §3, §13, §16).
//!
//! It connects only to devices a [`Directory`] lists (the ones the person allowed AI
//! agents to operate) and signs in the way the directory says: the agent asks for a
//! device by name and never handles a password, code or key.
//!
//! An agent session has no video. After each action the viewer sends a mark on the
//! input stream; a look asks the host for what the agent wants to see (the frontmost
//! window's elements, a screenshot), once the host has got to that mark and its
//! screen has stopped changing. Coordinates are the host's agent pixels of the
//! display, which its `StreamConfig` gives; the view is made the same size, so they
//! go through unchanged.
//!
//! Every call blocks until it is done (the MCP server handles one request at a time);
//! the core's own threads keep the sessions running in between.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    client::{Core, EventTx, Session},
    deps::Deps,
    memclip::MemoryClipboard,
    proto::{
        ClipboardCode, Command, ConnectAuth, ConnectRequest, Connected, DisconnectReason,
        Disconnected, DisplayInfo, Event, EventBody, FailReason, KeyPress, PointerButton,
        PointerMove, PointerWheel, SelectDisplay, SendText, SessionCommand, StreamChanged,
        Transfer, TransferState,
    },
};
use nexa_session::agent::{ActRequest, Action, ObserveReply, ObserveRequest};
use nexa_wire::control::Mode;
use prost::Message;

use super::terminal::{Ran, Shell};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long things may take.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    /// Until the host answers, which includes the person there deciding.
    pub connect: Duration,
    /// For a look's answer, the waits on the host included.
    pub look: Duration,
    /// After an action, how long the screen must stay unchanged to count as settled.
    pub quiet: Duration,
    /// After an action, the longest wait for it to settle.
    pub settle_max: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(90),
            look: Duration::from_secs(20),
            quiet: Duration::from_millis(400),
            settle_max: Duration::from_secs(3),
        }
    }
}

/// For the host to say how large its agent pixels are, once connected.
const SPACE_WAIT: Duration = Duration::from_secs(10);
/// Text sent in one `nexa_type`.
pub const MAX_TEXT: usize = 4000;
/// Sessions at once.
pub const MAX_SESSIONS: usize = 4;

#[derive(Default)]
struct TagState {
    connected: Option<Connected>,
    ended: Option<Disconnected>,
    /// The stream as the host last configured it: which display, what size.
    stream: Option<StreamChanged>,
    /// Copies the host confirmed it has on its clipboard (`CLIPBOARD_SENT`).
    clips_sent: u64,
    /// File transfers, as last heard of, by id; taken out once waited for.
    transfers: HashMap<u64, Transfer>,
}

#[derive(Default)]
struct Events {
    tags: Mutex<HashMap<u64, TagState>>,
    changed: Condvar,
}

impl Events {
    fn on(&self, event: Event) {
        let Some(body) = event.body else { return };
        let mut tags = lock(&self.tags);
        let state = tags.entry(event.tag).or_default();
        match body {
            EventBody::Connected(c) => state.connected = Some(c),
            EventBody::Disconnected(d) => state.ended = Some(d),
            EventBody::Stream(s) => state.stream = Some(s),
            EventBody::Clipboard(n) if n.code == ClipboardCode::Sent as i32 => {
                state.clips_sent += 1
            }
            EventBody::Transfer(t) => {
                state.transfers.insert(t.id, t);
            }
            _ => return,
        }
        drop(tags);
        self.changed.notify_all();
    }

    /// Waits until `f` gives something for `tag`, or `timeout`.
    fn wait<T>(
        &self,
        tag: u64,
        timeout: Duration,
        f: impl Fn(&TagState) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut tags = lock(&self.tags);
        loop {
            if let Some(v) = tags.get(&tag).and_then(&f) {
                return Some(v);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            tags = self
                .changed
                .wait_timeout(tags, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn ended(&self, tag: u64) -> Option<Disconnected> {
        lock(&self.tags).get(&tag).and_then(|s| s.ended.clone())
    }

    fn stream(&self, tag: u64) -> Option<StreamChanged> {
        lock(&self.tags).get(&tag).and_then(|s| s.stream.clone())
    }

    fn clips_sent(&self, tag: u64) -> u64 {
        lock(&self.tags).get(&tag).map_or(0, |s| s.clips_sent)
    }

    fn forget_transfer(&self, tag: u64, id: u64) {
        if let Some(s) = lock(&self.tags).get_mut(&tag) {
            s.transfers.remove(&id);
        }
    }
}

/// An agent session.
pub struct Remote {
    pub id: u64,
    /// The MCP client that opened it: only it sees the session, and it ends with it.
    pub owner: u64,
    /// The device as the directory names it.
    pub device: String,
    pub address: String,
    pub host: Connected,
    session: Arc<Session>,
    /// The last mark sent after an action.
    marks: AtomicU64,
    /// Looks taken, numbered.
    looks: AtomicU64,
    /// The refs of the last element tree read: `@e{i+1}` is at `centers[i]`.
    refs: Mutex<Refs>,
    /// The host's command line, once a command was run.
    shell: Mutex<Option<Shell>>,
}

#[derive(Default)]
struct Refs {
    /// The look they came from; 0: none read yet.
    look: u64,
    /// That look could not read the elements.
    unreadable: bool,
    /// The host's name for that tree, which an action on a ref gives back.
    tree: u64,
    centers: Vec<(i32, i32)>,
}

/// Where an action happens: a ref from the last element tree, or a point in the
/// agent's pixels.
pub enum Target {
    Ref(String),
    Point(f64, f64),
}

impl Remote {
    pub fn perms(&self) -> crate::proto::Permissions {
        self.host.perms.clone().unwrap_or_default()
    }

    /// The agent's pixels of the display shown: what coordinates are in.
    pub fn space(&self) -> (u32, u32) {
        let v = self.session.view();
        (v.stream_w, v.stream_h)
    }

    pub fn os_name(&self) -> &'static str {
        match self.host.host_os {
            1 => "Windows",
            2 => "macOS",
            3 => "Linux",
            _ => "an unknown system",
        }
    }
}

/// What a look asks for.
#[derive(Clone, Copy, Debug, Default)]
pub struct LookFor {
    /// After an action: wait for the screen to stop changing.
    pub settle: bool,
    /// The element tree (its refs replace the last ones).
    pub ui: bool,
    /// With `ui`: text as well as what can be acted on.
    pub all: bool,
    /// With `ui`: at most this many lines (0: the host's default).
    pub max_nodes: u32,
    pub screenshot: bool,
    /// The screenshot with each ref boxed and numbered (reads the tree too).
    pub marks: bool,
}

/// What a look brought back.
pub struct Looked {
    pub reply: ObserveReply,
    /// The screenshot, if one was asked for.
    pub png: Vec<u8>,
    /// How many refs the element tree has (0 without one).
    pub refs: usize,
}

pub enum Button {
    Left,
    Right,
    Middle,
}

/// A computer an AI agent may operate, as the person's NexaDesk knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// What it is called: the person's label for it, or the host's own name.
    pub name: String,
    /// Where it is: `host:port`, or a 9-digit device ID.
    pub address: String,
    /// How NexaDesk would sign in, in a few words ("a saved password"); empty when it
    /// has no way to.
    pub sign_in: String,
}

/// How to sign in to a device. Built by the directory inside the app and handed to
/// the core; nothing of it reaches the agent.
pub struct SignIn {
    pub auth: ConnectAuth,
    /// For a device ID: the signaling server and its access key.
    pub signal_server: String,
    pub signal_secret: String,
}

/// Where the devices an agent may operate come from, and how to sign in to them: the
/// person's saved connections and the system's secret store in the app (docs/MCP.md
/// §16); made-up ones in tests.
pub trait Directory: Send + Sync {
    /// The devices the person allowed AI agents to operate.
    fn devices(&self) -> Vec<Device>;
    /// How to sign in to `device` when the agent has not paired with it itself.
    fn sign_in(&self, device: &Device) -> Result<SignIn, String>;
    /// The roots the person trusts for their own signaling server (the app's
    /// signal-ca.pem); None: the agent's own data directory's, if any.
    fn signal_ca(&self) -> Option<PathBuf> {
        None
    }
}

pub struct Viewer {
    core: Arc<Core>,
    events: Arc<Events>,
    /// The clipboard every session shares, in memory (`HeadlessDeps` hands it out).
    clipboard: Arc<MemoryClipboard>,
    data_dir: PathBuf,
    directory: Arc<dyn Directory>,
    remotes: Mutex<BTreeMap<u64, Arc<Remote>>>,
    next_id: AtomicU64,
    /// Each MCP client's name (its `clientInfo`), for the app to show.
    clients: Mutex<BTreeMap<u64, String>>,
    pub timeouts: Timeouts,
}

/// An AI agent's session, for the app to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSession {
    /// The MCP client's name ("claude-code", "codex-mcp-client").
    pub client: String,
    pub device: String,
    pub session: u64,
}

impl Viewer {
    /// `clipboard` must be the one `deps` hands to sessions; `deps` must be an agent's
    /// (`is_agent`), with a device key of its own.
    pub fn new(
        deps: Arc<dyn Deps>,
        clipboard: Arc<MemoryClipboard>,
        data_dir: PathBuf,
        device_name: String,
        directory: Arc<dyn Directory>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("data directory: {e}"))?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let events = Arc::new(Events::default());
        let sink = events.clone();
        thread::Builder::new()
            .name("mcp-events".into())
            .spawn(move || {
                while let Ok(bytes) = rx.recv() {
                    if let Ok(event) = Event::decode(bytes.as_slice()) {
                        sink.on(event);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let signal_ca = directory
            .signal_ca()
            .unwrap_or_else(|| data_dir.join("signal-ca.pem"));
        let core = Core::new(
            deps,
            device_name,
            data_dir.clone(),
            data_dir.join("downloads"),
            signal_ca,
            EventTx::new(tx),
            true,
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            core,
            events,
            clipboard,
            data_dir,
            directory,
            remotes: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
            clients: Mutex::new(BTreeMap::new()),
            timeouts: Timeouts::default(),
        })
    }

    /// `owner`'s sessions.
    pub fn sessions(&self, owner: u64) -> Vec<Arc<Remote>> {
        self.forget_ended();
        lock(&self.remotes)
            .values()
            .filter(|r| r.owner == owner)
            .cloned()
            .collect()
    }

    /// The devices the agent may connect to.
    pub fn devices(&self) -> Vec<Device> {
        self.directory.devices()
    }

    /// Names MCP client `owner` (from its `initialize`).
    pub fn name_client(&self, owner: u64, name: &str) {
        lock(&self.clients).insert(owner, name.to_owned());
    }

    /// Ends what MCP client `owner` opened: it has gone.
    pub fn end_client(&self, owner: u64) {
        lock(&self.clients).remove(&owner);
        let gone: Vec<Arc<Remote>> = lock(&self.remotes)
            .values()
            .filter(|r| r.owner == owner)
            .cloned()
            .collect();
        for r in gone {
            self.disconnect(&r);
        }
    }

    /// Every agent's sessions, for the app to show.
    pub fn agent_sessions(&self) -> Vec<AgentSession> {
        self.forget_ended();
        let clients = lock(&self.clients);
        lock(&self.remotes)
            .values()
            .map(|r| AgentSession {
                client: clients.get(&r.owner).cloned().unwrap_or_default(),
                device: r.device.clone(),
                session: r.id,
            })
            .collect()
    }

    /// Ends every agent's sessions (the person said stop).
    pub fn disconnect_all(&self) {
        let all: Vec<Arc<Remote>> = lock(&self.remotes).values().cloned().collect();
        for r in all {
            self.disconnect(&r);
        }
    }

    fn forget_ended(&self) {
        lock(&self.remotes).retain(|id, r| {
            let ended = self.events.ended(*id).is_some();
            if ended {
                drop(lock(&r.shell).take());
                r.session.close();
            }
            !ended
        });
    }

    /// `owner`'s session `id`, or its only one when `id` is not given.
    pub fn remote(&self, owner: u64, id: Option<u64>) -> Result<Arc<Remote>, String> {
        if let Some(id) = id
            && let Some(ended) = self.events.ended(id)
            && lock(&self.remotes)
                .get(&id)
                .is_some_and(|r| r.owner == owner)
        {
            self.forget_ended();
            return Err(format!("session {id} has ended: {}", reason_text(&ended)));
        }
        self.forget_ended();
        let remotes = lock(&self.remotes);
        let mine: Vec<&Arc<Remote>> = remotes.values().filter(|r| r.owner == owner).collect();
        match id {
            Some(id) => mine
                .into_iter()
                .find(|r| r.id == id)
                .cloned()
                .ok_or_else(|| format!("there is no session {id}")),
            None => match mine.len() {
                1 => Ok(mine[0].clone()),
                0 => Err("not connected: use nexa_connect first".into()),
                _ => Err("several sessions are open: say which with `session`".into()),
            },
        }
    }

    /// The directory's device that `name` names: its name (any case), address or
    /// device ID.
    fn find_device(&self, name: &str) -> Result<Device, String> {
        let wanted = name.trim();
        let id = normalize(wanted).unwrap_or_default();
        let devices = self.directory.devices();
        if let Some(d) = devices
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(wanted) || d.address == wanted || d.address == id)
        {
            return Ok(d.clone());
        }
        if devices.is_empty() {
            return Err(
                "no device may be operated by an AI agent yet: the person allows one in \
                 NexaDesk (\"Allow AI to operate\" on a saved device)"
                    .into(),
            );
        }
        let names: Vec<String> = devices.iter().map(|d| format!("\"{}\"", d.name)).collect();
        Err(format!(
            "there is no device \"{wanted}\" among those you may operate: {}",
            names.join(", ")
        ))
    }

    /// Connects MCP client `owner` to the directory's device `name`: as the agent paired
    /// with it before if it did, otherwise the way the directory signs in (a saved
    /// password, or a device ID whose person allows it).
    pub fn connect(&self, owner: u64, name: &str) -> Result<Arc<Remote>, String> {
        let device = self.find_device(name)?;
        let address = device.address.clone();
        self.forget_ended();
        if let Some(r) = lock(&self.remotes)
            .values()
            .find(|r| r.owner == owner && r.address == address)
        {
            return Ok(r.clone());
        }
        if lock(&self.remotes).len() >= MAX_SESSIONS {
            return Err(format!(
                "at most {MAX_SESSIONS} sessions at once: disconnect one first"
            ));
        }
        let mut known = KnownHosts::load(&self.data_dir);
        // Paired with the agent before: no secret needed. A host that has forgotten
        // it gets the directory's way instead.
        if let Some(key) = known.key(&address) {
            let paired = SignIn {
                auth: ConnectAuth::KnownHost(key),
                signal_server: String::new(),
                signal_secret: String::new(),
            };
            match self.try_connect(owner, &device, paired) {
                Err(Refused::NotPaired) => {
                    known.forget(&address);
                    known.save(&self.data_dir);
                }
                Err(Refused::Other(e)) => return Err(e),
                Ok(r) => return Ok(r),
            }
        }
        let sign_in = self.directory.sign_in(&device)?;
        self.try_connect(owner, &device, sign_in)
            .map_err(|e| match e {
                Refused::NotPaired => format!("{} did not accept this agent", device.name),
                Refused::Other(e) => e,
            })
    }

    fn try_connect(
        &self,
        owner: u64,
        device: &Device,
        sign_in: SignIn,
    ) -> Result<Arc<Remote>, Refused> {
        let address = device.address.clone();
        let by_id = is_device_id(&address);
        if by_id && sign_in.signal_server.is_empty() {
            return Err(Refused::Other(format!(
                "{} is reached by device ID, which needs a signaling server: set one in \
                 NexaDesk",
                device.name
            )));
        }
        let signed_in = matches!(sign_in.auth, ConnectAuth::KnownHost(_));
        let id = self.next_id.fetch_add(1, Relaxed);
        let session = self.core.connect(ConnectRequest {
            address: address.clone(),
            signal_server: if by_id {
                sign_in.signal_server
            } else {
                String::new()
            },
            signal_secret: if by_id {
                sign_in.signal_secret
            } else {
                String::new()
            },
            tag: id,
            mode: Mode::Office as i32,
            fps: 0,
            auth: Some(sign_in.auth),
        });
        let outcome = self.events.wait(id, self.timeouts.connect, |s| {
            s.ended
                .clone()
                .map(Err)
                .or_else(|| s.connected.clone().map(Ok))
        });
        let host = match outcome {
            Some(Ok(c)) => c,
            Some(Err(d)) => {
                session.close();
                if signed_in && d.reason == DisconnectReason::NotPaired as i32 {
                    return Err(Refused::NotPaired);
                }
                return Err(Refused::Other(format!(
                    "could not connect to {}: {}",
                    device.name,
                    reason_text(&d)
                )));
            }
            None => {
                session.close();
                return Err(Refused::Other(format!(
                    "{} did not answer within {} s (nobody allowed the connection there?)",
                    device.name,
                    self.timeouts.connect.as_secs()
                )));
            }
        };
        if !host.host_key.is_empty() && (host.paired_now || signed_in) {
            let mut known = KnownHosts::load(&self.data_dir);
            known.remember(&address, &host.host_key, &host.host_name);
            known.save(&self.data_dir);
        }
        // The host's agent pixels; the view takes their size, so coordinates pass
        // through unchanged.
        let Some(space) = self.events.wait(id, SPACE_WAIT, |s| s.stream.clone()) else {
            session.close();
            return Err(Refused::Other(format!(
                "{} did not say how large its screen is: is its NexaDesk too old for agents?",
                device.name
            )));
        };
        session.resize_view(space.w, space.h, 1.0);
        if host.perms.as_ref().is_some_and(|p| p.input) {
            let _ = session.set_input_active(true);
        }
        let remote = Arc::new(Remote {
            id,
            owner,
            device: device.name.clone(),
            address,
            host,
            session,
            marks: AtomicU64::new(0),
            looks: AtomicU64::new(0),
            refs: Mutex::new(Refs::default()),
            shell: Mutex::new(None),
        });
        lock(&self.remotes).insert(id, remote.clone());
        Ok(remote)
    }

    pub fn disconnect(&self, remote: &Remote) {
        drop(lock(&remote.shell).take());
        remote.session.close();
        lock(&self.remotes).remove(&remote.id);
    }

    /// Asks the host for a look: once it has got to mark `after_mark` (0: at once)
    /// and, after an action, once its screen has stopped changing. The element tree's
    /// refs replace the last ones.
    pub fn look(&self, remote: &Remote, after_mark: u64, what: &LookFor) -> Result<Looked, String> {
        self.remote(remote.owner, Some(remote.id))?;
        let request = ObserveRequest {
            after_mark,
            quiet_ms: if what.settle {
                self.timeouts.quiet.as_millis() as u32
            } else {
                0
            },
            max_ms: self.timeouts.settle_max.as_millis() as u32,
            ui: what.ui,
            interactive_only: !what.all,
            max_nodes: what.max_nodes,
            screenshot: what.screenshot,
            marks: what.marks,
        };
        let ui = what.ui || what.marks;
        let (reply, png) = remote.session.observe(request, self.timeouts.look)?;
        let mut refs = 0;
        if ui {
            // A tree that could not be read leaves no refs either: the old ones are of
            // a screen that may be gone.
            let centers: Vec<(i32, i32)> = reply.refs.iter().map(|r| (r.x, r.y)).collect();
            refs = centers.len();
            *lock(&remote.refs) = Refs {
                look: remote.looks.fetch_add(1, Relaxed) + 1,
                unreadable: !reply.ui_error.is_empty(),
                tree: reply.tree,
                centers,
            };
        }
        Ok(Looked { reply, png, refs })
    }

    fn can_act(&self, remote: &Remote) -> Result<(), String> {
        self.remote(remote.owner, Some(remote.id))?;
        if !remote.host.perms.as_ref().is_some_and(|p| p.input) {
            return Err("the host allowed viewing only, not keyboard and mouse".into());
        }
        Ok(())
    }

    /// Where `target` is, in the view pixels commands take (the agent's pixels).
    fn point(&self, remote: &Remote, target: &Target) -> Result<(f64, f64), String> {
        let geo = remote.session.view();
        if geo.stream_w == 0 || geo.stream_h == 0 {
            return Err("the host has not said how large its screen is yet".into());
        }
        let (x, y) = match target {
            Target::Point(x, y) => (*x, *y),
            Target::Ref(r) => {
                let refs = lock(&remote.refs);
                if refs.look == 0 {
                    return Err(format!(
                        "no element tree read yet: call nexa_ui first, then use {r}"
                    ));
                }
                if refs.unreadable {
                    return Err(format!(
                        "the last nexa_ui could not read the elements, so there is no {r}: \
                         use coordinates from nexa_screenshot"
                    ));
                }
                let n = parse_ref(r).ok_or_else(|| format!("\"{r}\" is not a ref like @e3"))?;
                let (x, y) = *refs.centers.get(n - 1).ok_or_else(|| {
                    format!(
                        "there is no {r} in the last element tree ({} refs): call nexa_ui again",
                        refs.centers.len()
                    )
                })?;
                (f64::from(x), f64::from(y))
            }
        };
        let (w, h) = (f64::from(geo.stream_w), f64::from(geo.stream_h));
        if !(x.is_finite() && y.is_finite()) || x < 0.0 || y < 0.0 || x >= w || y >= h {
            return Err(format!(
                "({x}, {y}) is outside the screen, which is {}×{} pixels",
                geo.stream_w, geo.stream_h
            ));
        }
        geo.to_view(x.floor() as i32, y.floor() as i32)
            .ok_or_else(|| "the screen has no size yet".to_owned())
    }

    fn send(&self, remote: &Remote, cmd: Command) -> Result<(), String> {
        remote
            .session
            .command(SessionCommand { cmd: Some(cmd) })
            .map_err(str::to_owned)
    }

    /// Does `action` to `r` of the last element tree through the host's accessibility
    /// API: no pointer moves. After whatever input was sent before it.
    pub fn act(&self, remote: &Remote, r: &str, action: Action, text: &str) -> Result<(), String> {
        self.can_act(remote)?;
        let (tree, n) = {
            let refs = lock(&remote.refs);
            if refs.look == 0 {
                return Err(format!(
                    "no element tree read yet: call nexa_ui first, then use {r}"
                ));
            }
            if refs.unreadable {
                return Err(format!(
                    "the last nexa_ui could not read the elements, so there is no {r}"
                ));
            }
            let n = parse_ref(r).ok_or_else(|| format!("\"{r}\" is not a ref like @e3"))?;
            if n > refs.centers.len() {
                return Err(format!(
                    "there is no {r} in the last element tree ({} refs): call nexa_ui again",
                    refs.centers.len()
                ));
            }
            (refs.tree, n)
        };
        let after_mark = remote.marks.load(Relaxed);
        remote.session.act(
            ActRequest {
                after_mark,
                tree,
                r#ref: n as u32,
                action: action as i32,
                text: text.to_owned(),
            },
            self.timeouts.look,
        )
    }

    /// Ends an action: a mark after it, which the look that follows waits for.
    fn marked(&self, remote: &Remote) -> u64 {
        let id = remote.marks.fetch_add(1, Relaxed) + 1;
        remote.session.mark(id);
        id
    }

    fn button_code(button: Button) -> u32 {
        match button {
            Button::Left => 0,
            Button::Right => 1,
            Button::Middle => 2,
        }
    }

    /// Clicks `count` times at `target`; returns the mark to look after.
    pub fn click(
        &self,
        remote: &Remote,
        target: &Target,
        button: Button,
        count: u32,
    ) -> Result<u64, String> {
        self.can_act(remote)?;
        let (vx, vy) = self.point(remote, target)?;
        let button = Self::button_code(button);
        self.send(
            remote,
            Command::Move(PointerMove {
                x: vx,
                y: vy,
                stream_id: 0,
            }),
        )?;
        for _ in 0..count {
            self.send(
                remote,
                Command::Button(PointerButton {
                    button,
                    down: true,
                    stream_id: 0,
                }),
            )?;
            self.send(
                remote,
                Command::Button(PointerButton {
                    button,
                    down: false,
                    stream_id: 0,
                }),
            )?;
        }
        Ok(self.marked(remote))
    }

    /// `dx`/`dy` in wheel notches; positive is right and down.
    pub fn scroll(
        &self,
        remote: &Remote,
        target: &Target,
        dx: i32,
        dy: i32,
    ) -> Result<u64, String> {
        self.can_act(remote)?;
        let (vx, vy) = self.point(remote, target)?;
        self.send(
            remote,
            Command::Move(PointerMove {
                x: vx,
                y: vy,
                stream_id: 0,
            }),
        )?;
        // PointerWheel: 1/120 notch, + is right/up.
        self.send(
            remote,
            Command::Wheel(PointerWheel {
                dx: dx * 120,
                dy: -dy * 120,
            }),
        )?;
        Ok(self.marked(remote))
    }

    pub fn type_text(&self, remote: &Remote, text: &str) -> Result<u64, String> {
        self.can_act(remote)?;
        if text.is_empty() {
            return Err("no text given".into());
        }
        if text.chars().count() > MAX_TEXT {
            return Err(format!("at most {MAX_TEXT} characters at a time"));
        }
        self.send(
            remote,
            Command::Text(SendText {
                utf8: text.to_owned(),
            }),
        )?;
        Ok(self.marked(remote))
    }

    /// Presses `usages` together: down in order, up in reverse.
    pub fn keys(&self, remote: &Remote, usages: &[u16]) -> Result<u64, String> {
        self.can_act(remote)?;
        for (u, down) in usages
            .iter()
            .map(|u| (u, true))
            .chain(usages.iter().rev().map(|u| (u, false)))
        {
            self.send(
                remote,
                Command::Key(KeyPress {
                    usage: u32::from(*u),
                    down,
                    exact: false,
                }),
            )?;
        }
        Ok(self.marked(remote))
    }

    /// Presses at one point, moves to another in steps a program can follow, and
    /// lets go there.
    pub fn drag(
        &self,
        remote: &Remote,
        from: &Target,
        to: &Target,
        button: Button,
    ) -> Result<u64, String> {
        self.can_act(remote)?;
        let a = self.point(remote, from)?;
        let b = self.point(remote, to)?;
        let button = Self::button_code(button);
        self.send(
            remote,
            Command::Move(PointerMove {
                x: a.0,
                y: a.1,
                stream_id: 0,
            }),
        )?;
        thread::sleep(DRAG_STEP);
        self.send(
            remote,
            Command::Button(PointerButton {
                button,
                down: true,
                stream_id: 0,
            }),
        )?;
        for i in 1..=DRAG_STEPS {
            let t = f64::from(i) / f64::from(DRAG_STEPS);
            thread::sleep(DRAG_STEP);
            self.send(
                remote,
                Command::Move(PointerMove {
                    x: a.0 + (b.0 - a.0) * t,
                    y: a.1 + (b.1 - a.1) * t,
                    stream_id: 0,
                }),
            )?;
        }
        thread::sleep(DRAG_STEP);
        self.send(
            remote,
            Command::Button(PointerButton {
                button,
                down: false,
                stream_id: 0,
            }),
        )?;
        Ok(self.marked(remote))
    }

    /// The host's displays, and which one is shown now.
    pub fn displays(&self, remote: &Remote) -> (Vec<DisplayInfo>, Option<u32>) {
        let current = self.events.stream(remote.id).map(|s| s.display);
        (remote.host.displays.clone(), current)
    }

    /// Shows display `id` instead: the host's agent pixels are that display's from
    /// now on, and the last element tree's refs no longer hold.
    pub fn select_display(&self, remote: &Remote, id: u32) -> Result<(u32, u32), String> {
        self.remote(remote.owner, Some(remote.id))?;
        if !remote.host.displays.iter().any(|d| d.id == id) {
            let ids: Vec<String> = remote
                .host
                .displays
                .iter()
                .map(|d| d.id.to_string())
                .collect();
            return Err(format!(
                "there is no display {id}; the host has {}",
                ids.join(", ")
            ));
        }
        let display_uid = remote
            .host
            .displays
            .iter()
            .find(|d| d.id == id)
            .map_or(0, |d| d.uid);
        self.send(
            remote,
            Command::Display(SelectDisplay {
                display: id,
                stream_id: 0,
                display_uid,
            }),
        )?;
        let space = self
            .events
            .wait(remote.id, SWITCH_WAIT, |s| {
                s.stream.clone().filter(|st| st.display == id)
            })
            .ok_or_else(|| format!("the host did not switch to display {id}"))?;
        remote.session.resize_view(space.w, space.h, 1.0);
        *lock(&remote.refs) = Refs::default();
        Ok((space.w, space.h))
    }

    /// Runs `command` on the host's command line and waits up to `timeout` for it.
    pub fn run(&self, remote: &Remote, command: &str, timeout: Duration) -> Result<Ran, String> {
        // The viewer is not told whether the command line was granted: opening it
        // says (a refused one ends at once with "denied").
        self.remote(remote.owner, Some(remote.id))?;
        if command.trim().is_empty() {
            return Err("no command given".into());
        }
        let mut shell = lock(&remote.shell);
        if shell.as_ref().is_some_and(Shell::exited) {
            *shell = None;
        }
        if shell.is_none() {
            *shell = Some(Shell::open(
                &remote.session,
                remote.host.host_os == 1,
                SHELL_READY,
            )?);
        }
        let result = shell.as_ref().unwrap().run(command, timeout);
        if result.is_err() {
            *shell = None;
        }
        result
    }

    /// The text on the shared clipboard: what a host copied last, or what was set.
    pub fn clipboard_text(&self, remote: &Remote) -> Result<Option<String>, String> {
        self.remote(remote.owner, Some(remote.id))?;
        if !remote.perms().clipboard {
            return Err("the host did not allow the clipboard".into());
        }
        Ok(self.clipboard.text())
    }

    /// Puts `text` on the clipboard and waits for the host to have it, so a paste
    /// there right after gets it. False if the host did not confirm in time.
    pub fn set_clipboard(&self, remote: &Remote, text: &str) -> Result<bool, String> {
        self.remote(remote.owner, Some(remote.id))?;
        if !remote.perms().clipboard {
            return Err("the host did not allow the clipboard".into());
        }
        let before = self.events.clips_sent(remote.id);
        self.clipboard.set_text(text);
        Ok(self
            .events
            .wait(remote.id, CLIP_WAIT, |s| {
                (s.clips_sent > before).then_some(())
            })
            .is_some())
    }
}

impl Viewer {
    /// Sends the file at `path` on this computer to the host, which saves it in
    /// its downloads folder (Downloads/NexaDesk), and waits until it is there.
    pub fn send_file(
        &self,
        remote: &Remote,
        path: &Path,
        timeout: Duration,
    ) -> Result<Transfer, String> {
        self.remote(remote.owner, Some(remote.id))?;
        if !remote.perms().file {
            return Err("the person there did not allow files in this session".into());
        }
        if !path.is_absolute() {
            return Err("give the absolute path of a file on this computer".into());
        }
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        let id = remote.session.send_file(path.to_path_buf())?;
        self.wait_transfer(remote, id, timeout)
            .map_err(|t| failed(&t, true))
    }

    /// Fetches the file at `path` on the host (an absolute path there) into this
    /// computer's downloads folder for AI agents, and waits until it is here.
    pub fn receive_file(
        &self,
        remote: &Remote,
        path: &str,
        timeout: Duration,
    ) -> Result<Transfer, String> {
        self.remote(remote.owner, Some(remote.id))?;
        // The host hands a file out only if the command line was allowed too, which
        // reads every file there anyway; the viewer is not told, so the host says.
        if !remote.perms().file {
            return Err("the person there did not allow files in this session".into());
        }
        let id = remote.session.request_file(path.to_owned())?;
        self.wait_transfer(remote, id, timeout)
            .map_err(|t| failed(&t, false))
    }

    /// Waits for transfer `id` to end: Ok when done, else how it ended. One still
    /// going after `timeout` is cancelled.
    fn wait_transfer(
        &self,
        remote: &Remote,
        id: u64,
        timeout: Duration,
    ) -> Result<Transfer, Transfer> {
        let ended = |t: &Transfer| {
            matches!(
                TransferState::try_from(t.state),
                Ok(TransferState::Done | TransferState::Failed | TransferState::Cancelled)
            )
        };
        let last = self.events.wait(remote.id, timeout, |s| {
            s.transfers.get(&id).filter(|t| ended(t)).cloned()
        });
        let result = match last {
            Some(t) if t.state == TransferState::Done as i32 => Ok(t),
            Some(t) => Err(t),
            None => {
                remote.session.cancel_transfer(id);
                let mut t = lock(&self.events.tags)
                    .get(&remote.id)
                    .and_then(|s| s.transfers.get(&id).cloned())
                    .unwrap_or_default();
                t.state = TransferState::Failed as i32;
                t.reason = FailReason::Timeout as i32;
                Err(t)
            }
        };
        self.events.forget_transfer(remote.id, id);
        result
    }
}

/// Why a transfer did not go through, for the agent: `sending` to the host, or
/// fetching from it.
fn failed(t: &Transfer, sending: bool) -> String {
    if t.state == TransferState::Cancelled as i32 {
        return if t.by_peer {
            "the other side stopped the transfer".into()
        } else {
            "the transfer was cancelled".into()
        };
    }
    match FailReason::try_from(t.reason).unwrap_or(FailReason::None) {
        FailReason::Declined => "the person there declined the file".into(),
        FailReason::TooLarge => "the file is too large (8 GB at most)".into(),
        FailReason::NotPermitted if sending => "the host refused the file: files are not allowed in this session there".into(),
        FailReason::NotPermitted => "the host did not hand the file out: it does so only when the command line was allowed in this session too, and with NexaDesk 0.1.28 or later there".into(),
        FailReason::NotAFile if sending => "not a file".into(),
        FailReason::NotAFile => "there is no such file on the remote computer (give the absolute path of a file, not a folder)".into(),
        FailReason::NoSpace => "there is not enough free disk space on the receiving side".into(),
        FailReason::Io => "the file could not be read or written".into(),
        FailReason::HashMismatch => "the file arrived damaged (its checksum did not match), so it was not kept".into(),
        FailReason::ConnectionLost => "the connection was lost".into(),
        FailReason::Timeout => "it took too long, so it was cancelled".into(),
        FailReason::Busy => "the other side is busy with other transfers; try again shortly".into(),
        FailReason::Invalid | FailReason::None => "the transfer failed".into(),
    }
}

/// A drag moves in this many steps, this far apart.
const DRAG_STEPS: u32 = 12;
const DRAG_STEP: Duration = Duration::from_millis(16);
/// For the host to switch displays.
const SWITCH_WAIT: Duration = Duration::from_secs(10);
/// For a new shell to answer: PowerShell can take a while to start on a busy PC.
const SHELL_READY: Duration = Duration::from_secs(30);
/// For the host to confirm a copy.
const CLIP_WAIT: Duration = Duration::from_secs(3);

impl Drop for Viewer {
    fn drop(&mut self) {
        for r in lock(&self.remotes).values() {
            r.session.close();
        }
        self.core.shut_down();
    }
}

/// Why a connection did not go through.
enum Refused {
    /// The host no longer knows the agent's key.
    NotPaired,
    Other(String),
}

/// `@e12`, `e12` or `12` → 12.
fn parse_ref(r: &str) -> Option<usize> {
    let t = r.trim();
    let t = t.strip_prefix('@').unwrap_or(t);
    let t = t.strip_prefix('e').unwrap_or(t);
    t.parse::<usize>().ok().filter(|n| *n > 0)
}

fn reason_text(d: &Disconnected) -> String {
    let reason = DisconnectReason::try_from(d.reason)
        .map(|r| format!("{r:?}"))
        .unwrap_or_else(|_| "unknown".into());
    if d.message.is_empty() {
        reason
    } else {
        format!("{} ({reason})", d.message)
    }
}

fn is_device_id(address: &str) -> bool {
    address.len() == 9 && address.bytes().all(|b| b.is_ascii_digit())
}

/// Trims, and takes the spaces out of a device ID written in groups ("123 456 789").
fn normalize(address: &str) -> Result<String, String> {
    let a = address.trim();
    if a.is_empty() {
        return Err("no address given".into());
    }
    let digits: String = a.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    if digits.len() == 9 && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(digits);
    }
    Ok(a.to_owned())
}

/// `hosts.json`: the address each paired host was reached at, and its key, so it can
/// be signed in to again without a code. The pairing itself is the core's
/// (known_hosts.json); this only finds it by address.
#[derive(Default)]
struct KnownHosts(serde_json::Map<String, serde_json::Value>);

impl KnownHosts {
    fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join("hosts.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .map(Self)
            .unwrap_or_default()
    }

    fn key(&self, address: &str) -> Option<String> {
        self.0
            .get(address)
            .and_then(|h| h.get("key"))
            .and_then(|k| k.as_str())
            .map(str::to_owned)
    }

    fn remember(&mut self, address: &str, key: &str, name: &str) {
        self.0.insert(
            address.to_owned(),
            serde_json::json!({ "key": key, "name": name }),
        );
    }

    fn forget(&mut self, address: &str) {
        self.0.remove(address);
    }

    fn save(&self, dir: &Path) {
        let path = dir.join("hosts.json");
        let tmp = dir.join("hosts.json.tmp");
        let text = serde_json::to_string_pretty(&self.0).unwrap_or_default();
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_are_named_like_the_tree_names_them() {
        assert_eq!(parse_ref("@e12"), Some(12));
        assert_eq!(parse_ref("e3"), Some(3));
        assert_eq!(parse_ref(" 7 "), Some(7));
        assert_eq!(parse_ref("@e0"), None);
        assert_eq!(parse_ref("button"), None);
    }

    #[test]
    fn device_ids_lose_their_grouping() {
        assert_eq!(normalize(" 123 456 789 ").unwrap(), "123456789");
        assert_eq!(normalize("123-456-789").unwrap(), "123456789");
        assert_eq!(normalize("192.168.0.7:47800").unwrap(), "192.168.0.7:47800");
        assert!(normalize("  ").is_err());
        assert!(is_device_id("123456789"));
        assert!(!is_device_id("12345678"));
    }

    #[test]
    fn known_hosts_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut k = KnownHosts::load(dir.path());
        assert!(k.key("a:1").is_none());
        k.remember("a:1", "abcd", "Mac");
        k.save(dir.path());
        let k2 = KnownHosts::load(dir.path());
        assert_eq!(k2.key("a:1").as_deref(), Some("abcd"));
        let mut k2 = k2;
        k2.forget("a:1");
        k2.save(dir.path());
        assert!(KnownHosts::load(dir.path()).key("a:1").is_none());
    }
}
