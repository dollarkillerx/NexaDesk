//! Pure-Rust Wayland `ext-data-control-v1` clipboard transport for modern tiling
//! and standalone Wayland compositors (Hyprland, Sway, Niri, COSMIC, LabWC).
//!
//! Enforces the same security invariants as Mutter/Portal clipboard:
//! - Inspects sensitive MIME markers (`x-kde-passwordManagerHint`, etc.) BEFORE
//!   issuing `offer.receive()` or announcing content.
//! - Suppresses own `MIME_OWNER` echo loops.
//! - Uses a dedicated `synthetic_text` slot without clobbering `owned`.
//! - Performs bounded non-blocking pipe reads/writes (`MAX_READ_BYTES` = 32 MiB)
//!   off the Wayland dispatch loop so slow/malicious peers cannot stall events.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
    mpsc::{self, Receiver, Sender},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};

use crate::{ClipError, ClipKind, FormatInfo, LocalSnapshot, Result};

use super::linux::{
    ClipState, MAX_READ_BYTES, MIME_OWNER, MIME_SYNTHETIC, canonicalize, is_sensitive_mimes,
    lookup_served_payload, pick_mime, read_fd_bounded, write_fd_bounded,
};

pub(crate) enum ClipCmd {
    SetSelection {
        mimes: Vec<String>,
        reply: Sender<Result<()>>,
    },
    ReadMime {
        mime: String,
        reply: Sender<Result<OwnedFd>>,
    },
    Stop,
}

pub(crate) struct ExtDataControlHandle {
    pub(crate) cmd_tx: Sender<ClipCmd>,
    wake_write: OwnedFd,
}

impl ExtDataControlHandle {
    pub(crate) fn wake(&self) {
        let b = [1u8; 1];
        unsafe {
            let _ = libc::write(self.wake_write.as_raw_fd(), b.as_ptr().cast(), 1);
        }
    }

    pub(crate) fn set_selection(&self, mimes: Vec<String>) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(ClipCmd::SetSelection { mimes, reply: tx })
            .map_err(|_| ClipError::Busy)?;
        self.wake();
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| ClipError::Busy)?
    }

    pub(crate) fn read_mime(&self, mime: &str) -> Result<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(ClipCmd::ReadMime {
                mime: mime.to_owned(),
                reply: tx,
            })
            .map_err(|_| ClipError::Busy)?;
        self.wake();
        let read_fd = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| ClipError::Busy)??;
        let file = std::fs::File::from(read_fd);
        read_fd_bounded(file, MAX_READ_BYTES, Duration::from_secs(3)).map_err(|_| ClipError::Busy)
    }

    pub(crate) fn stop(&self) {
        let _ = self.cmd_tx.send(ClipCmd::Stop);
        self.wake();
    }
}

fn make_nonblocking_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn connect_wayland(display_override: Option<&str>) -> std::io::Result<Connection> {
    if let Some(name) = display_override.filter(|s| !s.trim().is_empty()) {
        let p = Path::new(name);
        let path = if p.is_absolute() {
            p.to_path_buf()
        } else {
            let rt = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "XDG_RUNTIME_DIR unset")
            })?;
            PathBuf::from(rt).join(p)
        };
        let stream = UnixStream::connect(path)?;
        return Connection::from_socket(stream).map_err(std::io::Error::other);
    }
    Connection::connect_to_env().map_err(std::io::Error::other)
}

struct PendingSnapshot {
    mimes: Vec<String>,
    pipes: Vec<(ClipKind, OwnedFd)>,
}

struct WlClipState {
    mgr: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    active_source: Option<ext_data_control_source_v1::ExtDataControlSourceV1>,
    /// Offers introduced via `data_offer` before `selection` promotes one of them.
    pending_offers: HashMap<wayland_client::backend::ObjectId, Vec<String>>,
    /// Currently active compositor selection offer.
    current_offer: Option<(ext_data_control_offer_v1::ExtDataControlOfferV1, Vec<String>)>,
    /// Snapshots awaiting async pipe drain after `conn.flush()`.
    pending_snapshots: Vec<PendingSnapshot>,
    finished: bool,
    shared: Arc<Mutex<ClipState>>,
}

