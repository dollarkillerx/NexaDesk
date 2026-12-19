//! PipeWire video capture + `Fanout` sharing + `SPA_META_Cursor` / `SPA_META_VideoDamage`.
//!
//! Copies pixels out of each `pw_buffer` into an owned `Arc<BgraFrame>` inside the
//! PipeWire process callback and immediately returns `pw_buffer` so PipeWire's buffer
//! pool never starves across up to 4 concurrent sessions (`Fanout`) and Mutter never
//! overwrites a frame retained for idle refresh.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{
    CaptureConfig, CaptureEvent, CapturedFrame, Capturer, CursorImage, CursorSample, CursorSource,
    DisplayMode, MediaError, NativeImage, Rect, Result, advance_capture_grid,
    fanout::{Fanout, Feed, Source, Update},
    frame::{BgraFrame, FrameBuf, FramePool, GpuSurfaceOps, next_content_epoch},
};

use super::broker::{SessionBroker, StreamBackend, StreamTarget};
use super::dmabuf::{DmaBufDecision, EglCudaImporter, SyncTimelineInfo, decide_dmabuf_mode};
use super::encode::{EncoderKind, probe_report};

#[derive(Clone, Default)]
pub struct SharedCursor {
    pub image: Option<Arc<CursorImage>>,
    pub image_id: u64,
    pub position: Option<(f64, f64)>,
    pub visible: bool,
}

#[derive(Clone)]
struct CursorMirror {
    global: Arc<Mutex<SharedCursor>>,
    transform: Arc<Mutex<(f64, f64, f64)>>,
}

/// Thread-safe cursor state updated by PipeWire `SPA_META_Cursor` metadata.
///
/// Per-display hubs mirror updates atomically to the global host cursor hub (used by
/// `LinuxCursorSource` for remote-cursor mode), transforming display-local pixel
/// coordinates into global host logical points via `(origin_points, scale)`, while keeping
/// each display's local software-blended cursor state isolated.
#[derive(Clone, Default)]
pub struct CursorHub {
    inner: Arc<Mutex<SharedCursor>>,
    mirror: Option<CursorMirror>,
}

impl CursorHub {
    pub fn with_mirror(global: &CursorHub) -> Self {
        Self::with_mirror_transform(global, (0.0, 0.0), 1.0)
    }

    pub fn with_mirror_transform(global: &CursorHub, origin_points: (f64, f64), scale: f64) -> Self {
        let s = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        Self {
            inner: Arc::new(Mutex::new(SharedCursor::default())),
            mirror: Some(CursorMirror {
                global: Arc::clone(&global.inner),
                transform: Arc::new(Mutex::new((origin_points.0, origin_points.1, s))),
            }),
        }
    }

    pub fn set_transform(&self, origin_points: (f64, f64), scale: f64) {
        if let Some(ref m) = self.mirror {
            let s = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
            *m.transform.lock().unwrap_or_else(|e| e.into_inner()) =
                (origin_points.0, origin_points.1, s);
        }
    }

    fn publish_mirror(&self, snap: &SharedCursor) {
        if let Some(ref m) = self.mirror {
            let (ox, oy, scale) = *m.transform.lock().unwrap_or_else(|e| e.into_inner());
            let mut g = m.global.lock().unwrap_or_else(|e| e.into_inner());
            g.position = snap.position.map(|(x, y)| (ox + x / scale, oy + y / scale));
            g.visible = snap.visible;
            g.image = snap.image.clone();
            g.image_id = snap.image_id;
        }
    }

