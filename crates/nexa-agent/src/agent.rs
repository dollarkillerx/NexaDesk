//! The accept loop and the running sessions (§5.3): several people at once.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use nexa_auth::{
    AccessPolicy, DeviceId, DeviceIdentity, DevicePublicKey, OneTimeCode, PairingRecord,
    PairingStore, PeerPolicy, Perms, TlsError, server_config,
};
use nexa_net::vsock::bind_media_socket;
use nexa_session::{
    handshake::{
        HostAccepted, HostConfig, HostSecrets, PairLimiter, Timeouts, host_handshake_from,
    },
    proto::CloseReason,
    rendezvous::{link::Link, seal::SignalKeys},
};
use nexa_wire::control::{Caps, Display, FocusContext, Os};
use quinn::{Connection, Endpoint, EndpointConfig, TokioRuntime};
use thiserror::Error;
use tokio::sync::{Semaphore, watch};
use zeroize::Zeroizing;

use crate::{
    AgentEvent, AgentUi, Platform, SessionInfo,
    session::{self, SessionEnv},
    signal::{SignalSetup, SignalStatus},
};

/// Connections being authenticated at once. Beyond this new ones are refused outright.
const MAX_HANDSHAKES: usize = 8;
const REPLACE_WAIT: Duration = Duration::from_secs(5);
const CLOSE_LINGER: Duration = Duration::from_millis(500);

/// Where files sent to this Mac go, and how large they may be (§3.1 stream 4).
#[derive(Clone, Debug)]
pub struct FileSettings {
    /// `~/Downloads/NexaDesk` in the app; tests always pass a temporary directory.
    pub downloads: std::path::PathBuf,
    pub limits: nexa_session::transfer::TransferLimits,
}

/// Host-side policy controlling optional virtual-display OS resolution matching (Phase 3).
#[derive(Clone, Debug)]
pub struct DisplayResizeConfig {
    pub policy: nexa_media::display_mode::DisplayResizePolicy,
    /// Additional display names explicitly opted in by the operator (`--resizable-display`).
    pub extra_resizable: Vec<String>,
    /// Windows opt-in for registry-backed DPI scaling (`--allow-dpi-sync`, default `false`).
    pub allow_dpi_sync: bool,
    /// Agent data directory where `display-restore.json` is stored atomically.
    pub restore_dir: Option<std::path::PathBuf>,
}

impl Default for DisplayResizeConfig {
    fn default() -> Self {
        Self {
            policy: nexa_media::display_mode::DisplayResizePolicy::Virtual,
            extra_resizable: Vec::new(),
            allow_dpi_sync: false,
            restore_dir: None,
        }
    }
}

/// Shared host-wide display-resize guard enforcing permissions, policy, exclusive-viewer
/// ownership (across all native & browser sessions), 2s anti-thrash cooldown, and restore.
pub(crate) struct DisplayResizeGuard {
    pub(crate) config: DisplayResizeConfig,
    pub(crate) journal: Option<nexa_media::display_mode::DisplayRestoreJournal>,
    /// Host-wide transaction lock serializing ownership checks, journal I/O, OS display
    /// resize, and OS display restore across concurrent sessions.
    tx: Mutex<()>,
    state: Mutex<DisplayResizeState>,
    browser_active: Mutex<Option<Arc<dyn Fn() -> usize + Send + Sync>>>,
}

#[derive(Default)]
struct DisplayResizeState {
    /// Active native stream watchers per `display_uid`: `(session_id, stream_id)`.
    watchers: std::collections::HashMap<u64, std::collections::HashSet<(u64, u8)>>,
    /// Sessions that have started teardown; late in-flight rebuilds are rejected from
    /// re-registering stale watchers.
    closed_sessions: std::collections::HashSet<u64>,
    /// Per-display last successful OS resize timestamp (2s cooldown).
    last_resize: std::collections::HashMap<u64, Instant>,
    /// Display UIDs currently mutated from their pre-session OS geometry.
    mutated: std::collections::HashSet<u64>,
}

const MIN_OS_RESIZE_INTERVAL: Duration = Duration::from_secs(2);

impl DisplayResizeGuard {
    pub(crate) fn new(config: DisplayResizeConfig) -> Self {
        let journal = config
            .restore_dir
            .as_deref()
            .map(nexa_media::display_mode::DisplayRestoreJournal::new);
        Self {
            config,
            journal,
            tx: Mutex::new(()),
            state: Mutex::new(DisplayResizeState::default()),
            browser_active: Mutex::new(None),
        }
    }

