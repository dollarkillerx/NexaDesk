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
    DisplayMode, MediaError, NativeImage, Rect, Result,
    fanout::{Fanout, Feed, Source, Update},
    frame::{BgraFrame, FrameBuf, FramePool, GpuSurfaceOps},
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

/// Thread-safe cursor state updated by PipeWire `SPA_META_Cursor` metadata.
#[derive(Clone, Default)]
pub struct CursorHub {
    inner: Arc<Mutex<SharedCursor>>,
}

impl CursorHub {
    pub fn update_position(&self, x: f64, y: f64, visible: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.position = Some((x, y));
        g.visible = visible;
    }

    pub fn update_image(&self, img: CursorImage) {
        let mut h = DefaultHasher::new();
        img.width.hash(&mut h);
        img.height.hash(&mut h);
        img.hot_x.to_bits().hash(&mut h);
        img.hot_y.to_bits().hash(&mut h);
        img.rgba.hash(&mut h);
        let id = h.finish().max(1);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.image = Some(Arc::new(img));
        g.image_id = id;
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
    pub(crate) cursor: SharedCursor,
}

struct PwSource {
    rx: Receiver<PwEvent>,
    stop: Arc<AtomicBool>,
    quit: Option<pipewire::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    info: StreamTarget,
}

pub(crate) enum PwEvent {
    Picture(CapturedPicture),
    Pointer,
    Lost,
}

impl PwSource {
    fn open(target: StreamTarget, cursor_hub: CursorHub) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<PwEvent>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let info = target.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        let (quit, thread) = match target.backend {
            StreamBackend::PipeWire {
                pipewire_fd,
                node_id,
            } => {
                let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
                let thread = thread::Builder::new()
                    .name(format!("pw-vid-{node_id}"))
                    .spawn(move || {
                        run_video_loop(
                            node_id,
                            pipewire_fd,
                            tx,
                            quit_rx,
                            stop_bg,
                            cursor_hub,
                            ready_tx,
                        );
                    })
                    .map_err(|e| MediaError::Other(format!("spawn pw-vid: {e}")))?;
                (Some(quit_tx), thread)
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
                quit,
                thread: Some(thread),
                info,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Relaxed);
                if let Some(q) = quit {
                    let _ = q.send(());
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
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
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

/// Shared capture hub across all Linux sessions (`MAX_SESSIONS = 4`).
pub struct LinuxCaptureHub {
    broker: Arc<dyn SessionBroker>,
    cursor: CursorHub,
}

impl LinuxCaptureHub {
    pub fn new(broker: Arc<dyn SessionBroker>) -> Arc<Self> {
        Arc::new(Self {
            broker,
            cursor: CursorHub::default(),
        })
    }

    pub fn cursor_hub(&self) -> CursorHub {
        self.cursor.clone()
    }

    pub fn open_capturer(&self, config: CaptureConfig) -> Result<Box<dyn Capturer>> {
        let target = self.broker.ensure_stream(config.display)?;
        let cursor = self.cursor.clone();
        let feed = PW_FANOUT.subscribe(config.display, || PwSource::open(target.clone(), cursor))?;
        let init_size = (feed.info().width, feed.info().height);
        Ok(Box::new(LinuxCapturer {
            feed,
            config,
            last_size: init_size,
            last_seq: 0,
            last_cursor_rect: None,
        }))
    }
}

pub struct LinuxCapturer {
    feed: Feed<PwSource>,
    config: CaptureConfig,
    last_size: (u32, u32),
    /// Last delivered picture sequence number (`0` before the first frame).
    last_seq: u64,
    /// Per-Feed last software-blended cursor rectangle (for erasing old cursor on move).
    last_cursor_rect: Option<Rect>,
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
        let pic = match self.feed.next(timeout, self.config.show_cursor) {
            Update::Idle => return Ok(CaptureEvent::Idle),
            Update::Lost => return Ok(CaptureEvent::AccessLost),
            Update::Failed(e) => return Err(e),
            Update::Pointer => match self.feed.latest() {
                Some(p) => p,
                None => return Ok(CaptureEvent::Idle),
            },
            Update::Picture(p) => p,
        };
        let sz = pic.surface.dimensions();
        if self.last_size != (0, 0) && sz != self.last_size {
            self.last_size = sz;
            self.last_seq = 0;
            self.last_cursor_rect = None;
            return Ok(CaptureEvent::ModeChanged(DisplayMode {
                width: sz.0,
                height: sz.1,
                refresh_hz: self.config.fps.max(60),
            }));
        }
        self.last_size = sz;

        let cur_cursor_rect = if self.config.show_cursor
            && pic.cursor.visible
            && let (Some((cx, cy)), Some(img)) = (pic.cursor.position, &pic.cursor.image)
        {
            cursor_rect(cx, cy, img, sz.0, sz.1)
        } else {
            None
        };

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

        let image = if self.config.show_cursor
            && pic.cursor.visible
            && let (Some((cx, cy)), Some(img)) = (pic.cursor.position, &pic.cursor.image)
        {
            let base = match &pic.surface {
                PictureSurface::Bgra(b) => Arc::clone(b),
                PictureSurface::Gpu(g) => g.readback_bgra()?,
            };
            let mut blended = (*base).clone();
            blend_cursor_bgra(&mut blended, cx, cy, img);
            NativeImage::Bgra(Arc::new(blended))
        } else {
            match &pic.surface {
                PictureSurface::Bgra(b) => NativeImage::Bgra(Arc::clone(b)),
                PictureSurface::Gpu(g) => NativeImage::Gpu(Arc::clone(g)),
            }
        };

        Ok(CaptureEvent::Frame(CapturedFrame {
            image,
            captured_at: pic.captured_at,
            dirty,
        }))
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

#[derive(Default)]
struct NegotiatedFormat {
    width: u32,
    height: u32,
    is_rgbx: bool,
}

fn run_video_loop(
    node_id: u32,
    pw_fd: Option<Arc<std::os::fd::OwnedFd>>,
    tx: SyncSender<PwEvent>,
    quit_rx: pipewire::channel::Receiver<()>,
    stop: Arc<AtomicBool>,
    cursor_hub: CursorHub,
    ready: mpsc::Sender<Result<()>>,
) {
    pipewire::init();
    let Ok(mainloop) = pipewire::main_loop::MainLoopRc::new(None) else {
        let _ = ready.send(Err(MediaError::Other("pw MainLoop::new failed".into())));
        return;
    };
    let Ok(context) = pipewire::context::ContextBox::new(mainloop.loop_(), None) else {
        let _ = ready.send(Err(MediaError::Other("pw Context::new failed".into())));
        return;
    };
    let core = if let Some(ref fd) = pw_fd {
        match fd.try_clone() {
            Ok(dup_fd) => context.connect_fd(dup_fd, None),
            Err(e) => {
                let _ = ready.send(Err(MediaError::Other(format!("dup PipeWire fd: {e}"))));
                return;
            }
        }
    } else {
        context.connect(None)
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

    let Ok(stream) = pipewire::stream::StreamBox::new(&core, "nexadesk-video", props) else {
        let _ = ready.send(Err(MediaError::Other("pw Stream::new failed".into())));
        return;
    };

    let epoch = Arc::new(AtomicU64::new(1));
    let pic_seq = Arc::new(AtomicU64::new(1));
    let frame_pool = FramePool::default();
    let fmt_state = Arc::new(Mutex::new(NegotiatedFormat::default()));
    let fmt_param = Arc::clone(&fmt_state);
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
    let mut dmabuf_locked_off = egl_cuda.is_none();

    let _listener = match stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _old, new| {
            if matches!(new, pipewire::stream::StreamState::Error(_)) {
                let _ = tx_state.try_send(PwEvent::Lost);
            }
        })
        .param_changed(move |_, _, id, param| {
            if id != libspa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else { return };
            let mut info = libspa::param::video::VideoInfoRaw::new();
            if info.parse(param).is_ok() {
                let size = info.size();
                let is_rgbx = matches!(
                    info.format(),
                    libspa::param::video::VideoFormat::RGBx
                        | libspa::param::video::VideoFormat::RGBA
                );
                let mut g = fmt_param.lock().unwrap_or_else(|e| e.into_inner());
                g.width = size.width;
                g.height = size.height;
                g.is_rgbx = is_rgbx;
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
            let mut sync_points: Option<(u64, u64)> = None;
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
                            let tl = &*(m.data as *const libspa::sys::spa_meta_sync_timeline);
                            sync_points = Some((tl.acquire_point, tl.release_point));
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
                                if mc.bitmap_offset > 0
                                    && (mc.bitmap_offset as usize)
                                        + std::mem::size_of::<libspa::sys::spa_meta_bitmap>()
                                        <= m.size as usize
                                {
                                    let bm_ptr = (m.data as *const u8)
                                        .add(mc.bitmap_offset as usize)
                                        as *const libspa::sys::spa_meta_bitmap;
                                    let bm = &*bm_ptr;
                                    if bm.size.width > 0 && bm.size.height > 0 && bm.stride > 0 {
                                        let data_off = mc.bitmap_offset as usize + bm.offset as usize;
                                        let needed = (bm.size.height as usize) * (bm.stride as usize);
                                        if data_off + needed <= m.size as usize {
                                            let src = std::slice::from_raw_parts(
                                                (m.data as *const u8).add(data_off),
                                                needed,
                                            );
                                            let mut rgba = Vec::with_capacity(
                                                (bm.size.width * bm.size.height * 4) as usize,
                                            );
                                            let is_bgra = bm.format
                                                == libspa::sys::SPA_VIDEO_FORMAT_BGRA
                                                || bm.format
                                                    == libspa::sys::SPA_VIDEO_FORMAT_BGRx;
                                            for row in 0..bm.size.height as usize {
                                                let r = &src[row * bm.stride as usize..];
                                                for col in 0..bm.size.width as usize {
                                                    let p = col * 4;
                                                    if is_bgra {
                                                        rgba.push(r[p + 2]);
                                                        rgba.push(r[p + 1]);
                                                        rgba.push(r[p]);
                                                        rgba.push(r[p + 3]);
                                                    } else {
                                                        rgba.extend_from_slice(&r[p..p + 4]);
                                                    }
                                                }
                                            }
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
            }

            let fmt = {
                let g = fmt_state.lock().unwrap_or_else(|e| e.into_inner());
                (g.width, g.height, g.is_rgbx)
            };
            if fmt.0 == 0 || fmt.1 == 0 {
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
                if cursor_changed {
                    let _ = tx.try_send(PwEvent::Pointer);
                }
                return;
            }

            let d0 = &datas[0];
            if d0.chunk.is_null() {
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
                fmt.0 * 4
            };

            if size == 0 {
                if cursor_changed {
                    let _ = tx.try_send(PwEvent::Pointer);
                }
                return;
            }

            // Safe in-callback DMA-BUF zero-copy path (NVIDIA EGL-CUDA):
            // Requires SPA_META_SyncTimeline on NVIDIA; imports + GPU-copies into owned
            // pooled CUDA surface synchronously before `_pw_guard` requeues `pw_buffer`.
            if d0.type_ == libspa::sys::SPA_DATA_DmaBuf && !dmabuf_locked_off {
                if let Some(ref importer) = egl_cuda {
                    let sync_fds: Vec<i32> = datas
                        .iter()
                        .skip(1)
                        .filter(|d| d.type_ == libspa::sys::SPA_DATA_SyncObj && d.fd >= 0)
                        .map(|d| d.fd as i32)
                        .collect();
                    let timeline = sync_points.and_then(|(acq_pt, rel_pt)| {
                        let acq_fd = *sync_fds.first()?;
                        let rel_fd = *sync_fds.get(1).unwrap_or(&acq_fd);
                        Some(SyncTimelineInfo {
                            acquire_fd: acq_fd,
                            acquire_point: acq_pt,
                            release_fd: rel_fd,
                            release_point: rel_pt,
                        })
                    });
                    if timeline.is_none() {
                        // Mandatory SPA_META_SyncTimeline absent on NVIDIA -> lock to FramePool MemFd.
                        eprintln!(
                            "[nexa-media/pipewire] NVIDIA DMA-BUF missing SPA_META_SyncTimeline; locking stream to FramePool MemFd"
                        );
                        dmabuf_locked_off = true;
                    } else if d0.fd >= 0 {
                        // DRM_FORMAT_XRGB8888 ('XR24') / DRM_FORMAT_XBGR8888 ('XB24')
                        let fourcc: u32 = if fmt.2 { 0x3432_4258 } else { 0x3432_5258 };
                        let content_epoch = epoch.fetch_add(1, Relaxed);
                        match importer.import_in_callback(
                            d0.fd as i32,
                            fourcc,
                            fmt.0,
                            fmt.1,
                            stride,
                            offset as u32,
                            0x00ff_ffff_ffff_ffffu64, // DRM_FORMAT_MOD_INVALID (implicit modifier)
                            content_epoch,
                            timeline,
                        ) {
                            Ok(gpu_surf) => {
                                let seq = pic_seq.fetch_add(1, Relaxed);
                                let pic = CapturedPicture {
                                    seq,
                                    surface: PictureSurface::Gpu(gpu_surf),
                                    captured_at,
                                    dirty: Vec::new(), // Drop dirty-row partial upload on GPU zero-copy path
                                    cursor: cursor_hub.snapshot(),
                                };
                                let _ = tx.try_send(PwEvent::Picture(pic));
                                return;
                            }
                            Err(e) => {
                                eprintln!(
                                    "[nexa-media/pipewire] EGL-CUDA DMA-BUF import failed ({e}); locking stream to FramePool MemFd"
                                );
                                dmabuf_locked_off = true;
                            }
                        }
                    }
                }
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
            if let Some(data) = pixels {
                if let Some(needed) = (fmt.1 as usize).checked_mul(stride as usize)
                    && stride >= fmt.0.saturating_mul(4)
                    && data.len() >= needed
                {
                    let content_epoch = epoch.fetch_add(1, Relaxed);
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
                        cursor: cursor_hub.snapshot(),
                    };
                    let _ = tx.try_send(PwEvent::Picture(pic));
                }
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
    let fmt_pod = build_video_format_pod();
    let mut params = [libspa::pod::Pod::from_bytes(&fmt_pod).unwrap()];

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
    let _attached = quit_rx.attach(mainloop.loop_(), move |_| {
        if let Some(ml) = loop_weak.upgrade() {
            ml.quit();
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
        let uevent = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/uevent")).ok()?;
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

fn build_video_format_pod() -> Vec<u8> {
    use libspa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value, ValueArray};
    use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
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
            Property {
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
            },
            Property {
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
            },
            Property {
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
            },
        ],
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
}
