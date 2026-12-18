//! Pure-Rust `ext-image-copy-capture-v1` video frame capture loop for
//! [`super::broker::ExtWaylandBroker`].
//!
//! Captures frames from a `wl_output` via `ext_output_image_capture_source_manager_v1`
//! + `ext_image_copy_capture_manager_v1` into a `memfd_create` `wl_shm` buffer, copies
//! pixels into our bounded [`FramePool`] with monotonic `seq` + compositor `damage`
//! rectangles, and feeds directly into the shared `Fanout` / `LinuxCapturer` pipeline.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::Relaxed},
    mpsc::{self, SyncSender},
};
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1,
};

use crate::frame::{BgraFrame, FramePool};
use crate::{MediaError, Rect, Result};

use super::broker::connect_wayland;
use super::pipewire::{CapturedPicture, CursorHub, PictureSurface, PwEvent};

const MAX_DIM: u32 = 16_384;
const POLL_SLICE_MS: i32 = 50;
const INIT_TIMEOUT: Duration = Duration::from_secs(5);

struct ShmBuffer {
    _fd: OwnedFd,
    ptr: *mut u8,
    byte_len: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
}

impl ShmBuffer {
    fn create(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<CaptureState>,
        width: u32,
        height: u32,
        format: wl_shm::Format,
    ) -> Result<Self> {
        if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
            return Err(MediaError::Other(format!(
                "invalid ext-image-copy-capture dimensions {width}x{height}"
            )));
        }
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| MediaError::Other("SHM stride overflow".into()))?;
        let byte_len_u64 = u64::from(stride)
            .checked_mul(u64::from(height))
            .ok_or_else(|| MediaError::Other("SHM byte_len overflow".into()))?;
        let byte_len = usize::try_from(byte_len_u64)
            .map_err(|_| MediaError::Other("SHM byte_len exceeds usize".into()))?;
        let byte_len_i32 = i32::try_from(byte_len)
            .map_err(|_| MediaError::Other("SHM byte_len exceeds wl_shm i32".into()))?;

        let raw_fd = unsafe { libc::memfd_create(c"nexa-ext-cap".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(MediaError::Other(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), byte_len as libc::off_t) } != 0 {
            return Err(MediaError::Other(format!(
                "ftruncate SHM buffer failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                byte_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(MediaError::Other(format!(
                "mmap SHM buffer failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let pool = shm.create_pool(fd.as_fd(), byte_len_i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );

        Ok(Self {
            _fd: fd,
            ptr: mapped.cast::<u8>(),
            byte_len,
            width,
            height,
            stride,
            format,
            pool,
            buffer,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.byte_len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        if !self.ptr.is_null() && self.byte_len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast(), self.byte_len);
            }
            self.ptr = ptr::null_mut();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameOutcome {
    Pending,
    Ready,
    Failed(ext_image_copy_capture_frame_v1::FailureReason),
}

struct BoundOutput {
    global_name: u32,
    proxy: wl_output::WlOutput,
    name: String,
}

#[derive(Default)]
struct CaptureState {
    shm: Option<wl_shm::WlShm>,
    source_mgr:
        Option<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1>,
    capture_mgr: Option<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1>,
    outputs: Vec<BoundOutput>,

    // Latest negotiated session constraints
    pending_width: u32,
    pending_height: u32,
    pending_formats: Vec<wl_shm::Format>,
    width: u32,
    height: u32,
    shm_format: Option<wl_shm::Format>,
    constraints_ready: bool,
    constraints_changed: bool,
    session_stopped: bool,

    // Active frame state
    frame_damage: Vec<Rect>,
    frame_outcome: Option<FrameOutcome>,
}

fn pick_shm_format(formats: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    // Prefer native little-endian BGRX/BGRA (zero swizzle into NexaDesk BgraFrame).
    for &preferred in &[
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
    ] {
        if formats.contains(&preferred) {
            return Some(preferred);
        }
    }
    None
}

fn copy_shm_to_bgra(src: &[u8], dst: &mut [u8], format: wl_shm::Format) {
    debug_assert_eq!(src.len(), dst.len());
    match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => {
            // Little-endian XRGB8888 / ARGB8888 in memory is B, G, R, X/A == BGRA.
            dst.copy_from_slice(src);
        }
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => {
            // Little-endian XBGR8888 / ABGR8888 in memory is R, G, B, X/A -> swap R & B.
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xff;
            }
        }
        _ => {
            dst.copy_from_slice(src);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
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
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "wl_output" => {
                    let idx = state.outputs.len();
                    let proxy = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(4),
                        qh,
                        idx,
                    );
                    state.outputs.push(BoundOutput {
                        global_name: name,
                        proxy,
                        name: String::new(),
                    });
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.source_mgr = Some(
                        registry.bind::<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.capture_mgr = Some(
                        registry.bind::<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(out) = state.outputs.get_mut(idx)
        {
            out.name = name;
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, ()>
    for CaptureState
{
    fn event(
        _state: &mut Self,
        _proxy: &ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        _event: ext_output_image_capture_source_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_capture_source_v1::ExtImageCaptureSourceV1, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        _event: ext_image_capture_source_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
        _event: ext_image_copy_capture_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()>
    for CaptureState
{
    fn event(
        state: &mut Self,
        _proxy: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.pending_width = width;
                state.pending_height = height;
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                if let WEnum::Value(fmt) = format {
                    state.pending_formats.push(fmt);
                }
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                if state.pending_width > 0 && state.pending_height > 0 {
                    let chosen = pick_shm_format(&state.pending_formats);
                    if chosen.is_some() {
                        state.width = state.pending_width;
                        state.height = state.pending_height;
                        state.shm_format = chosen;
                        state.constraints_ready = true;
                        state.constraints_changed = true;
                    }
                }
                state.pending_formats.clear();
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                state.session_stopped = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 && state.width > 0 && state.height > 0 {
                    let x0 = x.clamp(0, state.width as i32) as u32;
                    let y0 = y.clamp(0, state.height as i32) as u32;
                    let x1 = x.saturating_add(width).clamp(0, state.width as i32) as u32;
                    let y1 = y.saturating_add(height).clamp(0, state.height as i32) as u32;
                    if x1 > x0 && y1 > y0 {
                        state.frame_damage.push(Rect {
                            x: x0,
                            y: y0,
                            w: x1 - x0,
                            h: y1 - y0,
                        });
                    }
                }
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                state.frame_outcome = Some(FrameOutcome::Ready);
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                let r = match reason {
                    WEnum::Value(v) => v,
                    WEnum::Unknown(_) => ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                };
                state.frame_outcome = Some(FrameOutcome::Failed(r));
            }
            _ => {}
        }
    }
}

/// Pumps the Wayland event queue once with a bounded `poll()` timeout so `stop`
/// cancellation always completes promptly without hanging on an idle compositor.
fn pump_once(
    conn: &Connection,
    queue: &mut EventQueue<CaptureState>,
    state: &mut CaptureState,
    timeout_ms: i32,
) -> Result<()> {
    queue
        .dispatch_pending(state)
        .map_err(|e| MediaError::Other(format!("Wayland dispatch: {e}")))?;
    conn.flush()
        .map_err(|e| MediaError::Other(format!("Wayland flush: {e}")))?;

    if let Some(guard) = conn.prepare_read() {
        let mut pfd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    return Err(MediaError::Other(format!("Wayland read: {e}")));
                }
            }
        } else if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(MediaError::Other(format!("Wayland poll: {err}")));
            }
        }
    }

    queue
        .dispatch_pending(state)
        .map_err(|e| MediaError::Other(format!("Wayland dispatch: {e}")))?;
    Ok(())
}

/// Runs the `ext-image-copy-capture-v1` capture thread for one Wayland output.
pub(crate) fn run_ext_capture_loop(
    wayland_display: Option<String>,
    output_name: String,
    tx: SyncSender<PwEvent>,
    stop: Arc<AtomicBool>,
    cursor_hub: CursorHub,
    ready_tx: mpsc::Sender<Result<()>>,
) {
    let conn = match connect_wayland(wayland_display.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let mut queue = conn.new_event_queue::<CaptureState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = CaptureState::default();
    if let Err(e) = queue.roundtrip(&mut state) {
        let _ = ready_tx.send(Err(MediaError::Other(format!("Wayland registry: {e}"))));
        return;
    }
    // Second roundtrip to receive wl_output.name events.
    if let Err(e) = queue.roundtrip(&mut state) {
        let _ = ready_tx.send(Err(MediaError::Other(format!("Wayland output info: {e}"))));
        return;
    }

    let Some(shm) = state.shm.clone() else {
        let _ = ready_tx.send(Err(MediaError::Unsupported("compositor missing wl_shm")));
        return;
    };
    let Some(source_mgr) = state.source_mgr.clone() else {
        let _ = ready_tx.send(Err(MediaError::Unsupported(
            "compositor missing ext_output_image_capture_source_manager_v1",
        )));
        return;
    };
    let Some(capture_mgr) = state.capture_mgr.clone() else {
        let _ = ready_tx.send(Err(MediaError::Unsupported(
            "compositor missing ext_image_copy_capture_manager_v1",
        )));
        return;
    };

    let target_output = state
        .outputs
        .iter()
        .find(|o| !output_name.is_empty() && o.name == output_name)
        .or_else(|| {
            output_name
                .strip_prefix("wl-output-")
                .and_then(|n| n.parse::<u32>().ok())
                .and_then(|id| state.outputs.iter().find(|o| o.global_name == id))
        })
        .or_else(|| state.outputs.first())
        .map(|o| o.proxy.clone());

    let Some(output_proxy) = target_output else {
        let _ = ready_tx.send(Err(MediaError::Other(
            "no wl_output available for ext-image-copy-capture".into(),
        )));
        return;
    };

    let source = source_mgr.create_source(&output_proxy, &qh, ());
    let session = capture_mgr.create_session(
        &source,
        ext_image_copy_capture_manager_v1::Options::PaintCursors,
        &qh,
        (),
    );

    // Wait for initial buffer constraints (`done`).
    let deadline = Instant::now() + INIT_TIMEOUT;
    while !state.constraints_ready && !state.session_stopped && !stop.load(Relaxed) {
        if Instant::now() >= deadline {
            let _ = ready_tx.send(Err(MediaError::Other(
                "ext-image-copy-capture session constraints timed out".into(),
            )));
            session.destroy();
            source.destroy();
            return;
        }
        if let Err(e) = pump_once(&conn, &mut queue, &mut state, POLL_SLICE_MS) {
            let _ = ready_tx.send(Err(e));
            session.destroy();
            source.destroy();
            return;
        }
    }

    if state.session_stopped || state.shm_format.is_none() || state.width == 0 || state.height == 0
    {
        let _ = ready_tx.send(Err(MediaError::Other(
            "ext-image-copy-capture session stopped or advertised no supported SHM format".into(),
        )));
        session.destroy();
        source.destroy();
        return;
    }

    let _ = ready_tx.send(Ok(()));

    let frame_pool = FramePool::new(4);
    let mut shm_buf: Option<ShmBuffer> = None;
    let mut seq: u64 = 0;
    let mut consecutive_errors: u32 = 0;

    while !stop.load(Relaxed) && !state.session_stopped {
        if state.constraints_changed || shm_buf.is_none() {
            let Some(fmt) = state.shm_format else {
                break;
            };
            match ShmBuffer::create(&shm, &qh, state.width, state.height, fmt) {
                Ok(buf) => {
                    shm_buf = Some(buf);
                    state.constraints_changed = false;
                }
                Err(e) => {
                    eprintln!("[nexa-media/ext-wayland] SHM buffer allocation failed: {e}");
                    break;
                }
            }
        }

        let Some(ref buf) = shm_buf else {
            break;
        };

        state.frame_damage.clear();
        state.frame_outcome = Some(FrameOutcome::Pending);

        let frame = session.create_frame(&qh, ());
        frame.attach_buffer(&buf.buffer);
        frame.damage_buffer(0, 0, buf.width as i32, buf.height as i32);
        frame.capture();

        while !stop.load(Relaxed)
            && !state.session_stopped
            && state.frame_outcome == Some(FrameOutcome::Pending)
        {
            if let Err(e) = pump_once(&conn, &mut queue, &mut state, POLL_SLICE_MS) {
                eprintln!("[nexa-media/ext-wayland] capture loop error: {e}");
                state.session_stopped = true;
                break;
            }
        }

        frame.destroy();

        match state.frame_outcome {
            Some(FrameOutcome::Ready) => {
                consecutive_errors = 0;
                seq = seq.saturating_add(1);
                let mut pooled = frame_pool.acquire(buf.byte_len);
                copy_shm_to_bgra(buf.as_slice(), &mut pooled, buf.format);
                let bgra = Arc::new(BgraFrame {
                    width: buf.width,
                    height: buf.height,
                    stride: buf.stride,
                    content_epoch: seq,
                    data: pooled,
                });
                let dirty = if seq == 1 {
                    Vec::new()
                } else {
                    std::mem::take(&mut state.frame_damage)
                };
                let pic = CapturedPicture {
                    seq,
                    surface: PictureSurface::Bgra(bgra),
                    captured_at: Instant::now(),
                    dirty,
                    cursor: cursor_hub.snapshot(),
                };
                if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(PwEvent::Picture(pic))
                {
                    break;
                }
            }
            Some(FrameOutcome::Failed(
                ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
            )) => {
                // Reallocate SHM buffer on next iteration after latest constraints arrive.
                shm_buf = None;
                state.constraints_changed = true;
                let _ = pump_once(&conn, &mut queue, &mut state, POLL_SLICE_MS);
            }
            Some(FrameOutcome::Failed(
                ext_image_copy_capture_frame_v1::FailureReason::Stopped,
            )) => {
                state.session_stopped = true;
                break;
            }
            Some(FrameOutcome::Failed(_)) => {
                consecutive_errors += 1;
                if consecutive_errors >= 10 {
                    state.session_stopped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {}
        }
    }

    drop(shm_buf);
    session.destroy();
    source.destroy();
    let _ = conn.flush();
    let _ = tx.try_send(PwEvent::Lost);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_shm_format_prefers_native_bgra_before_swizzle() {
        assert_eq!(
            pick_shm_format(&[wl_shm::Format::Xbgr8888, wl_shm::Format::Xrgb8888]),
            Some(wl_shm::Format::Xrgb8888)
        );
        assert_eq!(
            pick_shm_format(&[wl_shm::Format::Abgr8888]),
            Some(wl_shm::Format::Abgr8888)
        );
        assert_eq!(pick_shm_format(&[wl_shm::Format::Rgb565]), None);
    }

    #[test]
    fn copy_shm_to_bgra_swizzles_xbgr_cleanly() {
        // Little-endian XBGR8888: [R=0x11, G=0x22, B=0x33, X=0x00]
        let src = [0x11, 0x22, 0x33, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
        let mut dst = [0u8; 8];
        copy_shm_to_bgra(&src, &mut dst, wl_shm::Format::Xbgr8888);
        assert_eq!(dst, [0x33, 0x22, 0x11, 0xff, 0xcc, 0xbb, 0xaa, 0xff]);
    }
}