    pub(crate) fn lock_tx(&self) -> std::sync::MutexGuard<'_, ()> {
        self.tx.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn browser_count(&self) -> usize {
        self.browser_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |f| f())
    }

    pub(crate) fn require_resizable_on_restore(&self) -> bool {
        self.config.policy == nexa_media::display_mode::DisplayResizePolicy::Virtual
    }

    pub(crate) fn set_browser_counter(&self, counter: Arc<dyn Fn() -> usize + Send + Sync>) {
        *self.browser_active.lock().unwrap_or_else(|e| e.into_inner()) = Some(counter);
    }

    pub(crate) fn is_display_resizable(&self, s: &crate::ScreenInfo) -> bool {
        use nexa_media::display_mode::DisplayResizePolicy;
        match self.config.policy {
            DisplayResizePolicy::Never => false,
            DisplayResizePolicy::All => true,
            DisplayResizePolicy::Virtual => {
                s.resizable
                    || self
                        .config
                        .extra_resizable
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(&s.name))
            }
        }
    }

    pub(crate) fn extra_resizable(&self) -> &[String] {
        &self.config.extra_resizable
    }

    pub(crate) fn register_watcher(&self, session_id: u64, stream_id: u8, display_uid: u64) {
        if display_uid == 0 {
            return;
        }
        // Serialize watcher registration with host-wide resize/restore transactions so a
        // new viewer cannot attach to a display between an ownership check and OS mutation.
        let _tx = self.lock_tx();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed_sessions.contains(&session_id) {
            return;
        }
        for set in st.watchers.values_mut() {
            set.remove(&(session_id, stream_id));
        }
        st.watchers
            .entry(display_uid)
            .or_default()
            .insert((session_id, stream_id));
    }

    /// Marks `session_id` as closed and removes all of its watchers under the host-wide
    /// transaction lock so in-flight rebuilds cannot re-register a permanent stale watcher.
    pub(crate) fn close_session(&self, session_id: u64) {
        let _tx = self.lock_tx();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed_sessions.insert(session_id);
        for set in st.watchers.values_mut() {
            set.retain(|&(sid, _)| sid != session_id);
        }
        st.watchers.retain(|_, set| !set.is_empty());
    }

    /// Unregisters `(session_id, stream_id)` and returns `true` if mutated displays now
    /// have zero active native or browser watchers and should be restored.
    pub(crate) fn unregister_watcher(&self, session_id: u64, stream_id: u8) -> bool {
        let _tx = self.lock_tx();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for set in st.watchers.values_mut() {
            set.remove(&(session_id, stream_id));
        }
        st.watchers.retain(|_, set| !set.is_empty());
        let idle = !st.mutated.is_empty() && st.mutated.iter().all(|uid| !st.watchers.contains_key(uid));
        drop(st);
        idle && self.browser_count() == 0
    }

    /// Unregisters every stream belonging to `session_id`; returns `true` if mutated
    /// displays now have zero active native or browser watchers and should be restored.
    #[cfg(test)]
    pub(crate) fn unregister_session(&self, session_id: u64) -> bool {
        let _tx = self.lock_tx();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for set in st.watchers.values_mut() {
            set.retain(|&(sid, _)| sid != session_id);
        }
        st.watchers.retain(|_, set| !set.is_empty());
        let idle = !st.mutated.is_empty() && st.mutated.iter().all(|uid| !st.watchers.contains_key(uid));
        drop(st);
        idle && self.browser_count() == 0
    }

    /// Returns `true` when mutated displays currently have zero native and zero browser
    /// watchers.
    pub(crate) fn can_restore_idle(&self) -> bool {
        if self.browser_count() > 0 {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.mutated.is_empty() && st.mutated.iter().all(|uid| !st.watchers.contains_key(uid))
    }

    /// Per-UID ownership check for idle restoration (caller holds `lock_tx()`).
    pub(crate) fn can_touch_uid_idle(&self, display_uid: u64) -> bool {
        if self.browser_count() > 0 {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.watchers.contains_key(&display_uid)
    }

    /// Per-UID ownership check for mid-session restoration (caller holds `lock_tx()`).
    pub(crate) fn can_touch_uid_for_session(
        &self,
        session_id: u64,
        perms_input: bool,
        display_uid: u64,
    ) -> bool {
        if !perms_input || self.browser_count() > 0 {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.watchers.get(&display_uid) {
            Some(set) => set.iter().all(|&(sid, _)| sid == session_id),
            None => true,
        }
    }

    /// Checks whether `session_id` (with `perms_input`) is exclusively allowed to touch
    /// display `disp`: requires `perms_input == true`, policy allows `disp`, zero browser
    /// sessions active, and no OTHER session watching `disp.uid`.
    pub(crate) fn can_touch_display(
        &self,
        session_id: u64,
        perms_input: bool,
        disp: &crate::ScreenInfo,
    ) -> bool {
        if !perms_input || !self.is_display_resizable(disp) {
            return false;
        }
        if self.browser_count() > 0 {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = st.watchers.get(&disp.uid) {
            set.iter().all(|&(sid, _)| sid == session_id)
        } else {
            true
        }
    }

    /// Returns `true` if the 2-second per-display cooldown has elapsed.
    pub(crate) fn cooldown_ready(&self, display_uid: u64, now: Instant) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_resize
            .get(&display_uid)
            .is_none_or(|t| now.saturating_duration_since(*t) >= MIN_OS_RESIZE_INTERVAL)
    }

    #[cfg(test)]
    pub(crate) fn note_mutated(&self, display_uid: u64, now: Instant) {
        self.note_mutated_all(&[display_uid], now);
    }

    pub(crate) fn note_mutated_all(&self, display_uids: &[u64], now: Instant) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for &uid in display_uids {
            if uid != 0 {
                st.last_resize.insert(uid, now);
                st.mutated.insert(uid);
            }
        }
    }

    /// Revalidates idle ownership under the host-wide transaction lock and restores
    /// mutated displays if no native or browser watcher remains.
    pub(crate) fn restore_if_idle(&self, platform: &Arc<dyn Platform>) -> bool {
        let _tx = self.lock_tx();
        if !self.can_restore_idle() {
            return false;
        }
        let can_touch = |uid: u64| self.can_touch_uid_idle(uid);
        match platform.restore_displays(
            self.journal.as_ref(),
            self.require_resizable_on_restore(),
            self.extra_resizable(),
            &can_touch,
        ) {
            Ok(()) => {
                self.clear_mutated();
                true
            }
            Err(e) => {
                eprintln!("nexa-agent: display restore failed: {e}");
                false
            }
        }
    }

    pub(crate) fn clear_mutated(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.mutated.clear();
    }

    pub(crate) fn has_mutated(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mutated
            .is_empty()
    }

    /// Returns `true` if `session_id` (with `perms_input`) may restore mutated virtual
    /// displays mid-session (e.g. when turning off `Follow window`): requires at least one
    /// mutated display, zero active browser sessions, and no other session watching any
    /// mutated display.
    pub(crate) fn can_restore_for_session(&self, session_id: u64, perms_input: bool) -> bool {
        if !perms_input {
            return false;
        }
        let browsers = self
            .browser_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |f| f());
        if browsers > 0 {
            return false;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.mutated.is_empty() {
            return false;
        }
        st.mutated.iter().all(|uid| {
            st.watchers
                .get(uid)
                .is_none_or(|set| set.iter().all(|&(sid, _)| sid == session_id))
        })
    }
}

pub struct AgentConfig {
    pub listen: SocketAddr,
    pub device_name: String,
    pub os: Os,
    pub caps: Caps,
    pub timeouts: Timeouts,
    /// Also be reachable by device ID through this signaling server (§4.3).
    pub signal: Option<SignalSetup>,
    pub files: FileSettings,
    /// Announce this host on the LAN over mDNS (§4.11). Never on a loopback address.
    /// Off with `--relay-only`, which must not reveal a direct address.
    pub lan_discovery: bool,
    /// Also let web browsers connect: serve the page, signaling and WebRTC on this TCP
    /// address (`nexa-web`). Off unless set.
    pub web: Option<SocketAddr>,
    /// The page's certificate. Without one the page is served over plain HTTP, which
    /// only tests should do.
    pub web_tls: Option<nexa_web::WebTls>,
    /// A fixed password viewers and browsers may use instead of the one-time code. It
    /// lets in with everything, without asking.
    pub password: Option<Arc<nexa_auth::HostPassword>>,
    /// Put the one-time code to the person too (`AccessPolicy::code_asks`). Off in the
    /// app: the code lets in with everything.
    pub code_asks: bool,
    /// Whether secret logins (password or one-time code) may automatically grant shell
    /// (`terminal`) access (`AccessPolicy::allow_terminal`). Off in `--consent unattended`.
    pub allow_terminal: bool,
    /// Virtual-display OS resolution matching policy & crash-restore journal settings.
    pub display_resize: DisplayResizeConfig,
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("cannot listen on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error("could not describe the display: {0}")]
    Screen(String),
}

/// How many people may be connected at once, from apps and browsers together. Each
/// has a capture and an encoder of its own.
pub(crate) const MAX_SESSIONS: usize = 4;

struct ActiveSession {
    id: u64,
    info: SessionInfo,
    stop: watch::Sender<Option<CloseReason>>,
    done: watch::Receiver<bool>,
    /// Present while the session runs and only if it was granted `file`.
    files: session::FileSlot,
}

pub(crate) struct Shared {
    pub(crate) env: Arc<SessionEnv>,
    pub(crate) host: HostConfig,
    pub(crate) server_config: quinn::ServerConfig,
    pub(crate) signal_status: Mutex<SignalStatus>,
    handshakes: Arc<Semaphore>,
    pub(crate) ui: Arc<dyn AgentUi>,
    code: OneTimeCode,
    shown_code: Mutex<String>,
    /// The sessions running now, oldest first: several people may view and control at
    /// once, each let in on their own.
    slot: Mutex<Vec<ActiveSession>>,
    /// Keeps two accepted connections from the same device replacing each other at once.
    replacing: tokio::sync::Mutex<()>,
    next_id: AtomicU64,
    pub(crate) shutdown: watch::Sender<bool>,
    /// The mDNS announcement, withdrawn on shutdown.
    lan: Mutex<Option<nexa_net::discovery::Advertiser>>,
    /// Browser access, when on.
    web: Mutex<Option<nexa_web::WebGateway>>,
    /// Whether AI agents may connect (docs/MCP.md §4.2): off until the UI or
    /// `--allow-agents` says otherwise.
    allow_agents: Arc<AtomicBool>,
    /// Whether password/code browser logins automatically grant shell access. On by
    /// default; `--consent unattended` disables it unless explicitly opted in.
    pub(crate) allow_browser_terminal: Arc<AtomicBool>,
}

impl Shared {
    /// Runs a session for a browser the signaling server put through, if browsers may
    /// connect at all. Its frames arrive on `rx`; this host's go out on `tx`.
    pub(crate) fn serve_remote_browser(
        &self,
        browser: nexa_web::RemoteBrowser,
        rx: tokio::sync::mpsc::Receiver<String>,
        tx: tokio::sync::mpsc::Sender<String>,
    ) -> bool {
        match self.web.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(gateway) => {
                gateway.serve_remote(browser, rx, tx);
                true
            }
            None => false,
        }
    }

    pub(crate) fn report_code(&self) {
        let code = self.code.current();
        let mut shown = self.shown_code.lock().unwrap_or_else(|e| e.into_inner());
        if *shown != *code.as_str() {
            shown.clear();
            shown.push_str(code.as_str());
            drop(shown);
            self.ui.event(AgentEvent::CodeChanged(code.to_string()));
        }
    }

    pub(crate) fn session_active(&self) -> bool {
        !self
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Sessions running now, from apps and browsers together.
    pub(crate) fn session_count(&self) -> usize {
        let native = self.slot.lock().unwrap_or_else(|e| e.into_inner()).len();
        let browsers = self
            .web
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |w| w.active_count());
        native + browsers
    }

    /// No room for another person. `peer` coming back to replace its own session (§4.4
    /// reconnect, the old connection not yet timed out here) always fits.
    pub(crate) fn full_for(&self, peer: Option<&nexa_auth::DevicePublicKey>) -> bool {
        let returning = peer.is_some_and(|p| {
            let key = p.to_hex();
            self.slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|a| a.info.device_key == key)
        });
        !returning && self.session_count() >= MAX_SESSIONS
    }

    fn end_active(&self, reason: CloseReason) {
        self.end_active_if(reason, |_| true);
    }

    fn end_active_if(&self, reason: CloseReason, f: impl Fn(&SessionInfo) -> bool) {
        let slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        for active in slot.iter().filter(|a| f(&a.info)) {
            let _ = active.stop.send(Some(reason));
        }
    }

    fn store(&self) -> std::sync::MutexGuard<'_, PairingStore> {
        self.host.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds the new session beside the others. The same device's old session, if it
    /// is still here (a reconnect), is ended and waited for first.
    async fn take_slot(
        &self,
        info: SessionInfo,
        stop: watch::Sender<Option<CloseReason>>,
        files: session::FileSlot,
    ) -> watch::Sender<bool> {
        let _guard = self.replacing.lock().await;
        let old: Vec<ActiveSession> = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            let (same, others) = std::mem::take(&mut *slot)
                .into_iter()
                .partition(|a| a.info.device_key == info.device_key);
            *slot = others;
            same
        };
        for old in old {
            let _ = old.stop.send(Some(CloseReason::Replaced));
            let mut done = old.done;
            let _ = tokio::time::timeout(REPLACE_WAIT, done.wait_for(|d| *d)).await;
        }
        let (done_tx, done_rx) = watch::channel(false);
        self.slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ActiveSession {
                id: info.id,
                info,
                stop,
                done: done_rx,
                files,
            });
        done_tx
    }

    fn clear_slot(&self, id: u64) {
        self.slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s.id != id);
    }
}