    pub fn update_position(&self, x: f64, y: f64, visible: bool) {
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.position = Some((x, y));
            g.visible = visible;
            g.clone()
        };
        self.publish_mirror(&snap);
    }

    pub fn update_image(&self, img: CursorImage) {
        let mut h = DefaultHasher::new();
        img.width.hash(&mut h);
        img.height.hash(&mut h);
        img.hot_x.to_bits().hash(&mut h);
        img.hot_y.to_bits().hash(&mut h);
        img.rgba.hash(&mut h);
        let id = h.finish().max(1);
        let arc = Arc::new(img);
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.image = Some(arc);
            g.image_id = id;
            g.clone()
        };
        self.publish_mirror(&snap);
    }

    pub fn snapshot(&self) -> SharedCursor {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub struct LinuxCursorSource {
    hub: CursorHub,
    last_id: u64,
}

impl LinuxCursorSource {
    pub fn new(hub: CursorHub) -> Self {
        Self { hub, last_id: 0 }
    }
}

impl CursorSource for LinuxCursorSource {
    fn sample(&mut self) -> CursorSample {
        let snap = self.hub.snapshot();
        let image = if snap.image_id != 0 && snap.image_id != self.last_id {
            self.last_id = snap.image_id;
            snap.image
        } else {
            None
        };
        CursorSample {
            position: snap.position,
            visible: snap.visible,
            image,
        }
    }
}

#[derive(Clone)]
pub(crate) enum PictureSurface {
    Bgra(Arc<BgraFrame>),
    Gpu(Arc<dyn GpuSurfaceOps>),
}

impl PictureSurface {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Bgra(b) => (b.width, b.height),
            Self::Gpu(g) => (g.width(), g.height()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CapturedPicture {
    pub(crate) seq: u64,
    pub(crate) surface: PictureSurface,
    pub(crate) captured_at: Instant,
    pub(crate) dirty: Vec<Rect>,
}

enum PwControl {
    Quit,
    Resize {
        width: u32,
        height: u32,
        req_gen: u64,
        ack: mpsc::SyncSender<Result<(u32, u32)>>,
    },
    CancelResize(u64),
}

static PW_RESIZE_GEN: AtomicU64 = AtomicU64::new(1);

struct PwSource {
    rx: Receiver<PwEvent>,
    stop: Arc<AtomicBool>,
    ctrl: Option<pipewire::channel::Sender<PwControl>>,
    thread: Option<JoinHandle<()>>,
    info: StreamTarget,
}

pub(crate) enum PwEvent {
    Picture(CapturedPicture),
    Pointer,
    Lost,
}

impl PwSource {
    fn open(
        target: StreamTarget,
        cursor_hub: CursorHub,
        ctrl_slot: Arc<Mutex<Option<pipewire::channel::Sender<PwControl>>>>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<PwEvent>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let info = target.clone();
        let initial_virtual_size = if target.connector == "__virtual__" {
            Some((target.width, target.height))
        } else {
            None
        };
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        let (ctrl, thread) = match target.backend {
            StreamBackend::PipeWire {
                pipewire_fd,
                node_id,
            } => {
                let (ctrl_tx, ctrl_rx) = pipewire::channel::channel::<PwControl>();
                *ctrl_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctrl_tx.clone());
                let thread = thread::Builder::new()
                    .name(format!("pw-vid-{node_id}"))
                    .spawn(move || {
                        run_video_loop(
                            node_id,
                            pipewire_fd,
                            initial_virtual_size,
                            tx,
                            ctrl_rx,
                            stop_bg,
                            cursor_hub,
                            ready_tx,
                        );
                    })
                    .map_err(|e| MediaError::Other(format!("spawn pw-vid: {e}")))?;
                (Some(ctrl_tx), thread)
            }
            StreamBackend::ExtWayland {
                wayland_display,
                output_name,
            } => {
                let thread = thread::Builder::new()
                    .name(format!("ext-vid-{output_name}"))
                    .spawn(move || {
                        super::ext_capture::run_ext_capture_loop(
                            wayland_display,
                            output_name,
                            tx,
                            stop_bg,
                            cursor_hub,
                            ready_tx,
                        );
                    })
                    .map_err(|e| MediaError::Other(format!("spawn ext-vid: {e}")))?;
                (None, thread)
            }
        };

        match ready_rx.recv_timeout(Duration::from_secs(6)) {
            Ok(Ok(())) => Ok(Self {
                rx,
                stop,
                ctrl,
                thread: Some(thread),
                info,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Relaxed);
                if let Some(q) = ctrl {
                    let _ = q.send(PwControl::Quit);
                }
                let _ = thread.join();
                Err(MediaError::Other("Linux video capture stream init timed out".into()))
            }
        }
    }
}

impl Drop for PwSource {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(q) = self.ctrl.take() {
            let _ = q.send(PwControl::Quit);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Source for PwSource {
    type Picture = CapturedPicture;
    type Info = StreamTarget;

    fn info(&self) -> Self::Info {
        self.info.clone()
    }

    fn acquire(&mut self, timeout: Duration) -> Update<Self::Picture> {
        match self.rx.recv_timeout(timeout) {
            Ok(PwEvent::Picture(p)) => Update::Picture(p),
            Ok(PwEvent::Pointer) => Update::Pointer,
            Ok(PwEvent::Lost) => Update::Lost,
            Err(RecvTimeoutError::Timeout) => Update::Idle,
            Err(RecvTimeoutError::Disconnected) => Update::Lost,
        }
    }
}

static PW_FANOUT: Fanout<PwSource> = Fanout::new();

type PwCtrlSlot = Arc<Mutex<Option<pipewire::channel::Sender<PwControl>>>>;

/// Shared capture hub across all Linux sessions (`MAX_SESSIONS = 4`).
pub struct LinuxCaptureHub {
    broker: Arc<dyn SessionBroker>,
    cursor: CursorHub,
    /// Per-display cursor hubs so software cursor blending uses each display's live
    /// coordinates without cross-monitor contamination.
    display_cursors: Mutex<std::collections::HashMap<u32, CursorHub>>,
    /// Latest PipeWire control sender per `display_id` for live virtual-monitor resize.
    controls: Mutex<std::collections::HashMap<u32, PwCtrlSlot>>,
}

impl LinuxCaptureHub {
    pub fn new(broker: Arc<dyn SessionBroker>) -> Arc<Self> {
        Arc::new(Self {
            broker,
            cursor: CursorHub::default(),
            display_cursors: Mutex::new(std::collections::HashMap::new()),
            controls: Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn cursor_hub(&self) -> CursorHub {
        self.cursor.clone()
    }

    pub fn open_capturer(&self, config: CaptureConfig) -> Result<Box<dyn Capturer>> {
        let target = self.broker.ensure_stream(config.display)?;
        let (origin_points, display_scale) = self
            .broker
            .displays()
            .ok()
            .and_then(|list| list.into_iter().find(|d| d.display_id == config.display))
            .map_or(((0.0, 0.0), 1.0), |d| (d.origin_points, d.scale));
        let display_cursor = {
            let mut map = self
                .display_cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let hub = map
                .entry(config.display)
                .or_insert_with(|| {
                    CursorHub::with_mirror_transform(&self.cursor, origin_points, display_scale)
                })
                .clone();
            hub.set_transform(origin_points, display_scale);
            hub
        };
        let source_cursor = display_cursor.clone();
        let ctrl_slot = {
            let mut map = self.controls.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(
                map.entry(config.display)
                    .or_insert_with(|| Arc::new(Mutex::new(None))),
            )
        };
        let feed = PW_FANOUT.subscribe(config.display, || {
            PwSource::open(target.clone(), source_cursor, ctrl_slot)
        })?;
        let init_size = (feed.info().width, feed.info().height);
        let interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));
        Ok(Box::new(LinuxCapturer {
            feed,
            config,
            cursor_hub: display_cursor,
            interval,
            next_at: Instant::now(),
            last_size: init_size,
            last_seq: 0,
            last_cursor_rect: None,
            last_cursor_state: None,
        }))
    }

    /// Resizes a Mutter virtual monitor live by renegotiating PipeWire `SPA_FORMAT_VIDEO_size`,
    /// waiting for PipeWire format confirmation, and only then committing the observed
    /// geometry and applying a temporary (`method = 1`, non-persistent) HiDPI scale.
    pub fn resize_display(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        scale_x100: u32,
    ) -> Result<(u32, u32, f64)> {
        let (eff_w, eff_h, _) = self
            .broker
            .resize_display(display_id, width, height, scale_x100)?;
        let sender = {
            let map = self.controls.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&display_id)
                .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
        };
        let tx = sender.ok_or_else(|| {
            MediaError::Other(format!(
                "no active PipeWire control channel for display #{display_id}"
            ))
        })?;
        let (ack_tx, ack_rx) = mpsc::sync_channel::<Result<(u32, u32)>>(1);
        let req_gen = PW_RESIZE_GEN.fetch_add(1, Relaxed);
        tx.send(PwControl::Resize {
            width: eff_w,
            height: eff_h,
            req_gen,
            ack: ack_tx,
        })
        .map_err(|_| MediaError::Other("PipeWire control channel closed".into()))?;
        let (obs_w, obs_h) = match ack_rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(res) => res?,
            Err(_) => {
                let _ = tx.send(PwControl::CancelResize(req_gen));
                return Err(MediaError::Other(format!(
                    "timed out waiting for PipeWire format renegotiation to {eff_w}x{eff_h}"
                )));
            }
        };
        let applied_scale = self
            .broker
            .commit_virtual_geometry(obs_w, obs_h, scale_x100)
            .unwrap_or(1.0);
        if let Some(hub) = self
            .display_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&display_id)
            .cloned()
        {
            let origin = self
                .broker
                .displays()
                .ok()
                .and_then(|list| list.into_iter().find(|d| d.display_id == display_id))
                .map_or((0.0, 0.0), |d| d.origin_points);
            hub.set_transform(origin, applied_scale);
        }
        Ok((obs_w, obs_h, applied_scale))
    }

    /// Restores any dynamically resized virtual monitor back to its default geometry.
    pub fn restore_displays(&self) -> Result<()> {
        let senders: Vec<(u32, pipewire::channel::Sender<PwControl>)> = {
            let map = self.controls.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter_map(|(&id, slot)| {
                    slot.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .map(|tx| (id, tx))
                })
                .collect()
        };
        let mut failures: Vec<String> = Vec::new();
        for (id, tx) in senders {
            let (ack_tx, ack_rx) = mpsc::sync_channel::<Result<(u32, u32)>>(1);
            let req_gen = PW_RESIZE_GEN.fetch_add(1, Relaxed);
            if tx
                .send(PwControl::Resize {
                    width: 1920,
                    height: 1080,
                    req_gen,
                    ack: ack_tx,
                })
                .is_err()
            {
                failures.push(format!("display #{id}: PipeWire control channel closed"));
                continue;
            }
            match ack_rx.recv_timeout(Duration::from_millis(1500)) {
                Ok(Ok((1920, 1080))) => {}
                Ok(Ok((w, h))) => {
                    failures.push(format!(
                        "display #{id}: PipeWire negotiated {w}x{h} instead of 1920x1080"
                    ));
                }
                Ok(Err(e)) => {
                    failures.push(format!("display #{id}: PipeWire restore failed: {e}"));
                }
                Err(_) => {
                    let _ = tx.send(PwControl::CancelResize(req_gen));
                    failures.push(format!(
                        "display #{id}: timed out waiting for PipeWire restore to 1920x1080"
                    ));
                }
            }
        }
        if !failures.is_empty() {
            return Err(MediaError::Other(failures.join("; ")));
        }
        self.broker.restore_displays()?;
        let hubs: Vec<(u32, CursorHub)> = self
            .display_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(&id, hub)| (id, hub.clone()))
            .collect();
        for (id, hub) in hubs {
            let origin = self
                .broker
                .displays()
                .ok()
                .and_then(|list| list.into_iter().find(|d| d.display_id == id))
                .map_or((0.0, 0.0), |d| d.origin_points);
            hub.set_transform(origin, 1.0);
        }
        Ok(())
    }
}

pub struct LinuxCapturer {
    feed: Feed<PwSource>,
    config: CaptureConfig,
    /// Per-display live cursor state (used when `config.show_cursor` is true so
    /// pointer-only updates always blend the latest cursor rather than the stale
    /// snapshot from the last desktop picture).
    cursor_hub: CursorHub,
    /// Target frame interval enforced on a fixed grid (updated in place by `set_fps`).
    interval: Duration,
    next_at: Instant,
    last_size: (u32, u32),
    /// Last delivered picture sequence number (`0` before the first frame).
    last_seq: u64,
    /// Per-Feed last software-blended cursor rectangle (for erasing old cursor on move).
    last_cursor_rect: Option<Rect>,
    /// Last blended cursor identity `(rect, image_id, visible)` for deduping unchanged
    /// pointer-only notifications.
    last_cursor_state: Option<(Option<Rect>, u64, bool)>,
}

/// Computes the clamped cursor rectangle on a `frame_w × frame_h` surface.
fn cursor_rect(cx: f64, cy: f64, img: &CursorImage, frame_w: u32, frame_h: u32) -> Option<Rect> {
    let x0 = (cx - img.hot_x).floor() as i64;
    let y0 = (cy - img.hot_y).floor() as i64;
    let x1 = x0 + i64::from(img.width);
    let y1 = y0 + i64::from(img.height);
    let cx0 = x0.clamp(0, i64::from(frame_w)) as u32;
    let cy0 = y0.clamp(0, i64::from(frame_h)) as u32;
    let cx1 = x1.clamp(0, i64::from(frame_w)) as u32;
    let cy1 = y1.clamp(0, i64::from(frame_h)) as u32;
    if cx1 > cx0 && cy1 > cy0 {
        Some(Rect {
            x: cx0,
            y: cy0,
            w: cx1 - cx0,
            h: cy1 - cy0,
        })
    } else {
        None
    }
}

/// Three-way sequence damage rule (prevents stale pixels on dropped frames while keeping
/// pointer-only updates scoped to old + new cursor rects):
/// - `last_seq == 0 || seq > last_seq + 1`: full frame dirty (`Vec::new()`).
/// - `seq == last_seq` (pointer-only reuse): dirty = `[last_cursor_rect, cur_cursor_rect]` only.
/// - `seq == last_seq + 1` (contiguous): `pic_dirty` (+ old/new cursor rects when `pic_dirty` non-empty).
fn compute_dirty_rects(
    last_seq: u64,
    seq: u64,
    pic_dirty: &[Rect],
    show_cursor: bool,
    last_cursor: Option<Rect>,
    cur_cursor: Option<Rect>,
) -> Option<Vec<Rect>> {
    if last_seq == 0 || seq > last_seq.saturating_add(1) {
        return Some(Vec::new()); // empty = full frame dirty
    }
    if seq == last_seq {
        // Pointer-only update reusing the same frame: upload only old + new cursor rects.
        let mut rects = Vec::with_capacity(2);
        if let Some(r) = last_cursor {
            rects.push(r);
        }
        if let Some(r) = cur_cursor {
            rects.push(r);
        }
        if rects.is_empty() {
            return None; // nothing changed on screen
        }
        return Some(rects);
    }
    // Contiguous frame (`seq == last_seq + 1`): empty `pic_dirty` already means full frame.
    if pic_dirty.is_empty() {
        return Some(Vec::new());
    }
    let mut rects = Vec::with_capacity(pic_dirty.len() + 2);
    rects.extend_from_slice(pic_dirty);
    if show_cursor {
        if let Some(r) = last_cursor {
            rects.push(r);
        }
        if let Some(r) = cur_cursor {
            rects.push(r);
        }
    }
    Some(rects)
}

impl Capturer for LinuxCapturer {
    fn next(&mut self, timeout: Duration) -> Result<CaptureEvent> {
        // Respect target FPS cap (e.g. 30 fps on 1440p or in-place EncodeBudget throttles)
        // on a fixed grid while letting the first two frames after an idle gap pass without
        // stalling (`Fanout` always keeps the newest picture).
        let now = Instant::now();
        if let Some(wait) = self
            .next_at
            .checked_duration_since(now)
            .and_then(|d| d.checked_sub(Duration::from_millis(1)))
            && !wait.is_zero()
        {
            thread::sleep(wait.min(timeout));
        }
        let (pic, is_pointer_only) = match self.feed.next(timeout, self.config.show_cursor) {
            Update::Idle => return Ok(CaptureEvent::Idle),
            Update::Lost => return Ok(CaptureEvent::AccessLost),
            Update::Failed(e) => return Err(e),
            Update::Pointer => match self.feed.latest() {
                Some(p) => (p, true),
                None => return Ok(CaptureEvent::Idle),
            },
            Update::Picture(p) => (p, false),
        };
        let sz = pic.surface.dimensions();
        if self.last_size != (0, 0) && sz != self.last_size {
            self.last_size = sz;
            self.last_seq = 0;
            self.last_cursor_rect = None;
            self.last_cursor_state = None;
            return Ok(CaptureEvent::ModeChanged(DisplayMode {
                width: sz.0,
                height: sz.1,
                refresh_hz: self.config.fps.max(60),
            }));
        }
        self.last_size = sz;

        let cursor = self.config.show_cursor.then(|| self.cursor_hub.snapshot());
        let cur_cursor_rect = if let Some(ref c) = cursor
            && c.visible
            && let (Some((cx, cy)), Some(img)) = (c.position, &c.image)
        {
            cursor_rect(cx, cy, img, sz.0, sz.1)
        } else {
            None
        };
        let cur_cursor_state = cursor
            .as_ref()
            .map(|c| (cur_cursor_rect, c.image_id, c.visible));

        // On pointer-only updates (`pic.seq == self.last_seq`), skip blending and encoding
        // when the clipped cursor rect, visibility, and shape did not actually change.
        if pic.seq == self.last_seq && cur_cursor_state == self.last_cursor_state {
            return Ok(CaptureEvent::Idle);
        }

        let Some(dirty) = compute_dirty_rects(
            self.last_seq,
            pic.seq,
            &pic.dirty,
            self.config.show_cursor,
            self.last_cursor_rect,
            cur_cursor_rect,
        ) else {
            return Ok(CaptureEvent::Idle);
        };
        self.last_seq = pic.seq;
        self.last_cursor_rect = cur_cursor_rect;
        self.last_cursor_state = cur_cursor_state;

        let image = if let Some(ref c) = cursor
            && c.visible
            && let (Some((cx, cy)), Some(img)) = (c.position, &c.image)
        {
            let mut blended = match &pic.surface {
                PictureSurface::Bgra(b) => (**b).clone(),
                PictureSurface::Gpu(g) => {
                    let read = g.readback_bgra()?;
                    Arc::try_unwrap(read).unwrap_or_else(|arc| (*arc).clone())
                }
            };
            blend_cursor_bgra(&mut blended, cx, cy, img);
            // Every cursor-blended frame carries its own unique process-wide epoch so
            // encoders never mistake a moved cursor for the previous base picture.
            blended.content_epoch = next_content_epoch();
            NativeImage::Bgra(Arc::new(blended))
        } else {
            match &pic.surface {
                PictureSurface::Bgra(b) => NativeImage::Bgra(Arc::clone(b)),
                PictureSurface::Gpu(g) => NativeImage::Gpu(Arc::clone(g)),
            }
        };

        // Advance the pacing grid only when a real frame is returned (never on
        // hidden-cursor or unchanged pointer updates that return `Idle`).
        let wake = Instant::now();
        self.next_at = advance_capture_grid(self.next_at, wake, self.interval);

        // Stamp newly composed pointer-only frames at sampling time so moving the cursor
        // after an idle stretch does not inherit seconds-old `pic.captured_at`.
        let captured_at = if is_pointer_only {
            wake
        } else {
            pic.captured_at
        };

        Ok(CaptureEvent::Frame(CapturedFrame {
            image,
            captured_at,
            dirty,
        }))
    }

    fn set_fps(&mut self, fps: u32) {
        self.interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    }
}

/// Straight-alpha RGBA cursor blend onto BGRA desktop surface (Game / view-only streams).
fn blend_cursor_bgra(dst: &mut BgraFrame, cx: f64, cy: f64, img: &CursorImage) {
    let ox = (cx - img.hot_x).round() as i32;
    let oy = (cy - img.hot_y).round() as i32;
    for y in 0..img.height as i32 {
        let dy = oy + y;
        if dy < 0 || dy >= dst.height as i32 {
            continue;
        }
        let dst_row = (dy as u32 * dst.stride) as usize;
        let src_row = (y as u32 * img.width * 4) as usize;
        for x in 0..img.width as i32 {
            let dx = ox + x;
            if dx < 0 || dx >= dst.width as i32 {
                continue;
            }
            let s = src_row + (x as u32 * 4) as usize;
            let d = dst_row + (dx as u32 * 4) as usize;
            if s + 3 >= img.rgba.len() || d + 3 >= dst.data.len() {
                continue;
            }
            let a = u32::from(img.rgba[s + 3]);
            if a == 0 {
                continue;
            }
            let inv = 255 - a;
            let sr = u32::from(img.rgba[s]);
            let sg = u32::from(img.rgba[s + 1]);
            let sb = u32::from(img.rgba[s + 2]);
            dst.data[d] = ((sb * a + u32::from(dst.data[d]) * inv) / 255) as u8;
            dst.data[d + 1] = ((sg * a + u32::from(dst.data[d + 1]) * inv) / 255) as u8;
            dst.data[d + 2] = ((sr * a + u32::from(dst.data[d + 2]) * inv) / 255) as u8;
        }
    }
}

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const MAX_CURSOR_DIM: u32 = 1024;

#[derive(Default)]
struct NegotiatedFormat {
    width: u32,
    height: u32,
    is_rgbx: bool,
    modifier: u64,
    is_dmabuf: bool,
}

/// Safely extracts and converts a `spa_meta_bitmap` payload from a PipeWire cursor
/// metadata buffer using checked arithmetic throughout (preventing overflow or OOB
/// panics inside the C PipeWire process callback).
fn parse_spa_cursor_bitmap(
    meta_bytes: &[u8],
    bitmap_offset: u32,
    width: u32,
    height: u32,
    stride: i32,
    data_offset: u32,
    format: u32,
) -> Option<Vec<u8>> {
    if bitmap_offset == 0
        || width == 0
        || height == 0
        || width > MAX_CURSOR_DIM
        || height > MAX_CURSOR_DIM
        || stride <= 0
    {
        return None;
    }
    let row_bytes = (width as usize).checked_mul(4)?;
    let stride_usize = stride as usize;
    if stride_usize < row_bytes {
        return None;
    }
    let data_off = (bitmap_offset as usize).checked_add(data_offset as usize)?;
    let needed = (height as usize).checked_mul(stride_usize)?;
    let end = data_off.checked_add(needed)?;
    if end > meta_bytes.len() {
        return None;
    }
    let rgba_len = (height as usize).checked_mul(row_bytes)?;
    let src = &meta_bytes[data_off..end];
    let mut rgba = Vec::with_capacity(rgba_len);
    let is_bgra = format == libspa::sys::SPA_VIDEO_FORMAT_BGRA
        || format == libspa::sys::SPA_VIDEO_FORMAT_BGRx;
    for row in 0..height as usize {
        let row_start = row * stride_usize;
        let r = &src[row_start..row_start + row_bytes];
        if is_bgra {
            for px in r.chunks_exact(4) {
                rgba.push(px[2]);
                rgba.push(px[1]);
                rgba.push(px[0]);
                rgba.push(px[3]);
            }
        } else {
            rgba.extend_from_slice(r);
        }
    }
    Some(rgba)
}

/// Inspects a raw `SPA_PARAM_Format` pod to check whether `SPA_FORMAT_VIDEO_modifier`
/// is present, whether it still carries `SPA_POD_PROP_FLAG_DONT_FIXATE` (unfixated),
/// and extracts the modifier value safely (handling both `SPA_TYPE_Long` and
/// `SPA_TYPE_Choice`, since `VideoInfoRaw::parse` leaves `modifier()` at 0 for choices).
fn inspect_format_modifier(param: &libspa::pod::Pod) -> (bool, bool, Option<u64>) {
    unsafe {
        let pod_ptr = param.as_raw_ptr() as *const libspa::sys::spa_pod_object;
        if pod_ptr.is_null() {
            return (false, false, None);
        }
        let prop = libspa::sys::spa_pod_object_find_prop(
            pod_ptr,
            std::ptr::null(),
            libspa::param::format::FormatProperties::VideoModifier.as_raw(),
        );
        if prop.is_null() {
            return (false, false, None);
        }
        let dont_fixate = ((*prop).flags & libspa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
        let val = &(*prop).value;
        if val.type_ == libspa::sys::SPA_TYPE_Long && val.size as usize >= std::mem::size_of::<i64>()
        {
            let lp = val as *const libspa::sys::spa_pod as *const libspa::sys::spa_pod_long;
            return (true, dont_fixate, Some((*lp).value as u64));
        }
        if val.type_ == libspa::sys::SPA_TYPE_Choice {
            let body_hdr = std::mem::size_of::<libspa::sys::spa_pod_choice_body>();
            let min_size = body_hdr.saturating_add(std::mem::size_of::<i64>());
            if (val.size as usize) >= min_size {
                let ch = val as *const libspa::sys::spa_pod as *const libspa::sys::spa_pod_choice;
                let unfixated = dont_fixate && (*ch).body.type_ != libspa::sys::SPA_CHOICE_None;
                if (*ch).body.child.type_ == libspa::sys::SPA_TYPE_Long
                    && (*ch).body.child.size as usize == std::mem::size_of::<i64>()
                {
                    let vals_ptr = (ch as *const u8)
                        .add(std::mem::size_of::<libspa::sys::spa_pod_choice>())
                        as *const i64;
                    let first = std::ptr::read_unaligned(vals_ptr) as u64;
                    return (true, unfixated, Some(first));
                }
                return (true, unfixated, None);
            }
            return (true, dont_fixate, None);
        }
        (true, dont_fixate, None)
    }
}

fn renegotiate_stream_to_memfd(stream: &pipewire::stream::Stream) {
    let memfd_fmt = build_video_format_pod(None, None, None);
    if let Some(pod) = libspa::pod::Pod::from_bytes(&memfd_fmt) {
        let mut params = [pod];
        let _ = stream.update_params(&mut params);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_video_loop(
    node_id: u32,
    pw_fd: Option<Arc<std::os::fd::OwnedFd>>,
    initial_size: Option<(u32, u32)>,
    tx: SyncSender<PwEvent>,
    ctrl_rx: pipewire::channel::Receiver<PwControl>,
    stop: Arc<AtomicBool>,
    cursor_hub: CursorHub,
    ready: mpsc::Sender<Result<()>>,
) {
    pipewire::init();
    let Ok(mainloop) = pipewire::main_loop::MainLoopRc::new(None) else {
        let _ = ready.send(Err(MediaError::Other("pw MainLoop::new failed".into())));
        return;
    };
    let Ok(context) = pipewire::context::ContextRc::new(&mainloop, None) else {
        let _ = ready.send(Err(MediaError::Other("pw Context::new failed".into())));
        return;
    };
    let core = if let Some(ref fd) = pw_fd {
        match fd.try_clone() {
            Ok(dup_fd) => context.connect_fd_rc(dup_fd, None),
            Err(e) => {
                let _ = ready.send(Err(MediaError::Other(format!("dup PipeWire fd: {e}"))));
                return;
            }
        }
    } else {
        context.connect_rc(None)
    };
    let Ok(core) = core else {
        let _ = ready.send(Err(MediaError::Other("pw Context::connect failed".into())));
        return;
    };

    let props = pipewire::properties::properties! {
        *pipewire::keys::MEDIA_TYPE => "Video",
        *pipewire::keys::MEDIA_CATEGORY => "Capture",
        *pipewire::keys::MEDIA_ROLE => "Screen",
    };

    let Ok(stream) = pipewire::stream::StreamRc::new(core, "nexadesk-video", props) else {
        let _ = ready.send(Err(MediaError::Other("pw Stream::new failed".into())));
        return;
    };

    let pic_seq = Arc::new(AtomicU64::new(1));
    let frame_pool = FramePool::default();
    let fmt_state = Arc::new(Mutex::new(NegotiatedFormat::default()));
    let fmt_param = Arc::clone(&fmt_state);
    let fmt_ctrl = Arc::clone(&fmt_state);
    type PendingResize = Mutex<Option<(u32, u32, u64, mpsc::SyncSender<Result<(u32, u32)>>)>>;
    let pending_resize: Arc<PendingResize> = Arc::new(Mutex::new(None));
    let pending_resize_param = Arc::clone(&pending_resize);
    let pending_resize_ctrl = Arc::clone(&pending_resize);
    let tx_state = tx.clone();

    // Decide once at stream startup whether in-callback EGL-CUDA DMA-BUF zero-copy is eligible.
    // On Optimus hybrid-GPU mismatches (compositor render PCI != CUDA PCI), locks cleanly to
    // FramePool MemFd once — never thrashes at runtime.
    let disabled_by_env = std::env::var("NEXA_LINUX_ZEROCOPY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "0" | "false" | "off"));
    let enc_report = probe_report();
    let egl_cuda: Option<EglCudaImporter> = if enc_report.primary == EncoderKind::Nvenc
        && matches!(
            decide_dmabuf_mode(
                enc_report.primary,
                enc_report.render_node_pci.as_deref(),
                enc_report.selected_cuda_pci.as_deref(),
                true,
                disabled_by_env,
            ),
            DmaBufDecision::AllowGpuZeroCopy { .. }
        ) {
        if let Some(ref cuda_pci) = enc_report.selected_cuda_pci {
            find_drm_render_node_for_pci(cuda_pci)
                .and_then(|render_path| EglCudaImporter::open(cuda_pci, &render_path).ok())
        } else {
            None
        }
    } else {
        None
    };
    let egl_modifiers: Vec<u64> = egl_cuda
        .as_ref()
        .map(|imp| imp.query_modifiers(0x3432_5241 /* AR24 */))
        .unwrap_or_default();
    let pw_debug = std::env::var_os("NEXA_PW_DEBUG").is_some();
    if pw_debug {
        eprintln!(
            "[nexa-media/pipewire] startup: primary={:?} render_pci={:?} cuda_pci={:?} egl_cuda={} mods={:?}",
            enc_report.primary,
            enc_report.render_node_pci,
            enc_report.selected_cuda_pci,
            egl_cuda.is_some(),
            egl_modifiers.iter().map(|m| format!("0x{m:016x}")).collect::<Vec<_>>()
        );
    }
    let dmabuf_locked_off = Arc::new(AtomicBool::new(egl_cuda.is_none()));
    let dmabuf_locked_param = Arc::clone(&dmabuf_locked_off);
    let dmabuf_locked_proc = Arc::clone(&dmabuf_locked_off);

    let _listener = match stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _old, new| {
            if matches!(new, pipewire::stream::StreamState::Error(_)) {
                let _ = tx_state.try_send(PwEvent::Lost);
            }
        })
        .param_changed(move |stream, _, id, param| {
            if id != libspa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else { return };
            let mut info = libspa::param::video::VideoInfoRaw::new();
            if info.parse(param).is_ok() {
                let (has_modifier, modifier_is_choice, parsed_modifier) =
                    inspect_format_modifier(param);
                let size = info.size();
                let modifier = parsed_modifier.unwrap_or_else(|| info.modifier());
                let allow_dmabuf = has_modifier && !dmabuf_locked_param.load(Relaxed);
                if pw_debug {
                    eprintln!(
                        "[nexa-media/pipewire] param_changed: {}x{} fmt={:?} has_mod={} choice={} mod=0x{:016x} allow_dmabuf={}",
                        size.width, size.height, info.format(), has_modifier, modifier_is_choice, modifier, allow_dmabuf
                    );
                }

                // PipeWire DONT_FIXATE modifier negotiation: when the compositor sends an
                // unfixated choice of modifiers, reply with the fixated EnumFormat pod
                // (plus MemFd fallback) and wait for the fixated `param_changed` callback.
                if allow_dmabuf && modifier_is_choice {
                    let fixated_pod = build_video_format_pod(
                        None,
                        Some((size.width, size.height, info.format(), modifier)),
                        None,
                    );
                    let memfd_pod = build_video_format_pod(None, None, None);
                    if let (Some(p1), Some(p2)) = (
                        libspa::pod::Pod::from_bytes(&fixated_pod),
                        libspa::pod::Pod::from_bytes(&memfd_pod),
                    ) {
                        let mut params = [p1, p2];
                        let _ = stream.update_params(&mut params);
                    }
                    return;
                }

                let is_rgbx = matches!(
                    info.format(),
                    libspa::param::video::VideoFormat::RGBx
                        | libspa::param::video::VideoFormat::RGBA
                );
                {
                    let mut g = fmt_param.lock().unwrap_or_else(|e| e.into_inner());
                    g.width = size.width;
                    g.height = size.height;
                    g.is_rgbx = is_rgbx;
                    g.modifier = if allow_dmabuf {
                        modifier
                    } else {
                        DRM_FORMAT_MOD_INVALID
                    };
                    g.is_dmabuf = allow_dmabuf;
                }

                // Advertise SPA_PARAM_Buffers (DmaBuf+SyncObj when negotiated, plus MemFd)
                // and SPA_PARAM_Meta (SyncTimeline, VideoDamage, Cursor) so real compositors
                // (Mutter/KWin) deliver explicit-sync DMA-BUF or linear MemFd buffers cleanly.
                let mut raw_pods: Vec<Vec<u8>> = Vec::new();
                if allow_dmabuf {
                    raw_pods.push(build_buffers_param_pod(true));
                    raw_pods.push(build_buffers_param_pod(false));
                    raw_pods.push(build_meta_param_pod(
                        libspa::sys::SPA_META_SyncTimeline,
                        std::mem::size_of::<libspa::sys::spa_meta_sync_timeline>() as i32,
                    ));
                } else {
                    raw_pods.push(build_buffers_param_pod(false));
                }
                raw_pods.push(build_meta_param_pod(
                    libspa::sys::SPA_META_VideoDamage,
                    (16 * std::mem::size_of::<libspa::sys::spa_meta_region>()) as i32,
                ));
                raw_pods.push(build_meta_param_pod(
                    libspa::sys::SPA_META_Cursor,
                    64 * 1024,
                ));
                let mut pods: Vec<&libspa::pod::Pod> = raw_pods
                    .iter()
                    .filter_map(|b| libspa::pod::Pod::from_bytes(b))
                    .collect();
                if !pods.is_empty() {
                    let _ = stream.update_params(&mut pods);
                }
                if size.width > 0 && size.height > 0 {
                    let mut pending = pending_resize_param
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some((want_w, want_h, _, _)) = pending.as_ref()
                        && size.width == *want_w
                        && size.height == *want_h
                        && let Some((_, _, _, ack)) = pending.take()
                    {
                        let _ = ack.try_send(Ok((size.width, size.height)));
                    }
                }
            }
        })
        .process(move |stream, _| {
            if stop.load(Relaxed) {
                return;
            }
            struct RawPwGuard<'a> {
                stream: &'a pipewire::stream::Stream,
                raw: *mut pipewire::sys::pw_buffer,
            }
            impl Drop for RawPwGuard<'_> {
                fn drop(&mut self) {
                    unsafe {
                        self.stream.queue_raw_buffer(self.raw);
                    }
                }
            }
            let raw_pw = unsafe { stream.dequeue_raw_buffer() };
            if raw_pw.is_null() {
                return;
            }
            let _pw_guard = RawPwGuard {
                stream,
                raw: raw_pw,
            };
            let captured_at = Instant::now();

            // Extract SPA_META_Cursor, SPA_META_VideoDamage & SPA_META_SyncTimeline via raw spa_buffer.
            let raw_buf = unsafe { (*raw_pw).buffer };
            let mut dirty = Vec::new();
            let mut cursor_changed = false;
            let mut sync_points: Option<(u64, u64, *mut libspa::sys::spa_meta_sync_timeline)> = None;
            if !raw_buf.is_null() {
                unsafe {
                    let metas = std::slice::from_raw_parts(
                        (*raw_buf).metas,
                        (*raw_buf).n_metas as usize,
                    );
                    for m in metas {
                        if m.type_ == libspa::sys::SPA_META_SyncTimeline
                            && !m.data.is_null()
                            && m.size as usize
                                >= std::mem::size_of::<libspa::sys::spa_meta_sync_timeline>()
                        {
                            let tl_ptr = m.data as *mut libspa::sys::spa_meta_sync_timeline;
                            let tl = &*tl_ptr;
                            sync_points = Some((tl.acquire_point, tl.release_point, tl_ptr));
                        } else if m.type_ == libspa::sys::SPA_META_VideoDamage && !m.data.is_null() {
                            let count = m.size as usize / std::mem::size_of::<libspa::sys::spa_meta_region>();
                            let regions = std::slice::from_raw_parts(
                                m.data as *const libspa::sys::spa_meta_region,
                                count,
                            );
                            for r in regions {
                                let rr = r.region;
                                if rr.size.width > 0 && rr.size.height > 0 {
                                    dirty.push(Rect {
                                        x: rr.position.x.max(0) as u32,
                                        y: rr.position.y.max(0) as u32,
                                        w: rr.size.width,
                                        h: rr.size.height,
                                    });
                                }
                            }
                        } else if m.type_ == libspa::sys::SPA_META_Cursor
                            && !m.data.is_null()
                            && m.size as usize >= std::mem::size_of::<libspa::sys::spa_meta_cursor>()
                        {
                            let mc = &*(m.data as *const libspa::sys::spa_meta_cursor);
                            if mc.id != 0 {
                                let visible = mc.position.x >= 0 && mc.position.y >= 0;
                                cursor_hub.update_position(
                                    f64::from(mc.position.x),
                                    f64::from(mc.position.y),
                                    visible,
                                );
                                cursor_changed = true;
                                if let Some(bm_end) = (mc.bitmap_offset as usize)
                                    .checked_add(std::mem::size_of::<libspa::sys::spa_meta_bitmap>())
                                    && mc.bitmap_offset > 0
                                    && bm_end <= m.size as usize
                                {
                                    let bm_ptr = (m.data as *const u8)
                                        .add(mc.bitmap_offset as usize)
                                        as *const libspa::sys::spa_meta_bitmap;
                                    let bm = &*bm_ptr;
                                    let meta_bytes =
                                        std::slice::from_raw_parts(m.data as *const u8, m.size as usize);
                                    if let Some(rgba) = parse_spa_cursor_bitmap(
                                        meta_bytes,
                                        mc.bitmap_offset,
                                        bm.size.width,
                                        bm.size.height,
                                        bm.stride,
                                        bm.offset,
                                        bm.format,
                                    ) {
                                        cursor_hub.update_image(CursorImage {
                                            width: bm.size.width,
                                            height: bm.size.height,
                                            rgba,
                                            hot_x: f64::from(mc.hotspot.x),
                                            hot_y: f64::from(mc.hotspot.y),
                                            scale: 1.0,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let fmt = {
                let g = fmt_state.lock().unwrap_or_else(|e| e.into_inner());
                (g.width, g.height, g.is_rgbx, g.modifier)
            };
            if fmt.0 == 0 || fmt.1 == 0 {
                if !dirty.is_empty() || !cursor_changed {
                    pic_seq.fetch_add(1, Relaxed);
                }
                return;
            }

            let datas = if !raw_buf.is_null() && unsafe { (*raw_buf).n_datas > 0 && !(*raw_buf).datas.is_null() } {
                unsafe {
                    std::slice::from_raw_parts(
                        (*raw_buf).datas,
                        (*raw_buf).n_datas as usize,
                    )
                }
            } else {
                &[]
            };
            if datas.is_empty() {
                if !dirty.is_empty() || !cursor_changed {
                    pic_seq.fetch_add(1, Relaxed);
                }
                if cursor_changed {
                    let _ = tx.try_send(PwEvent::Pointer);
                }
                return;
            }

            let d0 = &datas[0];
            if d0.chunk.is_null() {
                if !dirty.is_empty() || !cursor_changed {
                    pic_seq.fetch_add(1, Relaxed);
                }
                if cursor_changed {
                    let _ = tx.try_send(PwEvent::Pointer);
                }
                return;
            }
            let chunk = unsafe { &*d0.chunk };
            let size = chunk.size as usize;
            let offset = chunk.offset as usize;
            let stride = if chunk.stride > 0 {
                chunk.stride as u32
            } else {
                fmt.0.saturating_mul(4)
            };

            let sync_fds: Vec<i32> = datas
                .iter()
                .skip(1)
                .filter(|d| d.type_ == libspa::sys::SPA_DATA_SyncObj && d.fd >= 0)
                .map(|d| d.fd as i32)
                .collect();
            let timeline = sync_points.and_then(|(acq_pt, rel_pt, tl_ptr)| {
                let acq_fd = *sync_fds.first()?;
                let rel_fd = *sync_fds.get(1).unwrap_or(&acq_fd);
                Some((
                    SyncTimelineInfo {
                        acquire_fd: acq_fd,
                        acquire_point: acq_pt,
                        release_fd: rel_fd,
                        release_point: rel_pt,
                    },
                    tl_ptr,
                ))
            });

            if size == 0 {
                if let (Some((tl, tl_ptr)), Some(importer)) = (timeline, egl_cuda.as_ref()) {
                    unsafe {
                        (*tl_ptr).flags &= !libspa::sys::SPA_META_SYNC_TIMELINE_UNSCHEDULED_RELEASE;
                    }
                    importer.signal_release(tl);
                }
                if cursor_changed {
                    let _ = tx.try_send(PwEvent::Pointer);
                }
                return;
            }

            // Safe in-callback DMA-BUF zero-copy path (NVIDIA EGL-CUDA):
            // Requires SPA_META_SyncTimeline on NVIDIA; imports + GPU-copies into owned
            // pooled CUDA surface synchronously before `_pw_guard` requeues `pw_buffer`.
            if d0.type_ == libspa::sys::SPA_DATA_DmaBuf {
                if !dmabuf_locked_proc.load(Relaxed)
                    && let Some(ref importer) = egl_cuda
                {
                    if timeline.is_none() {
                        // Mandatory SPA_META_SyncTimeline absent on NVIDIA -> lock & renegotiate to MemFd.
                        eprintln!(
                            "[nexa-media/pipewire] NVIDIA DMA-BUF missing SPA_META_SyncTimeline; locking and renegotiating stream to FramePool MemFd"
                        );
                        pic_seq.fetch_add(1, Relaxed);
                        dmabuf_locked_proc.store(true, Relaxed);
                        renegotiate_stream_to_memfd(stream);
                        return;
                    }
                    if let (Some((tl, tl_ptr)), true) = (timeline, d0.fd >= 0) {
                        // Clear UNSCHEDULED_RELEASE to promise PipeWire we will signal `release_point`
                        // (guaranteed by RAII `SyncReleaseGuard` inside `import_in_callback`).
                        unsafe {
                            (*tl_ptr).flags &=
                                !libspa::sys::SPA_META_SYNC_TIMELINE_UNSCHEDULED_RELEASE;
                        }
                        // DRM_FORMAT_XRGB8888 ('XR24') / DRM_FORMAT_XBGR8888 ('XB24')
                        let fourcc: u32 = if fmt.2 { 0x3432_4258 } else { 0x3432_5258 };
                        let content_epoch = next_content_epoch();
                        match importer.import_in_callback(
                            d0.fd as i32,
                            fourcc,
                            fmt.0,
                            fmt.1,
                            stride,
                            offset as u32,
                            fmt.3,
                            content_epoch,
                            Some(tl),
                        ) {
                            Ok(gpu_surf) => {
                                let seq = pic_seq.fetch_add(1, Relaxed);
                                let pic = CapturedPicture {
                                    seq,
                                    surface: PictureSurface::Gpu(gpu_surf),
                                    captured_at,
                                    dirty: Vec::new(), // Drop dirty-row partial upload on GPU zero-copy path
                                };
                                let _ = tx.try_send(PwEvent::Picture(pic));
                                return;
                            }
                            Err(e) => {
                                eprintln!(
                                    "[nexa-media/pipewire] EGL-CUDA DMA-BUF import failed ({e}); locking and renegotiating stream to FramePool MemFd"
                                );
                                pic_seq.fetch_add(1, Relaxed);
                                dmabuf_locked_proc.store(true, Relaxed);
                                renegotiate_stream_to_memfd(stream);
                                return;
                            }
                        }
                    }
                }
                // In-flight DMA-BUF arrived while locked off / renegotiating back to MemFd:
                // signal release timeline if present and drop cleanly (never mmap/read DmaBuf).
                // Bump `pic_seq` so the next delivered frame cannot inherit stale partial damage.
                pic_seq.fetch_add(1, Relaxed);
                if let (Some((tl, tl_ptr)), Some(importer)) = (timeline, egl_cuda.as_ref()) {
                    unsafe {
                        (*tl_ptr).flags &= !libspa::sys::SPA_META_SYNC_TIMELINE_UNSCHEDULED_RELEASE;
                    }
                    importer.signal_release(tl);
                }
                return;
            }

            let mut pixels: Option<FrameBuf> = None;
            let end_off = offset.checked_add(size);
            if !d0.data.is_null()
                && let Some(end) = end_off
                && end <= d0.maxsize as usize
            {
                let src = unsafe { std::slice::from_raw_parts((d0.data as *const u8).add(offset), size) };
                let mut v = frame_pool.copy_from_slice(src);
                if fmt.2 {
                    // Convert RGBx/RGBA -> BGRA in place for NVENC ARGB input.
                    for px in v.chunks_exact_mut(4) {
                        px.swap(0, 2);
                    }
                }
                pixels = Some(v);
            } else if d0.type_ == libspa::sys::SPA_DATA_MemFd {
                // Fallback mmap of linear MemFd if PipeWire didn't auto-map it.
                // Never blindly mmap DmaBuf (may be tiled/unsynced without sync timeline).
                let fd = d0.fd as libc::c_int;
                if fd >= 0
                    && let Some(map_len) = end_off
                    && map_len > 0
                {
                    unsafe {
                        let ptr = libc::mmap(
                            std::ptr::null_mut(),
                            map_len,
                            libc::PROT_READ,
                            libc::MAP_SHARED,
                            fd,
                            0,
                        );
                        if ptr != libc::MAP_FAILED {
                            let src = std::slice::from_raw_parts(
                                (ptr as *const u8).add(offset),
                                size,
                            );
                            let mut v = frame_pool.copy_from_slice(src);
                            libc::munmap(ptr, map_len);
                            if fmt.2 {
                                for px in v.chunks_exact_mut(4) {
                                    px.swap(0, 2);
                                }
                            }
                            pixels = Some(v);
                        }
                    }
                }
            }

            // `pw_buf` drops at the end of this scope -> immediately returned to PipeWire!
            if let Some(data) = pixels
                && let Some(needed) = (fmt.1 as usize).checked_mul(stride as usize)
                && stride >= fmt.0.saturating_mul(4)
                && data.len() >= needed
            {
                let content_epoch = next_content_epoch();
                // Increment `seq` before `try_send` so a dropped frame leaves a gap
                // (`pic.seq > last_seq + 1`), forcing full-frame upload on the next frame.
                let seq = pic_seq.fetch_add(1, Relaxed);
                let pic = CapturedPicture {
                    seq,
                    surface: PictureSurface::Bgra(Arc::new(BgraFrame {
                        width: fmt.0,
                        height: fmt.1,
                        stride,
                        content_epoch,
                        data,
                    })),
                    captured_at,
                    dirty,
                };
                let _ = tx.try_send(PwEvent::Picture(pic));
            } else {
                // Non-empty PipeWire buffer could not be mapped/copied: bump `pic_seq` so
                // the next delivered picture falls back to full-frame damage.
                pic_seq.fetch_add(1, Relaxed);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(MediaError::Other(format!("pw video listener: {e}"))));
            return;
        }
    };

    // Build SPA_PARAM_EnumFormat negotiating BGRx / BGRA / RGBx / RGBA up to 4K@120.
    // When EGL-CUDA DMA-BUF zero-copy is enabled, offer a modifier-bearing EnumFormat first
    // followed by a MemFd fallback EnumFormat so compositors can negotiate explicit-sync DMA-BUF.
    let memfd_pod = build_video_format_pod(None, None, initial_size);
    let dmabuf_pod = if !dmabuf_locked_off.load(Relaxed) && !egl_modifiers.is_empty() {
        Some(build_video_format_pod(Some(&egl_modifiers), None, initial_size))
    } else {
        None
    };
    let mut params: Vec<&libspa::pod::Pod> = Vec::with_capacity(2);
    if let Some(ref dp) = dmabuf_pod {
        params.push(libspa::pod::Pod::from_bytes(dp).unwrap());
    }
    params.push(libspa::pod::Pod::from_bytes(&memfd_pod).unwrap());

    if let Err(e) = stream.connect(
        libspa::utils::Direction::Input,
        Some(node_id),
        pipewire::stream::StreamFlags::AUTOCONNECT | pipewire::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready.send(Err(MediaError::Other(format!("pw video connect: {e}"))));
        return;
    }

    let loop_weak = mainloop.downgrade();
    let stream_ctrl = stream.clone();
    let dmabuf_ctrl = Arc::clone(&dmabuf_locked_off);
    let mods_ctrl = egl_modifiers.clone();
    let _attached = ctrl_rx.attach(mainloop.loop_(), move |msg| match msg {
        PwControl::Quit => {
            if let Some(ml) = loop_weak.upgrade() {
                ml.quit();
            }
        }
        PwControl::CancelResize(req_gen) => {
            let mut pending = pending_resize_ctrl
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if pending.as_ref().is_some_and(|(_, _, g, _)| *g == req_gen) {
                *pending = None;
            }
        }
        PwControl::Resize {
            width: w,
            height: h,
            req_gen,
            ack,
        } => {
            let cur = {
                let g = fmt_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                (g.width, g.height)
            };
            if cur == (w, h) {
                let _ = ack.try_send(Ok(cur));
                return;
            }
            let memfd_pod = build_video_format_pod(None, None, Some((w, h)));
            let dmabuf_pod = if !dmabuf_ctrl.load(Relaxed) && !mods_ctrl.is_empty() {
                Some(build_video_format_pod(Some(&mods_ctrl), None, Some((w, h))))
            } else {
                None
            };
            let mut pods: Vec<&libspa::pod::Pod> = Vec::with_capacity(2);
            if let Some(ref dp) = dmabuf_pod
                && let Some(p) = libspa::pod::Pod::from_bytes(dp)
            {
                pods.push(p);
            }
            if let Some(p) = libspa::pod::Pod::from_bytes(&memfd_pod) {
                pods.push(p);
            }
            if pods.is_empty() {
                let _ = ack.try_send(Err(MediaError::Other(
                    "failed to encode PipeWire format pod".into(),
                )));
                return;
            }
            {
                let mut pending = pending_resize_ctrl
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some((_, _, _, old_ack)) = pending.replace((w, h, req_gen, ack)) {
                    let _ = old_ack.try_send(Err(MediaError::Other(
                        "superseded by newer PipeWire resize request".into(),
                    )));
                }
            }
            if let Err(e) = stream_ctrl.update_params(&mut pods) {
                let mut pending = pending_resize_ctrl
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if pending.as_ref().is_some_and(|(_, _, g, _)| *g == req_gen)
                    && let Some((_, _, _, ack)) = pending.take()
                {
                    let _ = ack.try_send(Err(MediaError::Other(format!(
                        "PipeWire update_params({w}x{h}) failed: {e}"
                    ))));
                }
            }
        }
    });

    let _ = ready.send(Ok(()));
    mainloop.run();
}

fn find_drm_render_node_for_pci(target_pci: &str) -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();
    for name in names {
        let Ok(uevent) = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/uevent"))
        else {
            continue;
        };
        for line in uevent.lines() {
            if let Some(slot) = line.strip_prefix("PCI_SLOT_NAME=")
                && slot.trim().eq_ignore_ascii_case(target_pci)
            {
                return Some(format!("/dev/dri/{name}"));
            }
        }
    }
    None
}

fn build_video_format_pod(
    modifiers: Option<&[u64]>,
    fixated: Option<(u32, u32, libspa::param::video::VideoFormat, u64)>,
    exact_size: Option<(u32, u32)>,
) -> Vec<u8> {
    use libspa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value, ValueArray};
    use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

    let mut properties = vec![
        Property {
            key: libspa::param::format::FormatProperties::MediaType.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Id(Id(libspa::param::format::MediaType::Video.as_raw())),
        },
        Property {
            key: libspa::param::format::FormatProperties::MediaSubtype.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Id(Id(libspa::param::format::MediaSubtype::Raw.as_raw())),
        },
    ];

    if let Some((w, h, fmt, modifier)) = fixated {
        properties.push(Property {
            key: libspa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Id(Id(fmt.as_raw())),
        });
        properties.push(Property {
            key: libspa::param::format::FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(modifier as i64),
        });
        properties.push(Property {
            key: libspa::param::format::FormatProperties::VideoSize.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Rectangle(Rectangle {
                width: w,
                height: h,
            }),
        });
    } else {
        properties.push(Property {
            key: libspa::param::format::FormatProperties::VideoFormat.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Id(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: Id(libspa::param::video::VideoFormat::BGRx.as_raw()),
                    alternatives: vec![
                        Id(libspa::param::video::VideoFormat::BGRx.as_raw()),
                        Id(libspa::param::video::VideoFormat::BGRA.as_raw()),
                        Id(libspa::param::video::VideoFormat::RGBx.as_raw()),
                        Id(libspa::param::video::VideoFormat::RGBA.as_raw()),
                    ],
                },
            ))),
        });
        if let Some(mods) = modifiers
            && !mods.is_empty()
        {
            properties.push(Property {
                key: libspa::param::format::FormatProperties::VideoModifier.as_raw(),
                flags: PropertyFlags::from_bits_retain(
                    libspa::sys::SPA_POD_PROP_FLAG_MANDATORY
                        | libspa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
                ),
                value: Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: mods[0] as i64,
                        alternatives: mods.iter().map(|&m| m as i64).collect(),
                    },
                ))),
            });
        }
        if let Some((w, h)) = exact_size {
            properties.push(Property {
                key: libspa::param::format::FormatProperties::VideoSize.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Rectangle(Rectangle {
                    width: w,
                    height: h,
                }),
            });
        } else {
            properties.push(Property {
                key: libspa::param::format::FormatProperties::VideoSize.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 64,
                            height: 64,
                        },
                        max: Rectangle {
                            width: 7680,
                            height: 4320,
                        },
                    },
                ))),
            });
        }
    }

    properties.push(Property {
        key: libspa::param::format::FormatProperties::VideoFramerate.as_raw(),
        flags: PropertyFlags::empty(),
        value: Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: Fraction { num: 60, denom: 1 },
                min: Fraction { num: 0, denom: 1 },
                max: Fraction { num: 120, denom: 1 },
            },
        ))),
    });

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties,
    };

    let _ = ValueArray::Id(Vec::new()); // keep import used cleanly
    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .expect("serialize SPA video format pod")
    .0
    .into_inner()
}