impl WlClipState {
    fn new(shared: Arc<Mutex<ClipState>>) -> Self {
        Self {
            mgr: None,
            seat: None,
            device: None,
            active_source: None,
            pending_offers: HashMap::new(),
            current_offer: None,
            pending_snapshots: Vec::new(),
            finished: false,
            shared,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlClipState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "ext_data_control_manager_v1" => {
                    state.mgr = Some(
                        registry.bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(
                        name,
                        version.min(7),
                        qh,
                        (),
                    ));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WlClipState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for WlClipState {
    fn event(
        _state: &mut Self,
        _proxy: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _event: ext_data_control_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WlClipState {
    fn event(
        state: &mut Self,
        proxy: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state
                .pending_offers
                .entry(proxy.id())
                .or_default()
                .push(mime_type);
        }
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WlClipState {
    fn event(
        state: &mut Self,
        _proxy: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.pending_offers.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                if let Some((prev, _)) = state.current_offer.take() {
                    prev.destroy();
                }
                let Some(offer) = id else {
                    let mut g = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.remote_mimes.clear();
                    return;
                };
                let mimes = state.pending_offers.remove(&offer.id()).unwrap_or_default();
                if mimes.iter().any(|m| m == MIME_OWNER) {
                    // Own selection echo: keep offer destroyed so we don't leak handles.
                    offer.destroy();
                    return;
                }

                // Check sensitive MIME markers BEFORE issuing offer.receive() or reading bytes.
                let sensitive = is_sensitive_mimes(&mimes);
                if sensitive {
                    let mut g = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.remote_mimes = mimes.clone();
                    g.pending_local = Some(LocalSnapshot {
                        formats: Vec::new(),
                        data: Vec::new(),
                        owner_marker: false,
                        sensitive: true,
                    });
                    state.current_offer = Some((offer, mimes));
                    return;
                }

                // Queue non-blocking receive pipes; caller flushes Wayland socket and spawns
                // a bounded reader thread so we never block the Wayland event loop.
                let mut pipes = Vec::new();
                for kind in [ClipKind::Text, ClipKind::Html, ClipKind::Png] {
                    if let Some(mime) = pick_mime(kind, &mimes)
                        && let Ok((read_fd, write_fd)) = make_nonblocking_pipe()
                    {
                        offer.receive(mime.to_owned(), write_fd.as_fd());
                        // Drop write_fd immediately so reader sees EOF when source closes its copy.
                        drop(write_fd);
                        pipes.push((kind, read_fd));
                    }
                }
                {
                    let mut g = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.remote_mimes = mimes.clone();
                }
                if !pipes.is_empty() {
                    state.pending_snapshots.push(PendingSnapshot {
                        mimes: mimes.clone(),
                        pipes,
                    });
                }
                state.current_offer = Some((offer, mimes));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                // We sync regular clipboard only; destroy primary selection offers immediately
                // to avoid leaking protocol objects.
                if let Some(offer) = id {
                    state.pending_offers.remove(&offer.id());
                    offer.destroy();
                }
            }
            ext_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WlClipState, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, ()> for WlClipState {
    fn event(
        state: &mut Self,
        proxy: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let payload = {
                    let g = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    lookup_served_payload(&g, &mime_type)
                };
                let shared = Arc::clone(&state.shared);
                // Write off-thread with a bounded timeout so a stalled paste receiver
                // cannot block Wayland clipboard events.
                let _ = thread::Builder::new()
                    .name("ext-clip-send".into())
                    .spawn(move || {
                        if let Some(bytes) = payload {
                            let file = std::fs::File::from(fd);
                            let ok = write_fd_bounded(file, &bytes, Duration::from_secs(3));
                            if ok && mime_type != MIME_OWNER && mime_type != MIME_SYNTHETIC {
                                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                                g.transfer_done_seq = g.transfer_done_seq.wrapping_add(1);
                            }
                        }
                    });
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if state
                    .active_source
                    .as_ref()
                    .is_some_and(|s| s.id() == proxy.id())
                {
                    state.active_source = None;
                }
                proxy.destroy();
            }
            _ => {}
        }
    }
}

fn spawn_snapshot_reader(snap: PendingSnapshot, shared: Arc<Mutex<ClipState>>) {
    let _ = thread::Builder::new()
        .name("ext-clip-read".into())
        .spawn(move || {
            let mut formats = Vec::new();
            let mut data = Vec::new();
            for (kind, read_fd) in snap.pipes {
                let file = std::fs::File::from(read_fd);
                if let Ok(raw) = read_fd_bounded(file, MAX_READ_BYTES, Duration::from_secs(3)) {
                    let canon = canonicalize(kind, raw);
                    if !canon.is_empty() {
                        formats.push(FormatInfo::of(kind, &canon));
                        data.push((kind, Bytes::from(canon)));
                    }
                }
            }
            if !formats.is_empty() {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                // Only publish if remote selection has not moved on to different MIMEs.
                if g.remote_mimes == snap.mimes {
                    g.pending_local = Some(LocalSnapshot {
                        formats,
                        data,
                        owner_marker: false,
                        sensitive: false,
                    });
                }
            }
        });
}

pub(crate) fn start_ext_data_control(
    wayland_display: Option<String>,
    shared: Arc<Mutex<ClipState>>,
    stop: Arc<AtomicBool>,
) -> Result<(ExtDataControlHandle, JoinHandle<()>)> {
    let (wake_read, wake_write) = make_nonblocking_pipe().map_err(|_| ClipError::Busy)?;
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClipCmd>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

    let thread = thread::Builder::new()
        .name("ext-clip".into())
        .spawn(move || {
            run_ext_clip_loop(
                wayland_display,
                shared,
                stop,
                cmd_rx,
                wake_read,
                ready_tx,
            );
        })
        .map_err(|_| ClipError::Busy)?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok((ExtDataControlHandle { cmd_tx, wake_write }, thread)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(ClipError::Busy)
        }
    }
}

fn run_ext_clip_loop(
    wayland_display: Option<String>,
    shared: Arc<Mutex<ClipState>>,
    stop: Arc<AtomicBool>,
    cmd_rx: Receiver<ClipCmd>,
    wake_read: OwnedFd,
    ready_tx: Sender<Result<()>>,
) {
    let Ok(conn) = connect_wayland(wayland_display.as_deref()) else {
        let _ = ready_tx.send(Err(ClipError::Busy));
        return;
    };

    let mut queue = conn.new_event_queue::<WlClipState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = WlClipState::new(Arc::clone(&shared));
    if queue.roundtrip(&mut state).is_err() {
        let _ = ready_tx.send(Err(ClipError::Busy));
        return;
    }

    let (Some(mgr), Some(seat)) = (state.mgr.clone(), state.seat.clone()) else {
        let _ = ready_tx.send(Err(ClipError::Busy));
        return;
    };
    let device = mgr.get_data_device(&seat, &qh, ());
    state.device = Some(device);

    // Receive initial Selection event (if any) before marking ready.
    if queue.roundtrip(&mut state).is_err() {
        let _ = ready_tx.send(Err(ClipError::Busy));
        return;
    }
    let _ = conn.flush();
    for snap in state.pending_snapshots.drain(..) {
        spawn_snapshot_reader(snap, Arc::clone(&shared));
    }
    let _ = ready_tx.send(Ok(()));

    while !stop.load(Relaxed) && !state.finished {
        // Drain pending commands.
        let mut quit = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ClipCmd::SetSelection { mimes, reply } => {
                    if let Some(ref dev) = state.device {
                        let source = mgr.create_data_source(&qh, ());
                        for m in mimes {
                            source.offer(m);
                        }
                        dev.set_selection(Some(&source));
                        if let Some(old) = state.active_source.replace(source) {
                            old.destroy();
                        }
                        let res = conn.flush().map_err(|_| ClipError::Busy);
                        let _ = reply.send(res);
                    } else {
                        let _ = reply.send(Err(ClipError::Busy));
                    }
                }
                ClipCmd::ReadMime { mime, reply } => {
                    if let Some((ref offer, ref mimes)) = state.current_offer {
                        if is_sensitive_mimes(mimes) {
                            let _ = reply.send(Err(ClipError::NotAvailable(ClipKind::Text)));
                        } else if let Ok((read_fd, write_fd)) = make_nonblocking_pipe() {
                            offer.receive(mime, write_fd.as_fd());
                            drop(write_fd);
                            if conn.flush().is_ok() {
                                let _ = reply.send(Ok(read_fd));
                            } else {
                                let _ = reply.send(Err(ClipError::Busy));
                            }
                        } else {
                            let _ = reply.send(Err(ClipError::Busy));
                        }
                    } else {
                        let _ = reply.send(Err(ClipError::NotAvailable(ClipKind::Text)));
                    }
                }
                ClipCmd::Stop => {
                    quit = true;
                    break;
                }
            }
        }
        if quit {
            break;
        }

        if queue.dispatch_pending(&mut state).is_err() || conn.flush().is_err() {
            break;
        }
        for snap in state.pending_snapshots.drain(..) {
            spawn_snapshot_reader(snap, Arc::clone(&shared));
        }

        if let Some(guard) = conn.prepare_read() {
            let mut pfds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 100) };
            if rc > 0 {
                if (pfds[1].revents & libc::POLLIN) != 0 {
                    let mut drain = [0u8; 64];
                    loop {
                        let n = unsafe {
                            libc::read(
                                wake_read.as_raw_fd(),
                                drain.as_mut_ptr().cast(),
                                drain.len(),
                            )
                        };
                        if n <= 0 {
                            break;
                        }
                    }
                }
                if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                } else {
                    drop(guard);
                }
            } else if rc < 0 {
                let err = std::io::Error::last_os_error();
                drop(guard);
                if err.kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            } else {
                drop(guard);
            }
        }

        if queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        if !state.pending_snapshots.is_empty() {
            let _ = conn.flush();
            for snap in state.pending_snapshots.drain(..) {
                spawn_snapshot_reader(snap, Arc::clone(&shared));
            }
        }
    }

    if let Some((offer, _)) = state.current_offer.take() {
        offer.destroy();
    }
    if let Some(src) = state.active_source.take() {
        src.destroy();
    }
    if let Some(dev) = state.device.take() {
        dev.destroy();
    }
    let _ = conn.flush();
}