/// A running agent. Dropping it does not stop it; call [`Agent::shutdown`].
pub struct Agent {
    shared: Arc<Shared>,
    name: String,
    local: SocketAddr,
    done: watch::Receiver<bool>,
    focus: watch::Sender<Option<FocusContext>>,
}

impl Agent {
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn device_id(&self) -> DeviceId {
        self.shared.host.me.device_id()
    }

    pub fn public_key(&self) -> DevicePublicKey {
        self.shared.host.me
    }

    /// Reachability by ID: state, and this device's ID while registered.
    pub fn signal_status(&self) -> SignalStatus {
        self.shared
            .signal_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn session_active(&self) -> bool {
        self.shared.session_active()
    }

    /// The oldest running (or starting) session from an app, as shown to the person at
    /// the host.
    pub fn active_session(&self) -> Option<SessionInfo> {
        self.active_sessions().into_iter().next()
    }

    /// Every running session from an app, oldest first.
    pub fn active_sessions(&self) -> Vec<SessionInfo> {
        let slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.iter().map(|s| s.info.clone()).collect()
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Whether input could be granted right now (macOS: Accessibility).
    pub fn input_available(&self) -> bool {
        self.shared.env.platform.input_available()
    }

    /// Lets AI agents connect, or not (docs/MCP.md §4.2). Off when the agent starts.
    /// Sessions already running are not ended by turning it off.
    pub fn set_allow_agents(&self, allow: bool) {
        self.shared.allow_agents.store(allow, Relaxed);
    }

    pub fn set_allow_browser_terminal(&self, allow: bool) {
        self.shared.allow_browser_terminal.store(allow, Relaxed);
    }

    /// Constrains direct browser WebRTC ICE-lite UDP sockets to an inclusive port range.
    pub fn set_web_udp_range(&self, range: Option<(u16, u16)>) {
        if let Some(web) = self.shared.web.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            web.set_udp_port_range(range);
        }
    }

    pub fn allow_agents(&self) -> bool {
        self.shared.allow_agents.load(Relaxed)
    }

    pub fn pairings(&self) -> Vec<PairingRecord> {
        self.shared.store().records().to_vec()
    }

    /// Forgets a paired device and ends its session if it has one.
    pub fn revoke_pairing(&self, key: &DevicePublicKey) -> Result<bool, String> {
        let removed = self.shared.store().revoke(key).map_err(|e| e.to_string())?;
        let hex = key.to_hex();
        self.shared
            .end_active_if(CloseReason::HostEnded, |s| s.device_key == hex);
        Ok(removed)
    }

    /// Narrows what a paired device may do: `unattended` can only be switched off and
    /// permissions only removed. Widening needs the consent prompt. Returns false if
    /// the device is not paired. A running session that now has more than allowed
    /// is ended.
    pub fn restrict_pairing(
        &self,
        key: &DevicePublicKey,
        unattended: bool,
        perms: Perms,
    ) -> Result<bool, String> {
        let narrowed = {
            let mut store = self.shared.store();
            let Some(current) = store.pinned(key).map(|p| p.record().clone()) else {
                return Ok(false);
            };
            if unattended && !current.unattended {
                return Err(
                    "connecting without asking can only be turned on when allowing a connection"
                        .into(),
                );
            }
            let c = current.perms;
            let narrowed = Perms {
                view: c.view && perms.view,
                input: c.input && perms.input,
                clipboard: c.clipboard && perms.clipboard,
                file: c.file && perms.file,
                audio: c.audio && perms.audio,
                terminal: c.terminal && perms.terminal,
            };
            store.set_perms(key, narrowed).map_err(|e| e.to_string())?;
            store
                .set_unattended(key, unattended)
                .map_err(|e| e.to_string())?;
            narrowed
        };
        let hex = key.to_hex();
        self.shared.end_active_if(CloseReason::HostEnded, |s| {
            s.device_key == hex
                && ((s.perms.view && !narrowed.view)
                    || (s.perms.input && !narrowed.input)
                    || (s.perms.clipboard && !narrowed.clipboard)
                    || (s.perms.file && !narrowed.file)
                    || (s.perms.audio && !narrowed.audio)
                    || (s.perms.terminal && !narrowed.terminal))
        });
        Ok(true)
    }

    /// The code to display to the person at the host.
    pub fn current_code(&self) -> Zeroizing<String> {
        self.shared.code.current()
    }

    /// Replaces the code, ending any exchange that used the old one.
    pub fn rotate_code(&self) {
        self.shared.code.rotate();
        self.shared.report_code();
    }

    /// The newest session that may transfer files: files dropped on the banner go to it.
    fn transfers(&self) -> Option<nexa_session::transfer::Transfers> {
        let slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.iter().rev().find_map(|active| {
            active
                .files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    }

    /// Sends files from this Mac to the viewer: the person at the host dropped them
    /// on the banner. Refused unless the running session was granted `file`.
    pub fn send_files(&self, paths: Vec<std::path::PathBuf>) -> Result<Vec<u64>, String> {
        const MAX_FILES: usize = 100;
        if paths.is_empty() || paths.len() > MAX_FILES {
            return Err(format!("send between 1 and {MAX_FILES} files at a time"));
        }
        if paths.iter().any(|p| !p.is_absolute()) {
            return Err("file paths must be absolute".into());
        }
        let transfers = self
            .transfers()
            .ok_or("no running session may transfer files")?;
        Ok(paths.into_iter().map(|p| transfers.send_file(p)).collect())
    }

    /// Stops a transfer of the running session.
    pub fn cancel_transfer(&self, id: u64) -> bool {
        self.transfers().is_some_and(|t| t.cancel(id))
    }

    /// Accepts or declines a large incoming file of the running session.
    pub fn answer_transfer(&self, id: u64, accept: bool) -> bool {
        self.transfers().is_some_and(|t| t.answer(id, accept))
    }

    /// Ends one person's session, from an app or a browser; [`Agent::disconnect`] ends
    /// them all.
    pub fn disconnect_session(&self, id: u64) {
        if let Some(browser) = crate::web::browser_session(id) {
            if let Some(web) = self
                .shared
                .web
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                web.disconnect_one(browser);
            }
            return;
        }
        self.shared
            .end_active_if(CloseReason::HostEnded, |s| s.id == id);
    }

    /// The host's way out: ends every running session, native or browser.
    pub fn disconnect(&self) {
        self.shared.end_active(CloseReason::HostEnded);
        if let Some(web) = self
            .shared
            .web
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            web.disconnect();
        }
    }

    /// Whether viewers may use a fixed password as well as the one-time code.
    pub fn has_password(&self) -> bool {
        self.shared.host.secrets.password.is_some()
    }

    /// SHA-256 of the page's certificate (`AB:CD:…`) and whether it is the person's own,
    /// when browsers are served HTTPS.
    pub fn web_certificate(&self) -> Option<(String, bool)> {
        self.shared
            .web
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|w| w.tls().map(|t| (t.fingerprint_text(), t.custom)))
    }