fn build_buffers_param_pod(dmabuf_sync: bool) -> Vec<u8> {
    use libspa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
    use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, SpaTypes};

    let mut properties = Vec::new();
    if dmabuf_sync {
        let data_mask = 1i32 << libspa::sys::SPA_DATA_DmaBuf;
        properties.push(Property {
            key: libspa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: data_mask,
                    flags: vec![data_mask],
                },
            ))),
        });
        properties.push(Property {
            key: libspa::sys::SPA_PARAM_BUFFERS_metaType,
            flags: PropertyFlags::empty(),
            value: Value::Int(1i32 << libspa::sys::SPA_META_SyncTimeline),
        });
    } else {
        let data_mask =
            (1i32 << libspa::sys::SPA_DATA_MemFd) | (1i32 << libspa::sys::SPA_DATA_MemPtr);
        properties.push(Property {
            key: libspa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: data_mask,
                    flags: vec![data_mask],
                },
            ))),
        });
    }

    let obj = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: libspa::param::ParamType::Buffers.as_raw(),
        properties,
    };
    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .expect("serialize SPA buffers param pod")
    .0
    .into_inner()
}

fn build_meta_param_pod(meta_type: u32, size: i32) -> Vec<u8> {
    use libspa::pod::{Object, Property, PropertyFlags, Value};
    use libspa::utils::{Id, SpaTypes};

    let obj = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: libspa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: libspa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(meta_type)),
            },
            Property {
                key: libspa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(size),
            },
        ],
    };
    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .expect("serialize SPA meta param pod")
    .0
    .into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_way_seq_damage_handles_drop_pointer_and_contiguous() {
        let r_pic = Rect { x: 10, y: 20, w: 50, h: 40 };
        let r_old = Rect { x: 100, y: 100, w: 24, h: 24 };
        let r_new = Rect { x: 140, y: 120, w: 24, h: 24 };

        // First frame -> full frame dirty (empty vec).
        assert_eq!(
            compute_dirty_rects(0, 1, &[r_pic], true, None, Some(r_new)),
            Some(Vec::new())
        );
        // Contiguous frame -> pic dirty + old/new cursor rects.
        assert_eq!(
            compute_dirty_rects(1, 2, &[r_pic], true, Some(r_old), Some(r_new)),
            Some(vec![r_pic, r_old, r_new])
        );
        // Dropped frame (seq jumped from 2 to 4) -> full frame dirty.
        assert_eq!(
            compute_dirty_rects(2, 4, &[r_pic], true, Some(r_old), Some(r_new)),
            Some(Vec::new())
        );
        // Pointer-only update (seq == last_seq) -> ONLY old + new cursor rects, never full frame!
        assert_eq!(
            compute_dirty_rects(4, 4, &[r_pic], true, Some(r_old), Some(r_new)),
            Some(vec![r_old, r_new])
        );
        // Pointer-only update with no cursor rects -> None (skip frame).
        assert_eq!(compute_dirty_rects(4, 4, &[r_pic], false, None, None), None);
    }

    #[test]
    fn cursor_bitmap_parser_uses_checked_arithmetic_and_converts_bgra() {
        // Overflowing dimensions must return None (never panic inside C callback).
        assert!(
            parse_spa_cursor_bitmap(&[0u8; 64], 16, u32::MAX, 2, 16, 0, libspa::sys::SPA_VIDEO_FORMAT_BGRA)
                .is_none()
        );
        // Oversized cursor dimension above MAX_CURSOR_DIM rejected.
        assert!(
            parse_spa_cursor_bitmap(&[0u8; 64], 16, MAX_CURSOR_DIM + 1, 1, 8192, 0, libspa::sys::SPA_VIDEO_FORMAT_BGRA)
                .is_none()
        );
        // Stride smaller than width * 4 rejected (would OOB slice on last row).
        assert!(
            parse_spa_cursor_bitmap(&[0u8; 64], 16, 4, 2, 12, 0, libspa::sys::SPA_VIDEO_FORMAT_BGRA)
                .is_none()
        );
        // Offset addition overflow rejected.
        assert!(
            parse_spa_cursor_bitmap(&[0u8; 64], u32::MAX, 1, 1, 4, 16, libspa::sys::SPA_VIDEO_FORMAT_BGRA)
                .is_none()
        );
        // Truncated buffer rejected.
        assert!(
            parse_spa_cursor_bitmap(&[0u8; 20], 16, 2, 2, 8, 0, libspa::sys::SPA_VIDEO_FORMAT_BGRA)
                .is_none()
        );
        // Valid 2x1 BGRA bitmap with stride padding (stride=12 > width*4=8) converts cleanly to RGBA.
        let mut buf = vec![0u8; 32];
        // bitmap_offset=8, data_offset=4 -> pixel data starts at byte 12.
        buf[12..16].copy_from_slice(&[0x10, 0x20, 0x30, 0xff]); // B,G,R,A -> R=30,G=20,B=10,A=ff
        buf[16..20].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0x80]); // -> R=cc,G=bb,B=aa,A=80
        let rgba = parse_spa_cursor_bitmap(
            &buf,
            8,
            2,
            1,
            12,
            4,
            libspa::sys::SPA_VIDEO_FORMAT_BGRA,
        )
        .expect("valid cursor bitmap");
        assert_eq!(rgba, vec![0x30, 0x20, 0x10, 0xff, 0xcc, 0xbb, 0xaa, 0x80]);
    }

    #[test]
    fn spa_format_buffers_and_meta_pods_serialize_and_inspect_modifiers() {
        let memfd_pod = build_video_format_pod(None, None, None);
        let p_mem = libspa::pod::Pod::from_bytes(&memfd_pod).expect("memfd pod");
        assert_eq!(inspect_format_modifier(p_mem), (false, false, None));

        let mods = [0x0300_0000_0060_6014u64, 0u64];
        let dmabuf_pod = build_video_format_pod(Some(&mods), None, None);
        let p_dma = libspa::pod::Pod::from_bytes(&dmabuf_pod).expect("dmabuf choice pod");
        assert_eq!(
            inspect_format_modifier(p_dma),
            (true, true, Some(0x0300_0000_0060_6014u64))
        );

        let fixated_pod = build_video_format_pod(
            None,
            Some((1920, 1080, libspa::param::video::VideoFormat::BGRx, 0u64)),
            None,
        );
        let p_fix = libspa::pod::Pod::from_bytes(&fixated_pod).expect("fixated pod");
        assert_eq!(inspect_format_modifier(p_fix), (true, false, Some(0u64)));

        // Exact virtual-monitor resize pod serializes cleanly.
        let resized_pod = build_video_format_pod(None, None, Some((2560, 1440)));
        assert!(libspa::pod::Pod::from_bytes(&resized_pod).is_some());

        assert!(libspa::pod::Pod::from_bytes(&build_buffers_param_pod(true)).is_some());
        assert!(libspa::pod::Pod::from_bytes(&build_buffers_param_pod(false)).is_some());
        assert!(libspa::pod::Pod::from_bytes(&build_meta_param_pod(
            libspa::sys::SPA_META_SyncTimeline,
            std::mem::size_of::<libspa::sys::spa_meta_sync_timeline>() as i32,
        ))
        .is_some());
    }

    #[test]
    fn capture_grid_grants_one_burst_credit_after_idle_and_caps_sustained_fps() {
        let t0 = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / 30.0);

        // After 1 s idle, frames at T and T+5 ms both pass with zero wait; the 3rd waits for the grid.
        let idle_t = t0 + Duration::from_secs(1);
        let next1 = advance_capture_grid(t0, idle_t, interval);
        assert_eq!(next1, idle_t, "first frame after idle grants 1 burst credit");
        let t_second = idle_t + Duration::from_millis(5);
        assert!(t_second >= next1, "second frame at T+5 ms must not wait");
        let next2 = advance_capture_grid(next1, t_second, interval);
        assert!(
            next2 >= t_second + interval - Duration::from_millis(5),
            "third frame must wait for the 30 fps grid (next2={:?})",
            next2.saturating_duration_since(t_second)
        );

        // Sustained 60 Hz source capped at 30 fps over 5 s delivers 30 +/- 1 fps.
        let src_step = Duration::from_secs_f64(1.0 / 60.0);
        let mut next_at = t0;
        let mut sim_now = t0;
        let end = t0 + Duration::from_secs(5);
        let mut delivered = 0u32;
        while sim_now < end {
            if next_at > sim_now {
                sim_now = next_at;
            }
            // Snap to next 60 Hz source frame at or after sim_now.
            let steps = ((sim_now - t0).as_secs_f64() / src_step.as_secs_f64()).ceil() as u64;
            let wake = t0 + src_step.mul_f64(steps as f64);
            if wake >= end {
                break;
            }
            delivered += 1;
            next_at = advance_capture_grid(next_at, wake, interval);
            sim_now = wake + Duration::from_micros(1);
        }
        let fps = f64::from(delivered) / 5.0;
        assert!(
            (29.0..=31.0).contains(&fps),
            "sustained 60 Hz source capped at 30 fps delivered {fps:.2} fps"
        );
    }

    #[test]
    fn per_display_cursor_hub_isolates_displays_and_mirrors_global() {
        let global = CursorHub::default();
        let disp_a = CursorHub::with_mirror_transform(&global, (0.0, 0.0), 1.0);
        let disp_b = CursorHub::with_mirror_transform(&global, (1920.0, 0.0), 2.0);

        disp_a.update_position(120.0, 240.0, true);
        assert_eq!(disp_a.snapshot().position, Some((120.0, 240.0)));
        assert_eq!(disp_b.snapshot().position, None);
        assert_eq!(global.snapshot().position, Some((120.0, 240.0)));

        disp_b.update_position(200.0, 100.0, true);
        assert_eq!(disp_a.snapshot().position, Some((120.0, 240.0)));
        assert_eq!(disp_b.snapshot().position, Some((200.0, 100.0)));
        // Global mirror transforms display-local pixels via origin + px/scale.
        assert_eq!(global.snapshot().position, Some((2020.0, 50.0)));
    }
}