    /// Where browsers connect, when browser access is on.
    pub fn web_addr(&self) -> Option<SocketAddr> {
        self.shared
            .web
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|w| w.local_addr())
    }

    /// Feeds the frontmost-application context to whichever session is running.
    pub fn set_focus(&self, focus: FocusContext) {
        self.focus.send_replace(Some(focus));
    }

    /// Stops listening and ends the session.
    pub fn shutdown(&self) {
        // First, so viewers stop listing a host that is going away.
        drop(
            self.shared
                .lan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
        let _ = self.shared.shutdown.send(true);
        self.shared.end_active(CloseReason::Shutdown);
        // Dropping the gateway stops accepting and ends a browser session.
        drop(
            self.shared
                .web
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
        if self.shared.env.display_resize.has_mutated() {
            let _tx = self.shared.env.display_resize.lock_tx();
            let require_resizable = self.shared.env.display_resize.require_resizable_on_restore();
            let can_touch = |_uid: u64| true;
            if self
                .shared
                .env
                .platform
                .restore_displays(
                    self.shared.env.display_resize.journal.as_ref(),
                    require_resizable,
                    self.shared.env.display_resize.extra_resizable(),
                    &can_touch,
                )
                .is_ok()
            {
                self.shared.env.display_resize.clear_mutated();
            }
        }
    }

    /// Completes once the agent has shut down and closed its session.
    pub async fn wait(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|d| *d).await;
    }
}

/// Binds the UDP port and starts accepting. Must run inside a multi-threaded tokio runtime.
pub async fn start(
    config: AgentConfig,
    identity: DeviceIdentity,
    store: PairingStore,
    platform: Arc<dyn Platform>,
    ui: Arc<dyn AgentUi>,
) -> Result<Agent, AgentError> {
    // §9.2: anyone may complete the TLS handshake; nothing is granted by doing so.
    let server = server_config(&identity, PeerPolicy::AcceptUnknown)?;
    let identity = Arc::new(identity);
    let socket = bind_media_socket(config.listen).map_err(|source| AgentError::Bind {
        addr: config.listen,
        source,
    })?;
    let endpoint = Endpoint::new(
        EndpointConfig::default(),
        Some(server.clone()),
        socket,
        Arc::new(TokioRuntime),
    )
    .map_err(|source| AgentError::Bind {
        addr: config.listen,
        source,
    })?;
    let local = endpoint.local_addr().map_err(|source| AgentError::Bind {
        addr: config.listen,
        source,
    })?;

    // There must be something to share before anyone is invited to look.
    platform.screen().map_err(AgentError::Screen)?;
    let web = config.web;
    let web_tls = config.web_tls;
    let password = config.password;
    // One count of password guesses, whether they come from apps or browsers.
    let password_guard = nexa_auth::PasswordGuard::default();
    let (focus_tx, focus_rx) = watch::channel(None);
    let code = OneTimeCode::generate();
    let allow_agents = Arc::new(AtomicBool::new(false));
    let allow_browser_terminal = Arc::new(AtomicBool::new(true));
    let (shutdown, _) = watch::channel(false);
    let initial_mpix = if !platform.hardware_encoder_active() {
        platform
            .sw_profile()
            .map(|p| p.host_mpix_per_sec)
            .unwrap_or(62)
    } else {
        250
    };
    let budget = Arc::new(nexa_session::budget::EncodeBudget::new(initial_mpix));
    let mut caps = config.caps;
    if caps.max_streams == 0 {
        caps.max_streams = nexa_wire::control::DEFAULT_MAX_STREAMS;
    }
    let display_resize = Arc::new(DisplayResizeGuard::new(config.display_resize));
    if display_resize.config.policy != nexa_media::display_mode::DisplayResizePolicy::Never
        && let Some(ref journal) = display_resize.journal
    {
        let _tx = display_resize.lock_tx();
        match nexa_user::as_user(|| journal.load_checked()) {
            Ok(entries) if !entries.is_empty() => {
                let can_touch = |_uid: u64| true;
                if let Err(e) = platform.restore_displays(
                    Some(journal),
                    display_resize.require_resizable_on_restore(),
                    display_resize.extra_resizable(),
                    &can_touch,
                ) {
                    eprintln!("nexa-agent: display-restore replay deferred: {e}");
                } else {
                    eprintln!("nexa-agent: restored display mode from crash-recovery journal");
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("nexa-agent: display-restore journal unreadable (retained): {e}");
            }
        }
    }
    let env = Arc::new(SessionEnv {
        platform: platform.clone(),
        ui: ui.clone(),
        focus: focus_rx,
        caps: caps.clone(),
        device: nexa_clip::DeviceId(*identity.device_id().as_bytes()),
        files: config.files.clone(),
        shell: crate::shell::login_shell(),
        budget,
        display_resize: display_resize.clone(),
    });
    let signal_setup = config.signal.clone();
    let shared = Arc::new(Shared {
        env,
        server_config: server,
        signal_status: Mutex::new(SignalStatus::default()),
        handshakes: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
        host: HostConfig {
            me: identity.public_key(),
            store: Arc::new(Mutex::new(store)),
            secrets: HostSecrets {
                code: code.clone(),
                password: password.clone().map(|p| (p, password_guard.clone())),
            },
            policy: AccessPolicy {
                code_asks: config.code_asks,
                allow_terminal: config.allow_terminal,
                ..AccessPolicy::default()
            },
            consent: ui.clone(),
            limiter: PairLimiter::default(),
            input_available: {
                let platform = platform.clone();
                Arc::new(move || platform.input_available())
            },
            allow_agents: {
                let allow = allow_agents.clone();
                Arc::new(move || allow.load(Relaxed))
            },
            caps,
            os: config.os,
            host_name: config.device_name.clone(),
            displays: {
                let platform = platform.clone();
                let guard = display_resize.clone();
                Arc::new(move || describe_displays_with_guard(&*platform, Some(&guard)))
            },
            timeouts: config.timeouts,
        },
        ui: ui.clone(),
        code,
        shown_code: Mutex::new(String::new()),
        slot: Mutex::new(Vec::new()),
        replacing: tokio::sync::Mutex::new(()),
        next_id: AtomicU64::new(1),
        shutdown,
        lan: Mutex::new(None),
        web: Mutex::new(None),
        allow_agents,
        allow_browser_terminal,
    });

    ui.event(AgentEvent::Listening(local));
    if config.lan_discovery && !local.ip().is_loopback() {
        let advert = nexa_net::discovery::Advert {
            id: identity.device_id().to_string(),
            name: config.device_name.clone(),
            os: os_label(config.os).into(),
            port: local.port(),
            ip: Some(local.ip()).filter(|ip| !ip.is_unspecified()),
        };
        match nexa_net::discovery::Advertiser::start(&advert) {
            Ok(a) => *shared.lan.lock().unwrap_or_else(|e| e.into_inner()) = Some(a),
            Err(e) => ui.event(AgentEvent::Warning(format!(
                "not announced on the local network: {e}"
            ))),
        }
    }
    if let Some(addr) = web {
        let host = Arc::new(crate::web::AgentWeb {
            platform: platform.clone(),
            ui: ui.clone(),
            shared: Arc::downgrade(&shared),
        });
        match nexa_web::WebGateway::bind(
            addr,
            host,
            shared.code.clone(),
            nexa_web::WebConfig {
                name: config.device_name.clone(),
                ..Default::default()
            },
            web_tls,
        )
        .await
        {
            Ok(g) => {
                g.set_password(password.clone().map(|p| (p, password_guard.clone())));
                *shared.web.lock().unwrap_or_else(|e| e.into_inner()) = Some(g);
                let weak_shared = Arc::downgrade(&shared);
                shared.env.display_resize.set_browser_counter(Arc::new(move || {
                    weak_shared
                        .upgrade()
                        .and_then(|s| {
                            s.web
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(|w| w.active_count())
                        })
                        .unwrap_or(0)
                }));
            }
            Err(e) => ui.event(AgentEvent::Warning(format!(
                "browser access is off: cannot listen on {addr}: {e}"
            ))),
        }
    }
    shared.report_code();
    let (done_tx, done) = watch::channel(false);
    tokio::spawn(accept_loop(endpoint, shared.clone(), done_tx));
    if let Some(setup) = signal_setup {
        let keys = Arc::new(SignalKeys::new(identity.clone()));
        tokio::spawn(crate::signal::run(shared.clone(), setup, keys));
    }
    Ok(Agent {
        shared,
        name: config.device_name,
        local,
        done,
        focus: focus_tx,
    })
}

fn os_label(os: Os) -> &'static str {
    match os {
        Os::Macos => "macos",
        Os::Windows => "windows",
        Os::Linux => "linux",
        Os::Unknown => "",
    }
}

/// `SessionAccept.displays` (§3.4, §3.6): `id` is the index a viewer asks for,
/// `x`/`y` the origin in points (so the layout can be drawn), `w`/`h` pixels.
pub(crate) fn describe_displays_with_guard(
    platform: &dyn Platform,
    guard: Option<&DisplayResizeGuard>,
) -> Vec<Display> {
    let mut list = platform.displays().unwrap_or_default();
    crate::disambiguate_display_uids(&mut list);
    list.into_iter()
        .enumerate()
        .take(usize::from(u8::MAX))
        .map(|(i, s)| {
            let resizable = guard.map_or(s.resizable, |g| g.is_display_resizable(&s));
            let scale_x100 = if s.scale_x100 > 0 { s.scale_x100 } else { 100 };
            Display {
                id: i as u32,
                x: s.origin_points.0.round() as i32,
                y: s.origin_points.1.round() as i32,
                w: s.size_pixels.0,
                h: s.size_pixels.1,
                name: s.name,
                refresh_hz: s.refresh_hz,
                uid: s.uid,
                resizable,
                scale_x100,
            }
        })
        .collect()
}

async fn accept_loop(endpoint: Endpoint, shared: Arc<Shared>, done: watch::Sender<bool>) {
    let limit = shared.handshakes.clone();
    let mut shutdown = shared.shutdown.subscribe();
    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            _ = shutdown.wait_for(|s| *s) => None,
        };
        let Some(incoming) = incoming else { break };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            // A dual-stack listener reports IPv4 peers as ::ffff:a.b.c.d.
            let remote = nexa_net::vsock::canonical(incoming.remote_address());
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    shared.ui.event(AgentEvent::ConnectionFailed {
                        remote,
                        reason: e.to_string(),
                    });
                    return;
                }
            };
            let remote = nexa_net::vsock::canonical(conn.remote_address());
            handle_connection(conn, shared, permit, remote, remote.ip(), None).await;
        });
    }
    endpoint.close(0u32.into(), b"agent stopped");
    // Let the session finish and the close frame leave.
    while shared.session_active() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = tokio::time::timeout(CLOSE_LINGER, endpoint.wait_idle()).await;
    let _ = done.send(true);
}

/// A connection that came through the rendezvous (§4.3). From here on it is
/// treated exactly like one accepted on the listening address.
pub(crate) async fn serve_connection(
    conn: Connection,
    shared: Arc<Shared>,
    remote: SocketAddr,
    origin: IpAddr,
    link: Option<Arc<Link>>,
) {
    let Ok(permit) = shared.handshakes.clone().try_acquire_owned() else {
        conn.close(1u32.into(), b"busy");
        return;
    };
    handle_connection(conn, shared, permit, remote, origin, link).await;
}

async fn handle_connection(
    conn: Connection,
    shared: Arc<Shared>,
    permit: tokio::sync::OwnedSemaphorePermit,
    remote: SocketAddr,
    origin: IpAddr,
    link: Option<Arc<Link>>,
) {
    // Up to MAX_SESSIONS people at once, from apps and browsers together.
    let peer = nexa_auth::peer_public_key(&conn).ok();
    if shared.full_for(peer.as_ref()) {
        shared.ui.event(AgentEvent::ConnectionFailed {
            remote,
            reason: format!("{MAX_SESSIONS} people are already connected"),
        });
        conn.close(1u32.into(), b"busy");
        drop(permit);
        return;
    }
    // Nobody is taken over: a newcomer joins the others, and is asked about as usual.
    let result = host_handshake_from(&conn, &shared.host, &|| false, remote, origin).await;
    shared.report_code();
    let accepted = match result {
        Ok(a) => a,
        Err(e) => {
            shared.ui.event(AgentEvent::ConnectionFailed {
                remote,
                reason: e.to_string(),
            });
            conn.close(1u32.into(), b"refused");
            return;
        }
    };
    drop(permit);
    if *shared.shutdown.borrow() {
        conn.close(1u32.into(), b"shutting down");
        return;
    }
    run_session(conn, accepted, shared, remote, link).await;
}

async fn run_session(
    conn: Connection,
    accepted: HostAccepted,
    shared: Arc<Shared>,
    remote: SocketAddr,
    link: Option<Arc<Link>>,
) {
    let id = shared.next_id.fetch_add(1, Relaxed);
    let (stop_tx, stop_rx) = watch::channel(None);
    let info = SessionInfo {
        id,
        device_name: accepted.device_name.clone(),
        device_id: accepted.peer.device_id().to_string(),
        device_key: accepted.peer.to_hex(),
        remote,
        perms: accepted.perms.clone(),
        agent: accepted.agent,
    };
    let files = session::FileSlot::default();
    let done = shared.take_slot(info.clone(), stop_tx, files.clone()).await;
    if let Some(warning) = accepted.warning.clone() {
        shared.ui.event(AgentEvent::Warning(format!(
            "could not save the device: {warning}"
        )));
    }
    let device_name = info.device_name.clone();
    let reason = session::run(
        conn,
        accepted,
        shared.env.clone(),
        stop_rx,
        info,
        link,
        files,
    )
    .await;
    shared.clear_slot(id);
    let _ = done.send(true);
    shared.ui.event(AgentEvent::SessionEnded {
        id,
        device_name,
        reason,
    });
}
