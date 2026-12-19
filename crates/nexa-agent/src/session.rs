//! One host session, from `SessionAccept` to close.
//!
//! Permissions are enforced by construction: without `input` no [`InjectThread`] is
//! created, without `clipboard` the pasteboard is never opened, and in both cases the
//! matching stream is refused.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use nexa_media::{
    CaptureConfig, Capturer, Encoder, EncoderConfig, MediaError, sw_probe::SwEncodeProfile,
};
use nexa_net::rate::RateConfig;
use nexa_session::rendezvous::link::Link;
use nexa_session::{
    SessionError,
    budget::EncodeBudget,
    bulk::BulkLimiter,
    clip::{ClipCallbacks, ClipChannel, ClipDirection, ClipProgress, ClipSession, ClipStage},
    cursor::{InjectHistory, StreamGeometry},
    framed::{FramedRecv, FramedSend, accept_bi, accept_uni},
    handshake::{ControlChannel, FLUSH_TIMEOUT, HANDSHAKE_TIMEOUT, HostAccepted},
    host::{
        HostOptions, HostParams, HostStreamHandle, HostTransport, MAX_STREAMS, RebuildReason,
        Rebuilt, StreamRebuilder,
    },
    input::{InjectThread, PointMap, pump_input_stream},
    negotiate::{self, Chosen},
    proto::{
        CloseReason, ControlBody, ControlMsg, DisplaysChanged, Goodbye, LINES_AUTO, LINES_NATIVE,
        StreamClosed, StreamQuality, StreamRequest, close,
    },
    transfer::{self, CONFIRM_TIMEOUT, TransferConfig, Transfers},
};
use nexa_wire::{
    control::{Caps, FocusContext, Mode, StreamConfig},
    framing::StreamType,
};
use quinn::Connection;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use crate::{
    AgentEvent, AgentUi, FileSettings, Platform, ScreenInfo, SessionInfo,
    host_audio::AudioSwitch,
    host_cursor::{CursorControl, CursorThread, TrackingSink},
};

/// Mode switches rebuild the pipeline, so a viewer cannot make that happen in a loop.
const MIN_REBUILD_INTERVAL: Duration = Duration::from_millis(500);
const MIN_BITRATE: u32 = 8_000_000;
const MAX_BITRATE: u32 = 60_000_000;

pub(crate) struct SessionEnv {
    pub platform: Arc<dyn Platform>,
    pub ui: Arc<dyn AgentUi>,
    pub focus: watch::Receiver<Option<FocusContext>>,
    pub caps: Caps,
    pub device: nexa_clip::DeviceId,
    pub files: FileSettings,
    /// Starts a shell for a viewer granted the terminal.
    pub shell: crate::shell::Spawner,
    /// Shared host-wide CPU encode-budget controller across all active streams.
    pub budget: Arc<EncodeBudget>,
    /// Shared host-wide virtual-display resize guard & crash-restore journal (Phase 3).
    pub display_resize: Arc<crate::agent::DisplayResizeGuard>,
}

/// The running session's transfers, for [`crate::Agent::send_files`] and friends.
pub(crate) type FileSlot = Arc<Mutex<Option<Transfers>>>;

#[derive(Clone)]
struct StreamGeom {
    screen: ScreenInfo,
    stream: (u32, u32),
    display_index: u32,
}

struct GeometryState {
    multi_stream: bool,
    streams: HashMap<u8, StreamGeom>,
    /// Snapshot of all host displays for cross-monitor drag virtual-desktop resolution.
    all_displays: Vec<ScreenInfo>,
}

/// Maps wire pixels to host logical points (§7.7), tracking every active stream on the
/// connection. When `multi_stream` is negotiated (`max_streams > 1`), wire `display`
/// fields address `stream_id` (mapped to the stream's bound display) instead of a mutable
/// display list index; legacy viewers retain display-index semantics.
pub(crate) struct Geometry {
    state: Mutex<GeometryState>,
}

impl Geometry {
    pub(crate) fn new(multi_stream: bool, all_displays: Vec<ScreenInfo>) -> Self {
        Self {
            state: Mutex::new(GeometryState {
                multi_stream,
                streams: HashMap::new(),
                all_displays,
            }),
        }
    }

    pub(crate) fn new_single(screen: ScreenInfo, stream: (u32, u32), display_index: u32) -> Self {
        let mut streams = HashMap::new();
        let all_displays = vec![screen.clone()];
        streams.insert(
            0,
            StreamGeom {
                screen,
                stream,
                display_index,
            },
        );
        Self {
            state: Mutex::new(GeometryState {
                multi_stream: false,
                streams,
                all_displays,
            }),
        }
    }

    pub(crate) fn set_stream(
        &self,
        stream_id: u8,
        screen: ScreenInfo,
        stream: (u32, u32),
        display_index: u32,
        all_displays: Option<Vec<ScreenInfo>>,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(all) = all_displays {
            st.all_displays = all;
        }
        st.streams.insert(
            stream_id,
            StreamGeom {
                screen,
                stream,
                display_index,
            },
        );
    }

    pub(crate) fn remove_stream(&self, stream_id: u8) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .streams
            .remove(&stream_id);
    }

    pub(crate) fn primary_state(&self) -> (ScreenInfo, (u32, u32), u32) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let g = st
            .streams
            .get(&0)
            .or_else(|| st.streams.values().next())
            .expect("geometry has at least one stream");
        (g.screen.clone(), g.stream, g.display_index)
    }
}

fn contains_point(screen: &ScreenInfo, x: f64, y: f64) -> bool {
    let rx = x - screen.origin_points.0;
    let ry = y - screen.origin_points.1;
    (0.0..screen.size_points.0).contains(&rx) && (0.0..screen.size_points.1).contains(&ry)
}

impl PointMap for Geometry {
    fn to_points(&self, display: u32, x: i32, y: i32) -> Option<(f64, f64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let geom = if st.multi_stream {
            let sid = u8::try_from(display).ok()?;
            st.streams.get(&sid)?
        } else {
            let g = st.streams.get(&0)?;
            if g.display_index != display {
                return None;
            }
            g
        };
        let (sw, sh) = (f64::from(geom.stream.0.max(1)), f64::from(geom.stream.1.max(1)));
        let in_bounds = f64::from(x) >= 0.0
            && f64::from(x) < sw
            && f64::from(y) >= 0.0
            && f64::from(y) < sh;
        if in_bounds {
            return Some(pixels_to_points(&geom.screen, geom.stream, x, y));
        }
        // Cross-monitor drag support: only when multi-stream is negotiated, allow
        // coordinates outside the originating stream if they land on another currently
        // active negotiated display stream (never escaping to unviewed monitors).
        if st.multi_stream && st.streams.len() > 1 {
            let vx = geom.screen.origin_points.0 + f64::from(x) * geom.screen.size_points.0 / sw;
            let vy = geom.screen.origin_points.1 + f64::from(y) * geom.screen.size_points.1 / sh;
            if st
                .streams
                .values()
                .any(|other| contains_point(&other.screen, vx, vy))
            {
                return Some((vx, vy));
            }
        }
        Some(pixels_to_points(&geom.screen, geom.stream, x, y))
    }
}

impl StreamGeometry for Geometry {
    fn points_to_stream(&self, x: f64, y: f64) -> Option<(u32, i32, i32)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<u8> = st.streams.keys().copied().collect();
        ids.sort_unstable();
        for sid in ids {
            let g = &st.streams[&sid];
            if let Some((px, py)) = points_to_pixels(&g.screen, g.stream, x, y) {
                let target = if st.multi_stream {
                    u32::from(sid)
                } else {
                    g.display_index
                };
                return Some((target, px, py));
            }
        }
        None
    }

    fn stream_pixels_per_point(&self) -> f64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(g) = st.streams.get(&0).or_else(|| st.streams.values().next()) else {
            return 1.0;
        };
        f64::from(g.stream.0) / g.screen.size_points.0.max(1.0)
    }
}

/// The inverse of [`pixels_to_points`]; `None` off the display.
fn points_to_pixels(screen: &ScreenInfo, stream: (u32, u32), x: f64, y: f64) -> Option<(i32, i32)> {
    let (rx, ry) = (x - screen.origin_points.0, y - screen.origin_points.1);
    let (w, h) = screen.size_points;
    if !(0.0..w).contains(&rx) || !(0.0..h).contains(&ry) {
        return None;
    }
    let px = (rx * f64::from(stream.0) / w).floor() as i32;
    let py = (ry * f64::from(stream.1) / h).floor() as i32;
    Some((px, py))
}

fn pixels_to_points(screen: &ScreenInfo, stream: (u32, u32), x: i32, y: i32) -> (f64, f64) {
    let (sw, sh) = (f64::from(stream.0.max(1)), f64::from(stream.1.max(1)));
    // Clamped so a bad coordinate cannot reach another display.
    let (px, py) = (
        f64::from(x).clamp(0.0, sw - 1.0),
        f64::from(y).clamp(0.0, sh - 1.0),
    );
    (
        screen.origin_points.0 + px * screen.size_points.0 / sw,
        screen.origin_points.1 + py * screen.size_points.1 / sh,
    )
}

struct Pipeline {
    capturer: Box<dyn Capturer>,
    encoder: Box<dyn Encoder>,
    config: StreamConfig,
    /// The platform's id of the streamed display (`CaptureConfig::display`).
    display_id: u32,
}

/// Builds capture and encode for the current display and the viewer's request.
struct Builder {
    platform: Arc<dyn Platform>,
    host: Caps,
    viewer: Caps,
    geometry: Arc<Geometry>,
    /// §6.9: the cursor goes into the video unless the viewer draws it, which it
    /// does only outside game mode and only when its pointer drives this one.
    viewer_draws_cursor: bool,
    cursor: Arc<CursorControl>,
    budget: Arc<EncodeBudget>,
}

/// What the viewer asked of the picture beyond mode, frame rate and display (§6.7):
/// how good it may be, and how many lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct View {
    quality: StreamQuality,
    lines: u32,
    window: (u32, u32),
}

/// The smallest window a picture is fitted to: below it, text would be lost.
const SMALLEST_WINDOW: (u32, u32) = (640, 360);

impl View {
    fn of(r: &StreamRequest) -> Self {
        // When the viewer asked to match the host virtual display to its window, stream
        // the matched display at native pixels unless an explicit line cap was set.
        let lines = if r.match_display && r.lines == LINES_AUTO {
            LINES_NATIVE
        } else {
            r.lines
        };
        Self {
            quality: StreamQuality::try_from(r.quality).unwrap_or(StreamQuality::Auto),
            lines,
            window: (r.window_w, r.window_h),
        }
    }

    /// The box the picture must fit in, on top of what the codec allows.
    fn bound(&self) -> (u32, u32) {
        const ANY: (u32, u32) = (u32::MAX, u32::MAX);
        match (self.lines, self.quality) {
            (LINES_NATIVE, _) => ANY,
            (n, _) if n > LINES_NATIVE => (u32::MAX, n),
            (_, StreamQuality::Clear) => ANY,
            (_, StreamQuality::Weak) => (u32::MAX, 720),
            // As large as the viewer's window shows it; no window said, the host's own.
            _ if self.window.0 == 0 || self.window.1 == 0 => ANY,
            _ => (
                self.window.0.max(SMALLEST_WINDOW.0),
                self.window.1.max(SMALLEST_WINDOW.1),
            ),
        }
    }

    /// What decides the picture's size: a change in it means a new pipeline.
    fn size_key(&self) -> (u32, u32) {
        self.bound()
    }

    /// The highest frame rate this quality wants; 0 for no limit.
    fn fps_cap(&self) -> u32 {
        if self.quality == StreamQuality::Weak {
            30
        } else {
            0
        }
    }

    /// The most the rate controller may send.
    fn ceiling_bps(&self) -> u64 {
        match self.quality {
            StreamQuality::Auto | StreamQuality::Clear => MAX_RATE_BPS,
            StreamQuality::Balanced => 12_000_000,
            StreamQuality::Weak => 2_500_000,
        }
    }
}

/// The rate controller's ceiling when the viewer sets none.
const MAX_RATE_BPS: u64 = 200_000_000;

fn bitrate_for(w: u32, h: u32, fps: u32) -> u32 {
    let bits = f64::from(w) * f64::from(h) * f64::from(fps) * 0.1;
    (bits as u32).clamp(MIN_BITRATE, MAX_BITRATE)
}

fn media_err(e: String) -> MediaError {
    MediaError::Other(e)
}

/// Display `index` of the platform's list (§3.6: `Display.id` is the index), with
/// disambiguated stable UIDs.
pub(crate) fn display_at(platform: &dyn Platform, index: u32) -> nexa_media::Result<ScreenInfo> {
    let mut displays = platform.displays().map_err(media_err)?;
    crate::disambiguate_display_uids(&mut displays);
    if (index as usize) < displays.len() {
        Ok(displays.swap_remove(index as usize))
    } else {
        Err(MediaError::Other(format!("there is no display {index}")))
    }
}

/// Resolves a requested display by `display_uid` (strictly preferred when non-zero; stale
/// UIDs are rejected rather than falling back to a mutable list index) or by legacy `index`.
fn resolve_display(
    platform: &dyn Platform,
    index: u32,
    uid: u64,
) -> nexa_media::Result<(ScreenInfo, u32, Vec<ScreenInfo>)> {
    let mut displays = platform.displays().map_err(media_err)?;
    crate::disambiguate_display_uids(&mut displays);
    if uid != 0 {
        let pos = displays
            .iter()
            .position(|d| d.uid == uid)
            .ok_or_else(|| MediaError::Other(format!("display uid {uid:#x} not found")))?;
        let screen = displays[pos].clone();
        Ok((screen, pos as u32, displays))
    } else if (index as usize) < displays.len() {
        let screen = displays[index as usize].clone();
        Ok((screen, index, displays))
    } else {
        Err(MediaError::Other(format!("there is no display {index}")))
    }
}

/// Whether a display with this id is in the list now. A list that cannot be read says
/// nothing, so the id is taken to be there.
fn display_listed(platform: &dyn Platform, uid: u64) -> bool {
    platform.displays().map_or(true, |mut displays| {
        crate::disambiguate_display_uids(&mut displays);
        displays.iter().any(|d| d.uid == uid)
    })
}

impl Builder {
    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        stream_id: u8,
        mode: Mode,
        fps: u32,
        display: u32,
        display_uid: u64,
        view: View,
        degrade_rung: u8,
        force_software: bool,
    ) -> nexa_media::Result<Pipeline> {
        let Chosen {
            codec,
            chroma,
            max_w,
            max_h,
        } = negotiate::choose(&self.host, &self.viewer, mode)
            .ok_or(MediaError::Unsupported("no common codec"))?;
        let (screen, resolved_index, all_displays) =
            resolve_display(&*self.platform, display, display_uid)?;
        let (bound_w, bound_h) = view.bound();
        let use_sw = force_software || !self.platform.hardware_encoder_active();
        let sw_profile = use_sw.then(|| {
            let p = self
                .platform
                .sw_profile()
                .unwrap_or_else(SwEncodeProfile::conservative_default);
            self.budget.set_host_mpix_per_sec(p.host_mpix_per_sec);
            p
        });
        let (w, h) = if let Some(ref p) = sw_profile {
            let max_pixels = negotiate::degrade_rung_pixels(p.max_pixels, degrade_rung);
            negotiate::fit_area(
                screen.size_pixels.0,
                screen.size_pixels.1,
                max_pixels,
                p.max_edge,
                max_w.min(bound_w),
                max_h.min(bound_h),
            )
        } else {
            negotiate::fit_size(
                screen.size_pixels.0,
                screen.size_pixels.1,
                max_w.min(bound_w),
                max_h.min(bound_h),
            )
        };
        let host_max_fps = sw_profile.as_ref().map_or(self.host.max_fps, |p| {
            self.host.max_fps.min(p.fps_for(w, h, degrade_rung))
        });
        let fps = negotiate::choose_fps(
            fps,
            mode,
            host_max_fps,
            self.viewer.max_fps,
            screen.refresh_hz,
        );
        let fps = match view.fps_cap() {
            0 => fps,
            cap => fps.min(cap),
        };
        let viewer_cursor = self.viewer_draws_cursor && mode != Mode::Game;
        let capturer = self.platform.capturer(CaptureConfig {
            display: screen.display_id,
            width: w,
            height: h,
            fps,
            show_cursor: !viewer_cursor,
            chroma,
        })?;
        let mut bitrate = bitrate_for(w, h, fps).min(view.ceiling_bps() as u32);
        if let Some(ref p) = sw_profile {
            bitrate = bitrate.min(p.max_bitrate_bps);
        }
        let encoder = match self.platform.encoder_for(
            EncoderConfig {
                codec,
                chroma,
                mode,
                width: w,
                height: h,
                fps,
                bitrate_bps: bitrate,
            },
            force_software,
        ) {
            Ok(enc) => enc,
            Err(MediaError::NeedsRebuild(_)) if !force_software => {
                // Advertised hardware encoder failed to initialize: release the attempted
                // capturer and retry once on the software tier with clamped geometry/FPS.
                drop(capturer);
                return self.build(
                    stream_id,
                    mode,
                    fps,
                    display,
                    display_uid,
                    view,
                    degrade_rung,
                    true,
                );
            }
            Err(e) => return Err(e),
        };
        let config = StreamConfig {
            display: resolved_index,
            codec: codec as i32,
            mode: mode as i32,
            w,
            h,
            fps,
            chroma: chroma as i32,
            stream_id: u32::from(stream_id),
            display_uid: screen.uid,
        };
        let display_id = screen.display_id;
        self.geometry
            .set_stream(stream_id, screen, (w, h), resolved_index, Some(all_displays));
        self.cursor.set_tracking(viewer_cursor);
        Ok(Pipeline {
            capturer,
            encoder,
            config,
            display_id,
        })
    }
}

/// Runs on the capture thread when the display changes or the viewer asks (§6.7).
struct Rebuilder {
    session_id: u64,
    stream_id: u8,
    builder: Arc<Builder>,
    display_resize: Arc<crate::agent::DisplayResizeGuard>,
    mode: Mode,
    fps: u32,
    display: u32,
    /// Last committed stable display UID bound to this stream (`0` if unset).
    display_uid: Arc<std::sync::Mutex<u64>>,
    /// Requested UID for the next `RebuildReason::Requested` switch (`Some(0)` = index-only).
    pending_uid: Arc<std::sync::Mutex<Option<u64>>>,
    /// Durable software CPU-budget degrade rung (preserved across `ModeChanged` /
    /// `AccessLost` rebuilds; cleared only on explicit `RebuildReason::Overload` step-up).
    degrade_rung: u8,
    /// Durable per-stream software fallback latch set on `RebuildReason::EncoderFallback`.
    force_software: bool,
    /// Published per-stream `(force_software, degrade_rung)` shared with `Follow window`
    /// display resizing so a stream that fell back to software or degraded never requests
    /// an oversized OS mode above its active encoder ceiling.
    effective_policy: Arc<std::sync::Mutex<(bool, u8)>>,
    /// Quality and size: set by the session as the viewer asks, read at each rebuild.
    view: Arc<std::sync::Mutex<View>>,
    /// Active `(w, h, fps)` for periodic `log_stream` lines, updated on every rebuild.
    logged_mode: Arc<std::sync::Mutex<(u32, u32, u32)>>,
    /// Per-stream desired bitrate map + transport handle so rebuilds (e.g. dynamic
    /// virtual-display resize 720p -> 1440p) update `RateController::set_wanted_bps`.
    wanted_bps: Arc<std::sync::Mutex<HashMap<u8, u64>>>,
    transport: Option<Arc<HostTransport>>,
    /// The streamed display's platform id, for audio capture.
    display_id: Arc<AtomicU32>,
    control: mpsc::UnboundedSender<ControlBody>,
    failed: mpsc::UnboundedSender<(u8, String)>,
    /// Since when the display could not be captured for now, while it cannot.
    unavailable_since: Option<Instant>,
}

impl StreamRebuilder for Rebuilder {
    fn rebuild(&mut self, reason: RebuildReason) -> nexa_media::Result<Rebuilt> {
        let previous = (self.mode, self.fps, self.display);
        let prev_uid = *self.display_uid.lock().unwrap_or_else(|e| e.into_inner());
        let mut active_uid = prev_uid;
        let mut consumed_pending_uid = None;
        match reason {
            RebuildReason::Requested { mode, fps, display } => {
                self.mode = mode;
                self.fps = fps;
                self.display = display;
                // Peek without consuming yet so a transient `MediaError::Unavailable`
                // retry keeps the requested UID instead of reverting to `prev_uid`.
                if let Some(req_uid) = *self.pending_uid.lock().unwrap_or_else(|e| e.into_inner()) {
                    active_uid = req_uid;
                    consumed_pending_uid = Some(req_uid);
                }
            }
            RebuildReason::EncoderFallback { .. } => {
                self.force_software = true;
                self.degrade_rung = 0;
            }
            RebuildReason::Overload { degrade_rung } => {
                self.degrade_rung = degrade_rung;
            }
            RebuildReason::ModeChanged(_) | RebuildReason::AccessLost => {}
        }
        let view = *self.view.lock().unwrap_or_else(|e| e.into_inner());
        let mut built = self.builder.build(
            self.stream_id,
            self.mode,
            self.fps,
            self.display,
            active_uid,
            view,
            self.degrade_rung,
            self.force_software,
        );
        let unavailable = matches!(built, Err(MediaError::Unavailable(_)));
        let switched = (self.mode, self.fps, self.display) != previous || active_uid != prev_uid;
        if built.is_err() && !unavailable && switched {
            // The viewer asked for something this host cannot do (a display that
            // went away, say): stay on what worked rather than end the stream,
            // preserving the previously committed display UID.
            if let Some(req_uid) = consumed_pending_uid {
                let mut guard = self.pending_uid.lock().unwrap_or_else(|e| e.into_inner());
                if *guard == Some(req_uid) {
                    *guard = None;
                }
            }
            (self.mode, self.fps, self.display) = previous;
            active_uid = prev_uid;
            built = self.builder.build(
                self.stream_id,
                self.mode,
                self.fps,
                self.display,
                active_uid,
                view,
                self.degrade_rung,
                self.force_software,
            );
        }
        // The display this stream shows is no longer listed under its id: a monitor
        // plugged in again under another one, or a headless Mac whose monitor was switched
        // off and now has a stand-in. What is at its place in the list, as before streams
        // had ids, rather than the end of the session. A second window keeps the strict
        // rule: it closes alone.
        if matches!(&built, Err(e) if !matches!(e, MediaError::Unavailable(_)))
            && self.stream_id == 0
            && active_uid != 0
            && !display_listed(&*self.builder.platform, active_uid)
        {
            eprintln!(
                "nexa-agent: capture: display {active_uid:#x} is gone; showing display {} of the list",
                self.display
            );
            built = self.builder.build(
                self.stream_id,
                self.mode,
                self.fps,
                self.display,
                0,
                view,
                self.degrade_rung,
                self.force_software,
            );
        }
        match built {
            Ok(p) => {
                if let Some(req_uid) = consumed_pending_uid {
                    let mut guard = self.pending_uid.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard == Some(req_uid) {
                        *guard = None;
                    }
                }
                if let Some(since) = self.unavailable_since.take() {
                    eprintln!(
                        "nexa-agent: capture: the screen can be captured again after {:.1} s",
                        since.elapsed().as_secs_f64()
                    );
                }
                let (mode, fps, size) = (self.mode, p.config.fps, (p.config.w, p.config.h));
                self.display = p.config.display;
                *self.display_uid.lock().unwrap_or_else(|e| e.into_inner()) = p.config.display_uid;
                self.display_resize.register_watcher(
                    self.session_id,
                    self.stream_id,
                    p.config.display_uid,
                );
                *self.effective_policy.lock().unwrap_or_else(|e| e.into_inner()) =
                    (self.force_software, self.degrade_rung);
                *self.logged_mode.lock().unwrap_or_else(|e| e.into_inner()) =
                    (p.config.w, p.config.h, p.config.fps);
                let total_wanted = {
                    let mut map = self.wanted_bps.lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        self.stream_id,
                        u64::from(bitrate_for(p.config.w, p.config.h, p.config.fps)),
                    );
                    map.values().copied().sum::<u64>()
                };
                if let Some(transport) = &self.transport {
                    transport.set_wanted_bps(total_wanted);
                }
                self.display_id.store(p.display_id, Relaxed);
                let _ = self.control.send(ControlBody::Config(p.config));
                Ok(Rebuilt {
                    capturer: p.capturer,
                    encoder: p.encoder,
                    mode,
                    fps,
                    size,
                    degrade_rung: self.degrade_rung,
                })
            }
            // The capture thread tries again; the session stays on its last picture.
            Err(e @ MediaError::Unavailable(_)) => {
                if self.unavailable_since.is_none() {
                    self.unavailable_since = Some(Instant::now());
                    eprintln!(
                        "nexa-agent: capture: the screen cannot be captured for now ({e}); \
                         the session waits on its last picture, and input does not reach the \
                         screen until it is back"
                    );
                }
                Err(e)
            }
            Err(e) => {
                let _ = self.failed.send((self.stream_id, e.to_string()));
                Err(e)
            }
        }
    }
}

pub(crate) enum Inbound {
    Uni(StreamType, FramedRecv),
    Bi(StreamType, FramedSend, FramedRecv),
}

pub(crate) fn spawn_acceptors(
    conn: &Connection,
    tx: mpsc::UnboundedSender<Inbound>,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let (c, t) = (conn.clone(), tx.clone());
    let uni = tokio::spawn(async move {
        loop {
            match accept_uni(&c).await {
                Ok((kind, recv)) => {
                    if t.send(Inbound::Uni(kind, recv)).is_err() {
                        return;
                    }
                }
                Err(SessionError::Connection(_)) => return,
                Err(_) => {} // one bad stream is not the connection's end
            }
        }
    });
    let c = conn.clone();
    let bi = tokio::spawn(async move {
        loop {
            match accept_bi(&c).await {
                Ok((kind, send, recv)) => {
                    if tx.send(Inbound::Bi(kind, send, recv)).is_err() {
                        return;
                    }
                }
                Err(SessionError::Connection(_)) => return,
                Err(_) => {}
            }
        }
    });
    (uni, bi)
}

pub(crate) async fn control_writer(
    mut send: FramedSend,
    mut rx: mpsc::UnboundedReceiver<ControlBody>,
) {
    while let Some(body) = rx.recv().await {
        if send.send(&ControlMsg::from(body)).await.is_err() {
            return;
        }
    }
    send.finish_and_flush(FLUSH_TIMEOUT).await;
}

/// Every [`STREAM_LOG_EVERY`], one line: frames encoded and skipped per second, the
/// mean encode time, Mbit/s sent, and the rate controller's target and link estimate.
async fn log_stream(
    transport: Arc<HostTransport>,
    stream: HostStreamHandle,
    session: u64,
    mode: Arc<std::sync::Mutex<(u32, u32, u32)>>,
) {
    use std::sync::atomic::Ordering::Relaxed;
    let s = stream.stats.clone();
    let sid = stream.stream;
    let read = || {
        (
            s.encoded.load(Relaxed),
            s.skipped_no_room.load(Relaxed),
            s.encode_us.load(Relaxed),
            s.bytes_sent.load(Relaxed),
            // What the viewer had to ask for: a frame lost beyond FEC, repaired from
            // the next frame on, and a key frame when that did not arrive either.
            // Each is a round trip or more of standing picture at the viewer.
            s.recoveries.load(Relaxed),
            s.idrs.load(Relaxed),
            // Frames a hardware encoder finished late, sent when they came out.
            s.late_frames.load(Relaxed),
            s.typed.load(Relaxed),
            s.typed_us.load(Relaxed),
            s.clicked.load(Relaxed),
            s.clicked_us.load(Relaxed),
        )
    };
    let mut last = read();
    let mut last_stalls = 0;
    let mut tick = tokio::time::interval(STREAM_LOG_EVERY);
    tick.tick().await;
    loop {
        tick.tick().await;
        let now = read();
        let secs = STREAM_LOG_EVERY.as_secs_f64();
        let (frames, skipped) = (now.0 - last.0, now.1 - last.1);
        let encode_ms = if frames > 0 {
            (now.2 - last.2) as f64 / frames as f64 / 1e3
        } else {
            0.0
        };
        let sent = (now.3 - last.3) as f64 * 8.0 / secs / 1e6;
        let rate = transport.rate_snapshot();
        let link = rate.link_bps.map_or("unknown".to_owned(), |l| {
            format!("{:.1} Mbit/s", l as f64 / 1e6)
        });
        let (w, h, cfg_fps) = *mode.lock().unwrap_or_else(|e| e.into_inner());
        let fps = match s.effective_fps.load(Relaxed) {
            0 => cfg_fps,
            live => live,
        };
        eprintln!(
            "nexa-agent: session {session} stream#{sid} {w}x{h}@{fps}: {:.1} frames/s, {:.1} skipped/s, encode {encode_ms:.1} ms, sent {sent:.2} Mbit/s, target {:.2} Mbit/s, encoder {:.2} Mbit/s, link {link}, queue {:.0} ms, loss {:.1}%, {} radio stalls, {} repairs, {} key frames asked, round trip {} ms, {} late frames, typing {}, click {}",
            frames as f64 / secs,
            skipped as f64 / secs,
            rate.target_bps as f64 / 1e6,
            s.encoder_bps.load(Relaxed) as f64 / 1e6,
            rate.queue_ms,
            rate.loss * 100.0,
            rate.stalls - last_stalls,
            now.4 - last.4,
            now.5 - last.5,
            transport.round_trip().as_millis(),
            now.6 - last.6,
            {
                let keys = now.7 - last.7;
                let max = s.typed_max_us.swap(0, Relaxed);
                if keys == 0 {
                    "no keys".to_owned()
                } else {
                    format!(
                        "{:.0} ms on average, {:.0} ms at most ({keys} keys)",
                        (now.8 - last.8) as f64 / keys as f64 / 1e3,
                        max as f64 / 1e3
                    )
                }
            },
            {
                let clicks = now.9 - last.9;
                let max = s.clicked_max_us.swap(0, Relaxed);
                if clicks == 0 {
                    "none".to_owned()
                } else {
                    format!(
                        "{:.0} ms avg, {:.0} ms max ({clicks})",
                        (now.10 - last.10) as f64 / clicks as f64 / 1e3,
                        max as f64 / 1e3
                    )
                }
            },
        );
        last = now;
        last_stalls = rate.stalls;
    }
}

const STREAM_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) struct AbortOnDrop(pub(crate) Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            t.abort();
        }
    }
}

/// §4.5 on the host: follow the viewer's `PathSwitch`, which only ever arrives on
/// this authenticated stream. Sessions on the listening address have no link and
/// ignore it.
pub(crate) struct PathFollower {
    pub(crate) link: Option<Arc<Link>>,
    pub(crate) last: Option<u32>,
}

impl PathFollower {
    /// §4.5: the viewer's candidates after a network change, from this stream.
    pub(crate) fn candidates(&self, c: &nexa_session::proto::CandidateUpdate) {
        if let Some(link) = &self.link {
            link.apply_candidate_update(&c.candidates);
        }
    }

    /// True when the path really changed (not the initial choice).
    pub(crate) fn apply(&mut self, path_id: u32) -> bool {
        let Some(link) = &self.link else { return false };
        link.apply_remote_switch(path_id);
        let changed = self.last.is_some_and(|l| l != path_id);
        self.last = Some(path_id);
        changed
    }
}

/// What the viewer asked for before streaming starts.
async fn first_request(
    recv: &mut FramedRecv,
    path: &mut PathFollower,
) -> Result<StreamRequest, &'static str> {
    loop {
        match recv.next::<ControlMsg>().await {
            Ok(Some(ControlMsg {
                body: Some(ControlBody::Request(r)),
            })) => return Ok(r),
            Ok(Some(ControlMsg {
                body: Some(ControlBody::PathSwitch(p)),
            })) => {
                path.apply(p.path_id);
            }
            Ok(Some(ControlMsg {
                body: Some(ControlBody::Candidates(c)),
            })) => path.candidates(&c),
            Ok(Some(ControlMsg {
                body: Some(ControlBody::Bye(_)),
            })) => return Err("the viewer left"),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Err("the viewer went away"),
        }
    }
}

fn mode_of(request: &StreamRequest) -> Mode {
    Mode::try_from(request.mode).unwrap_or(Mode::Balanced)
}

/// Runs a session to its end and returns a description of why it ended.
pub(crate) async fn run(
    conn: Connection,
    accepted: HostAccepted,
    env: Arc<SessionEnv>,
    mut stop: watch::Receiver<Option<CloseReason>>,
    info: SessionInfo,
    link: Option<Arc<Link>>,
    files: FileSlot,
) -> String {
    // An AI agent's session has no video: it looks when it asks (docs/MCP.md §13).
    if accepted.agent {
        return crate::agent_session::run(conn, accepted, env, stop, info, link, files).await;
    }
    let HostAccepted {
        control,
        perms,
        viewer_caps,
        ..
    } = accepted;
    let ControlChannel { send, mut recv } = control;
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let writer = tokio::spawn(control_writer(send, ctl_rx));
    // §4.5: our candidates after a network change go to the viewer on this stream.
    let update_pump = link
        .as_ref()
        .and_then(|l| l.take_candidate_updates())
        .map(|mut updates| {
            let ctl = ctl_tx.clone();
            tokio::spawn(async move {
                while let Some(candidates) = updates.recv().await {
                    let body = ControlBody::Candidates(nexa_session::proto::CandidateUpdate {
                        candidates,
                    });
                    if ctl.send(body).is_err() {
                        break;
                    }
                }
            })
        });
    let _update_pump = AbortOnDrop(update_pump);

    let finish = |conn: &Connection, reason: CloseReason, message: &str| {
        conn.close(close::for_reason(reason).into(), message.as_bytes());
    };

    let mut path = PathFollower { link, last: None };
    let request =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, first_request(&mut recv, &mut path)).await {
            Ok(Ok(r)) => r,
            Ok(Err(why)) => {
                finish(&conn, CloseReason::Unspecified, why);
                return why.to_owned();
            }
            Err(_) => {
                finish(&conn, CloseReason::Unspecified, "no stream request");
                return "the viewer sent no stream request".to_owned();
            }
        };

    let negotiated_max_streams = (env
        .caps
        .effective_max_streams()
        .min(viewer_caps.effective_max_streams())
        .min(MAX_STREAMS as u32)
        .max(1)) as usize;
    let multi_stream = negotiated_max_streams > 1;
    let initial_stream_id: u8 = if multi_stream {
        u8::try_from(request.stream_id)
            .ok()
            .filter(|&s| (s as usize) < negotiated_max_streams)
            .unwrap_or(0)
    } else {
        0
    };
    // If the viewer sent a non-zero `display_uid`, resolve strictly without falling back to
    // a mutable index; legacy `display_uid == 0` falls back to display 0 if unplugged.
    let (screen, display, all_displays) = if request.display_uid != 0 {
        match resolve_display(&*env.platform, request.display, request.display_uid) {
            Ok(resolved) => resolved,
            Err(e) => {
                finish(&conn, CloseReason::PipelineFailed, "display unavailable");
                return format!("display unavailable: {e}");
            }
        }
    } else {
        match resolve_display(&*env.platform, request.display, 0)
            .or_else(|_| resolve_display(&*env.platform, 0, 0))
        {
            Ok(resolved) => resolved,
            Err(e) => {
                finish(&conn, CloseReason::PipelineFailed, "display unavailable");
                return format!("display unavailable: {e}");
            }
        }
    };
    let geometry = Arc::new(Geometry::new(multi_stream, all_displays));
    geometry.set_stream(initial_stream_id, screen, (1, 1), display, None);
    // §6.9: the host's cursor is only worth tracking when the viewer's pointer drives it.
    let cursor_source = if perms.input {
        env.platform.cursor_source()
    } else {
        None
    };
    let cursor_control = Arc::new(CursorControl::default());
    let builder = Arc::new(Builder {
        platform: env.platform.clone(),
        host: env.caps.clone(),
        viewer: viewer_caps,
        geometry: geometry.clone(),
        viewer_draws_cursor: cursor_source.is_some(),
        cursor: cursor_control.clone(),
        budget: env.budget.clone(),
    });

    let initial_view = View::of(&request);
    let initial_mode = mode_of(&request);
    let pipeline = {
        let (b, mode, fps, v, uid) = (
            builder.clone(),
            initial_mode,
            request.fps,
            initial_view,
            request.display_uid,
        );
        tokio::task::spawn_blocking(move || {
            b.build(initial_stream_id, mode, fps, display, uid, v, 0, false)
        })
        .await
    };
    let pipeline = match pipeline {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            finish(&conn, CloseReason::PipelineFailed, "capture failed");
            return format!("capture could not start: {e}");
        }
        Err(_) => {
            finish(&conn, CloseReason::PipelineFailed, "capture failed");
            return "capture could not start".to_owned();
        }
    };
    let config = pipeline.config.clone();
    let _ = ctl_tx.send(ControlBody::Config(config.clone()));

    // Visible before any frame or input can flow (§9.3).
    let session_id = info.id;
    env.ui.event(AgentEvent::SessionStarted(info));

    // Input is only ever wired up when SessionAccept granted it.
    let injected = Arc::new(InjectHistory::default());
    let inject = perms.input.then(|| {
        let (platform, injected) = (env.platform.clone(), injected.clone());
        InjectThread::spawn(
            Box::new(move || {
                platform
                    .input_sink()
                    .map(|sink| TrackingSink::wrap(sink, injected))
            }),
            geometry.clone() as Arc<dyn PointMap>,
        )
    });
    let cursor_thread = cursor_source.map(|source| {
        CursorThread::spawn(
            source,
            geometry.clone() as Arc<dyn StreamGeometry>,
            injected.clone(),
            cursor_control.clone(),
            ctl_tx.clone(),
        )
    });
    let transport_ref: Arc<OnceLock<Weak<HostTransport>>> = Arc::new(OnceLock::new());
    let on_pointer: Box<dyn Fn(nexa_wire::datagram::Pointer) + Send> = match &inject {
        Some(thread) => {
            let sink = thread.pointer_sink();
            let tr = Arc::clone(&transport_ref);
            Box::new(move |p| {
                if let Some(t) = tr.get().and_then(Weak::upgrade) {
                    t.note_input(p.display);
                }
                sink(p);
            })
        }
        None => Box::new(|_| {}),
    };

    let (failed_tx, mut failed_rx) = mpsc::unbounded_channel::<(u8, String)>();
    let display_id = Arc::new(AtomicU32::new(pipeline.display_id));
    let rate_cfg = RateConfig {
        initial_bps: u64::from(bitrate_for(config.w, config.h, config.fps))
            .min(initial_view.ceiling_bps()),
        min_bps: 300_000,
        max_bps: initial_view.ceiling_bps(),
    };
    let transport = Arc::new(HostTransport::new(
        conn.clone(),
        initial_mode,
        rate_cfg,
        on_pointer,
        env.platform.thread_init(),
    ));
    let _ = transport_ref.set(Arc::downgrade(&transport));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeOutcome {
    Resized,
    Cooldown,
    NoChange,
}

/// Attempts a guarded OS virtual-display resize when a viewer sets `match_display = true`.
/// Enforces `perms.input`, host `DisplayResizePolicy`, per-display `resizable`, exclusive
/// viewer ownership across every touched display (including browser sessions), a host-wide
/// display transaction lock, and a 2 s per-display cooldown.
#[allow(clippy::too_many_arguments)]
async fn maybe_resize_display(
    env: &Arc<SessionEnv>,
    session_id: u64,
    perms_input: bool,
    req: &StreamRequest,
    current_uid: u64,
    stream_force_software: bool,
    stream_degrade_rung: u8,
    ctl_tx: &mpsc::UnboundedSender<ControlBody>,
) -> ResizeOutcome {
    if !req.match_display || !perms_input || req.window_w == 0 || req.window_h == 0 {
        return ResizeOutcome::NoChange;
    }
    let env_c = env.clone();
    let disp_idx = req.display;
    let req_uid = if req.display_uid != 0 {
        req.display_uid
    } else {
        current_uid
    };
    let req_w = req.window_w;
    let req_h = req.window_h;
    let scale_x100 = req.scale_x100;
    let now = Instant::now();

    let outcome = tokio::task::spawn_blocking(move || -> ResizeOutcome {
        let _tx = env_c.display_resize.lock_tx();
        let Ok(mut all) = env_c.platform.displays() else {
            return ResizeOutcome::NoChange;
        };
        crate::disambiguate_display_uids(&mut all);
        let Some(target) = (if req_uid != 0 {
            all.iter().find(|d| d.uid == req_uid).cloned()
        } else {
            all.get(disp_idx as usize).cloned()
        }) else {
            return ResizeOutcome::NoChange;
        };
        if !env_c
            .display_resize
            .can_touch_display(session_id, perms_input, &target)
        {
            return ResizeOutcome::NoChange;
        }
        if !env_c.display_resize.cooldown_ready(target.uid, now) {
            return ResizeOutcome::Cooldown;
        }
        let mut max_w = env_c
            .caps
            .encode
            .iter()
            .map(|c| c.max_w)
            .max()
            .unwrap_or(3840)
            .max(640);
        let mut max_h = env_c
            .caps
            .encode
            .iter()
            .map(|c| c.max_h)
            .max()
            .unwrap_or(2160)
            .max(480);
        let mut max_pixels: u64 = 0;
        if (stream_force_software || !env_c.platform.hardware_encoder_active())
            && let Some(sw) = env_c.platform.sw_profile()
        {
            // Keep virtual-display resize within this stream's active software edge and
            // pixel-area ceiling (including per-stream fallback and overload degradation)
            // without clamping `max_w`/`max_h` down to a small viewer window.
            max_w = max_w.min(sw.max_edge.max(640));
            max_h = max_h.min(sw.max_edge.max(480));
            max_pixels = u64::from(negotiate::degrade_rung_pixels(
                sw.max_pixels,
                stream_degrade_rung,
            ));
        }
        let can_touch = |uid: u64| -> bool {
            all.iter()
                .find(|d| d.uid == uid)
                .is_some_and(|d| env_c.display_resize.can_touch_display(session_id, perms_input, d))
        };
        match env_c.platform.resize_display(
            target.uid,
            target.display_id,
            req_w,
            req_h,
            scale_x100,
            max_w,
            max_h,
            max_pixels,
            env_c.display_resize.config.allow_dpi_sync,
            env_c.display_resize.journal.as_ref(),
            &can_touch,
        ) {
            Ok(mutated_uids) if !mutated_uids.is_empty() => {
                env_c
                    .display_resize
                    .note_mutated_all(&mutated_uids, Instant::now());
                ResizeOutcome::Resized
            }
            Ok(_) => ResizeOutcome::NoChange,
            Err(e) => {
                eprintln!("nexa-agent: session {session_id}: display resize skipped: {e}");
                ResizeOutcome::NoChange
            }
        }
    })
    .await
    .unwrap_or(ResizeOutcome::NoChange);

    if outcome == ResizeOutcome::Resized {
        let displays =
            crate::agent::describe_displays_with_guard(&*env.platform, Some(&env.display_resize));
        let _ = ctl_tx.send(ControlBody::DisplaysChanged(DisplaysChanged { displays }));
    }
    outcome
}

async fn maybe_restore_displays(
    env: &Arc<SessionEnv>,
    should_restore: bool,
    mid_session: Option<(u64, bool)>,
) -> bool {
    if !should_restore {
        return false;
    }
    let env_c = env.clone();
    tokio::task::spawn_blocking(move || {
        let _tx = env_c.display_resize.lock_tx();
        let allowed = match mid_session {
            Some((sid, perms_input)) => env_c
                .display_resize
                .can_restore_for_session(sid, perms_input),
            None => env_c.display_resize.can_restore_idle(),
        };
        if !allowed {
            return false;
        }
        let can_touch = |uid: u64| match mid_session {
            Some((sid, perms_input)) => env_c
                .display_resize
                .can_touch_uid_for_session(sid, perms_input, uid),
            None => env_c.display_resize.can_touch_uid_idle(uid),
        };
        if let Err(e) = env_c.platform.restore_displays(
            env_c.display_resize.journal.as_ref(),
            env_c.display_resize.require_resizable_on_restore(),
            env_c.display_resize.extra_resizable(),
            &can_touch,
        ) {
            eprintln!("nexa-agent: display restore failed: {e}");
            false
        } else {
            env_c.display_resize.clear_mutated();
            true
        }
    })
    .await
    .unwrap_or(false)
}

    struct StreamSlotState {
        handle: HostStreamHandle,
        current: (Mode, u32, u32, u64),
        view: Arc<std::sync::Mutex<View>>,
        display_uid: Arc<std::sync::Mutex<u64>>,
        pending_uid: Arc<std::sync::Mutex<Option<u64>>>,
        effective_policy: Arc<std::sync::Mutex<(bool, u8)>>,
        match_display: bool,
        pending_match_resize: Option<(StreamRequest, Instant)>,
        built_key: (u32, u32),
        deferred: Option<(Mode, u32, u32, u64)>,
        last_rebuild: Instant,
        _log: AbortOnDrop,
    }

    let initial_view_arc = Arc::new(std::sync::Mutex::new(initial_view));
    let initial_uid_arc = Arc::new(std::sync::Mutex::new(config.display_uid));
    let initial_pending_uid = Arc::new(std::sync::Mutex::new(None));
    let initial_policy_arc = Arc::new(std::sync::Mutex::new((false, 0u8)));
    let initial_log_mode = Arc::new(std::sync::Mutex::new((config.w, config.h, config.fps)));
    let wanted_bps_map = Arc::new(std::sync::Mutex::new(HashMap::from([(
        initial_stream_id,
        u64::from(bitrate_for(config.w, config.h, config.fps)),
    )])));
    let handle0 = transport.add_stream(
        pipeline.capturer,
        pipeline.encoder,
        HostParams {
            stream: initial_stream_id,
            fps: config.fps,
            mode: initial_mode,
            rate: rate_cfg,
        },
        HostOptions {
            rebuilder: Some(Box::new(Rebuilder {
                session_id,
                stream_id: initial_stream_id,
                builder: builder.clone(),
                display_resize: env.display_resize.clone(),
                mode: initial_mode,
                fps: request.fps,
                display,
                display_uid: initial_uid_arc.clone(),
                pending_uid: initial_pending_uid.clone(),
                degrade_rung: 0,
                force_software: false,
                effective_policy: initial_policy_arc.clone(),
                view: initial_view_arc.clone(),
                logged_mode: initial_log_mode.clone(),
                wanted_bps: wanted_bps_map.clone(),
                transport: Some(transport.clone()),
                display_id: display_id.clone(),
                control: ctl_tx.clone(),
                failed: failed_tx.clone(),
                unavailable_since: None,
            })),
            thread_init: env.platform.thread_init(),
            budget: Some(env.budget.clone()),
            stream_size: (config.w, config.h),
        },
    );
    let log0 = AbortOnDrop(Some(tokio::spawn(log_stream(
        transport.clone(),
        handle0.clone(),
        session_id,
        initial_log_mode,
    ))));
    let mut streams: HashMap<u8, StreamSlotState> = HashMap::new();
    env.display_resize
        .register_watcher(session_id, initial_stream_id, config.display_uid);
    let mut initial_deferred = None;
    let mut initial_last_rebuild = Instant::now();
    let mut initial_pending_resize = None;
    if request.match_display {
        match maybe_resize_display(
            &env,
            session_id,
            perms.input,
            &request,
            config.display_uid,
            false,
            0,
            &ctl_tx,
        )
        .await
        {
            ResizeOutcome::Resized => {
                initial_deferred = Some((initial_mode, request.fps, display, config.display_uid));
                initial_last_rebuild = Instant::now() - MIN_REBUILD_INTERVAL;
            }
            ResizeOutcome::Cooldown => {
                initial_pending_resize = Some((request.clone(), Instant::now() + Duration::from_secs(2)));
            }
            ResizeOutcome::NoChange => {}
        }
    }
    streams.insert(
        initial_stream_id,
        StreamSlotState {
            handle: handle0,
            current: (initial_mode, request.fps, display, config.display_uid),
            view: initial_view_arc,
            display_uid: initial_uid_arc,
            pending_uid: initial_pending_uid,
            effective_policy: initial_policy_arc,
            match_display: request.match_display,
            pending_match_resize: initial_pending_resize,
            built_key: initial_view.size_key(),
            deferred: initial_deferred,
            last_rebuild: initial_last_rebuild,
            _log: log0,
        },
    );
    // §4.9: one bulk budget for the clipboard and every file transfer.
    let bulk = BulkLimiter::new(Arc::new(transport.bulk_rate()));
    // Files exist only for sessions granted them, in both directions.
    let transfers = perms.file.then(|| {
        let (ui, session) = (env.ui.clone(), session_id);
        Transfers::new(
            conn.clone(),
            TransferConfig {
                downloads: env.files.downloads.clone(),
                limits: env.files.limits,
                bulk: bulk.clone(),
                confirm_timeout: CONFIRM_TIMEOUT,
                // Files by path only to a session that has the command line, which
                // reads them anyway.
                serve_requests: perms.terminal,
            },
            Arc::new(move |event| ui.event(AgentEvent::Transfer { session, event })),
        )
    });
    *files.lock().unwrap_or_else(|e| e.into_inner()) = transfers.clone();

    // Audio exists only for sessions granted it; even then it waits for the viewer.
    let audio = perms.audio.then(|| {
        AudioSwitch::spawn(
            env.platform.clone(),
            env.ui.clone(),
            transport.clone(),
            display_id.clone(),
        )
    });

    let (in_tx, mut in_rx) = mpsc::unbounded_channel();
    let (uni_task, bi_task) = spawn_acceptors(&conn, in_tx);
    let mut input_task: Option<JoinHandle<()>> = None;
    let mut clipboard: Option<ClipSession> = None;
    let mut shells: Vec<AbortOnDrop> = Vec::new();
    let mut focus = env.focus.clone();
    if let Some(f) = focus.borrow_and_update().clone() {
        let _ = ctl_tx.send(ControlBody::Focus(f));
    }

    let (reason, message) = loop {
        // Earliest due deferred rebuild or cooldown-deferred Follow-window resize.
        let next_deferred_due = streams
            .values()
            .filter_map(|s| {
                let r = s.deferred.as_ref().map(|_| s.last_rebuild + MIN_REBUILD_INTERVAL);
                let m = s.pending_match_resize.as_ref().map(|(_, due)| *due);
                match (r, m) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            })
            .min();

        tokio::select! {
            changed = stop.changed() => {
                let reason = if changed.is_ok() {
                    stop.borrow().unwrap_or(CloseReason::Shutdown)
                } else {
                    CloseReason::Shutdown
                };
                break (reason, "ended by the host".to_owned());
            }
            e = conn.closed() => break (CloseReason::Unspecified, format!("connection closed: {e}")),
            msg = recv.next::<ControlMsg>() => match msg {
                Ok(Some(ControlMsg { body: Some(ControlBody::Request(r)) })) => {
                    let sid_u32 = if multi_stream { r.stream_id } else { 0 };
                    let Ok(sid) = u8::try_from(sid_u32) else { continue };
                    if usize::from(sid) >= negotiated_max_streams {
                        let _ = ctl_tx.send(ControlBody::StreamClosed(StreamClosed {
                            stream_id: sid_u32,
                            reason: format!(
                                "stream_id {sid_u32} exceeds negotiated max_streams {negotiated_max_streams}"
                            ),
                        }));
                        continue;
                    }
                    if multi_stream && r.close_stream {
                        if streams.remove(&sid).is_some() {
                            geometry.remove_stream(sid);
                            // Join the stream capture/rebuild thread BEFORE removing from
                            // `wanted_bps_map` so an in-flight rebuild cannot re-insert a ghost.
                            let t = transport.clone();
                            let _ = tokio::task::spawn_blocking(move || t.remove_stream(sid)).await;
                            let total_wanted = {
                                let mut map = wanted_bps_map
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                map.remove(&sid);
                                map.values().copied().sum::<u64>()
                            };
                            if total_wanted > 0 {
                                transport.set_wanted_bps(total_wanted);
                            }
                            let max_bps = streams
                                .values()
                                .map(|s| s.view.lock().unwrap_or_else(|e| e.into_inner()).ceiling_bps())
                                .max()
                                .unwrap_or(MAX_RATE_BPS);
                            transport.set_max_bps(max_bps);
                            let should_restore =
                                env.display_resize.unregister_watcher(session_id, sid);
                            maybe_restore_displays(&env, should_restore, None).await;
                        }
                        let _ = ctl_tx.send(ControlBody::StreamClosed(StreamClosed {
                            stream_id: sid_u32,
                            reason: "closed by viewer".into(),
                        }));
                        continue;
                    }

                    let asked = View::of(&r);
                    let mode = mode_of(&r);
                    if let Some(slot) = streams.get_mut(&sid) {
                        // Validate non-zero `display_uid` strictly before scheduling a switch.
                        if r.display_uid != 0
                            && resolve_display(&*env.platform, r.display, r.display_uid).is_err()
                        {
                            let _ = ctl_tx.send(ControlBody::DisplaysChanged(DisplaysChanged {
                                displays: crate::agent::describe_displays_with_guard(
                                    &*env.platform,
                                    Some(&env.display_resize),
                                ),
                            }));
                            continue;
                        }
                        let cur_uid = *slot.display_uid.lock().unwrap_or_else(|e| e.into_inner());
                        // For a legacy index-addressed display switch (`display_uid == 0`
                        // and `r.display != slot.current.2`), pass `0` to `maybe_resize_display`
                        // so it resolves the newly requested display index instead of
                        // resizing the previous display.
                        let resize_target_uid = if r.display_uid == 0 && r.display != slot.current.2 {
                            0
                        } else {
                            cur_uid
                        };
                        let (stream_force_sw, stream_degrade_rung) = *slot
                            .effective_policy
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let was_matching = slot.match_display;
                        slot.match_display = r.match_display;
                        let any_other_matching = streams
                            .iter()
                            .any(|(&other_sid, s)| other_sid != sid && s.match_display);
                        let (os_resized, pending_retry) = if r.match_display {
                            match maybe_resize_display(
                                &env,
                                session_id,
                                perms.input,
                                &r,
                                resize_target_uid,
                                stream_force_sw,
                                stream_degrade_rung,
                                &ctl_tx,
                            )
                            .await
                            {
                                ResizeOutcome::Resized => (true, None),
                                ResizeOutcome::Cooldown => {
                                    (false, Some((r.clone(), Instant::now() + Duration::from_secs(2))))
                                }
                                ResizeOutcome::NoChange => (false, None),
                            }
                        } else if was_matching
                            && !any_other_matching
                            && env
                                .display_resize
                                .can_restore_for_session(session_id, perms.input)
                        {
                            let restored =
                                maybe_restore_displays(&env, true, Some((session_id, perms.input)))
                                    .await;
                            if restored {
                                let displays = crate::agent::describe_displays_with_guard(
                                    &*env.platform,
                                    Some(&env.display_resize),
                                );
                                let _ = ctl_tx
                                    .send(ControlBody::DisplaysChanged(DisplaysChanged { displays }));
                            }
                            (restored, None)
                        } else {
                            (false, None)
                        };
                        let slot = streams.get_mut(&sid).expect("slot still present");
                        slot.pending_match_resize = pending_retry;
                        *slot.view.lock().unwrap_or_else(|e| e.into_inner()) = asked;
                        slot.handle.set_ceiling_bps(asked.ceiling_bps());
                        let effective_uid = if r.display_uid != 0 {
                            *slot.pending_uid.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(r.display_uid);
                            r.display_uid
                        } else if r.display != slot.current.2 {
                            // Legacy index-addressed display switch: carry `Some(0)` into
                            // `Rebuilder` so `display_uid` keeps the previously committed
                            // watcher binding until the new pipeline commits.
                            *slot.pending_uid.lock().unwrap_or_else(|e| e.into_inner()) = Some(0);
                            0
                        } else {
                            // The same display, named by its index: what `current` already
                            // holds for it, which is 0 after a switch by index. The id the
                            // pipeline committed since would differ from that 0 and rebuild
                            // the stream for a request that only changed the quality.
                            slot.current.3
                        };
                        let next = (mode, r.fps, r.display, effective_uid);
                        let resize = asked.size_key() != slot.built_key || os_resized;
                        slot.deferred = (next != slot.current || resize).then_some(next);
                        if os_resized {
                            // Trigger rebuild promptly after our own OS resize so the new mode flows immediately.
                            slot.last_rebuild = Instant::now() - MIN_REBUILD_INTERVAL;
                        }
                        let max_bps = streams
                            .values()
                            .map(|s| s.view.lock().unwrap_or_else(|e| e.into_inner()).ceiling_bps())
                            .max()
                            .unwrap_or(MAX_RATE_BPS);
                        transport.set_max_bps(max_bps);
                    } else if multi_stream {
                        // Open a new secondary stream on this connection.
                        let b = builder.clone();
                        let disp = r.display;
                        let uid = r.display_uid;
                        let fps_req = r.fps;
                        let built = tokio::task::spawn_blocking(move || {
                            b.build(sid, mode, fps_req, disp, uid, asked, 0, false)
                        })
                        .await;
                        match built {
                            Ok(Ok(p)) => {
                                let cfg = p.config.clone();
                                let _ = ctl_tx.send(ControlBody::Config(cfg.clone()));
                                let view_arc = Arc::new(std::sync::Mutex::new(asked));
                                let uid_arc = Arc::new(std::sync::Mutex::new(cfg.display_uid));
                                let pending_uid_arc = Arc::new(std::sync::Mutex::new(None));
                                let policy_arc = Arc::new(std::sync::Mutex::new((false, 0u8)));
                                let log_mode =
                                    Arc::new(std::sync::Mutex::new((cfg.w, cfg.h, cfg.fps)));
                                let slot_disp_id = Arc::new(AtomicU32::new(p.display_id));
                                let h = transport.add_stream(
                                    p.capturer,
                                    p.encoder,
                                    HostParams {
                                        stream: sid,
                                        fps: cfg.fps,
                                        mode,
                                        rate: RateConfig {
                                            max_bps: asked.ceiling_bps(),
                                            ..rate_cfg
                                        },
                                    },
                                    HostOptions {
                                        rebuilder: Some(Box::new(Rebuilder {
                                            session_id,
                                            stream_id: sid,
                                            builder: builder.clone(),
                                            display_resize: env.display_resize.clone(),
                                            mode,
                                            fps: fps_req,
                                            display: cfg.display,
                                            display_uid: uid_arc.clone(),
                                            pending_uid: pending_uid_arc.clone(),
                                            degrade_rung: 0,
                                            force_software: false,
                                            effective_policy: policy_arc.clone(),
                                            view: view_arc.clone(),
                                            logged_mode: log_mode.clone(),
                                            wanted_bps: wanted_bps_map.clone(),
                                            transport: Some(transport.clone()),
                                            display_id: slot_disp_id,
                                            control: ctl_tx.clone(),
                                            failed: failed_tx.clone(),
                                            unavailable_since: None,
                                        })),
                                        thread_init: env.platform.thread_init(),
                                        budget: Some(env.budget.clone()),
                                        stream_size: (cfg.w, cfg.h),
                                    },
                                );
                                let log_task = AbortOnDrop(Some(tokio::spawn(log_stream(
                                    transport.clone(),
                                    h.clone(),
                                    session_id,
                                    log_mode,
                                ))));
                                env.display_resize
                                    .register_watcher(session_id, sid, cfg.display_uid);
                                let total_wanted = {
                                    let mut map = wanted_bps_map
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    map.insert(
                                        sid,
                                        u64::from(bitrate_for(cfg.w, cfg.h, cfg.fps)),
                                    );
                                    map.values().copied().sum::<u64>()
                                };
                                transport.set_wanted_bps(total_wanted);
                                let mut slot_deferred = None;
                                let mut slot_last_rebuild = Instant::now();
                                let mut slot_pending_resize = None;
                                if r.match_display {
                                    match maybe_resize_display(
                                        &env,
                                        session_id,
                                        perms.input,
                                        &r,
                                        cfg.display_uid,
                                        false,
                                        0,
                                        &ctl_tx,
                                    )
                                    .await
                                    {
                                        ResizeOutcome::Resized => {
                                            slot_deferred =
                                                Some((mode, fps_req, cfg.display, cfg.display_uid));
                                            slot_last_rebuild =
                                                Instant::now() - MIN_REBUILD_INTERVAL;
                                        }
                                        ResizeOutcome::Cooldown => {
                                            slot_pending_resize = Some((
                                                r.clone(),
                                                Instant::now() + Duration::from_secs(2),
                                            ));
                                        }
                                        ResizeOutcome::NoChange => {}
                                    }
                                }
                                streams.insert(
                                    sid,
                                    StreamSlotState {
                                        handle: h,
                                        current: (mode, fps_req, cfg.display, cfg.display_uid),
                                        view: view_arc,
                                        display_uid: uid_arc,
                                        pending_uid: pending_uid_arc,
                                        effective_policy: policy_arc,
                                        match_display: r.match_display,
                                        pending_match_resize: slot_pending_resize,
                                        built_key: asked.size_key(),
                                        deferred: slot_deferred,
                                        last_rebuild: slot_last_rebuild,
                                        _log: log_task,
                                    },
                                );
                                let max_bps = streams
                                    .values()
                                    .map(|s| s.view.lock().unwrap_or_else(|e| e.into_inner()).ceiling_bps())
                                    .max()
                                    .unwrap_or(MAX_RATE_BPS);
                                transport.set_max_bps(max_bps);
                            }
                            Ok(Err(e)) => {
                                let _ = ctl_tx.send(ControlBody::DisplaysChanged(DisplaysChanged {
                                    displays: crate::agent::describe_displays_with_guard(
                                        &*env.platform,
                                        Some(&env.display_resize),
                                    ),
                                }));
                                let _ = ctl_tx.send(ControlBody::StreamClosed(StreamClosed {
                                    stream_id: sid_u32,
                                    reason: e.to_string(),
                                }));
                            }
                            Err(_) => {
                                let _ = ctl_tx.send(ControlBody::StreamClosed(StreamClosed {
                                    stream_id: sid_u32,
                                    reason: "stream build task panicked".into(),
                                }));
                            }
                        }
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Audio(a)) })) => {
                    // Without the audio permission there is nothing to switch on.
                    if let Some(audio) = &audio {
                        audio.set(a.enabled);
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Bye(_)) })) => {
                    break (CloseReason::Unspecified, "the viewer ended the session".to_owned());
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::PathSwitch(p)) })) => {
                    if path.apply(p.path_id) {
                        // Each one restarts the send rate at 70%. They were not in the
                        // log, and a viewer moving between two equal paths all evening
                        // (35 Mbit/s down to 2) could only be guessed at from the cuts.
                        eprintln!(
                            "nexa-agent: session {session_id}: the viewer moved to another path ({}), target was {:.2} Mbit/s",
                            p.path_id,
                            transport.rate_snapshot().target_bps as f64 / 1e6
                        );
                        transport.path_switched();
                    }
                }
                Ok(Some(ControlMsg { body: Some(ControlBody::Candidates(c)) })) => path.candidates(&c),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break (CloseReason::Unspecified, "the control stream ended".to_owned()),
            },
            Some((failed_sid, err_reason)) = failed_rx.recv() => {
                streams.remove(&failed_sid);
                geometry.remove_stream(failed_sid);
                let t = transport.clone();
                let _ = tokio::task::spawn_blocking(move || t.remove_stream(failed_sid)).await;
                let total_wanted = {
                    let mut map = wanted_bps_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.remove(&failed_sid);
                    map.values().copied().sum::<u64>()
                };
                if total_wanted > 0 {
                    transport.set_wanted_bps(total_wanted);
                }
                let max_bps = streams
                    .values()
                    .map(|s| s.view.lock().unwrap_or_else(|e| e.into_inner()).ceiling_bps())
                    .max()
                    .unwrap_or(MAX_RATE_BPS);
                transport.set_max_bps(max_bps);
                let should_restore = env.display_resize.unregister_watcher(session_id, failed_sid);
                maybe_restore_displays(&env, should_restore, None).await;
                let _ = ctl_tx.send(ControlBody::DisplaysChanged(DisplaysChanged {
                    displays: crate::agent::describe_displays_with_guard(
                        &*env.platform,
                        Some(&env.display_resize),
                    ),
                }));
                if failed_sid == 0 && streams.is_empty() {
                    break (CloseReason::PipelineFailed, format!("capture failed: {err_reason}"));
                }
                let _ = ctl_tx.send(ControlBody::StreamClosed(StreamClosed {
                    stream_id: u32::from(failed_sid),
                    reason: err_reason,
                }));
            }
            _ = async {
                if let Some(due) = next_deferred_due {
                    tokio::time::sleep_until(due.into()).await;
                }
            }, if next_deferred_due.is_some() => {
                let now = Instant::now();
                let due_resizes: Vec<(u8, StreamRequest, u64, bool, u8)> = streams
                    .iter_mut()
                    .filter_map(|(&sid, slot)| {
                        if let Some((_, due)) = slot.pending_match_resize
                            && now >= due
                            && let Some((req, _)) = slot.pending_match_resize.take()
                        {
                            let cur_uid = *slot.display_uid.lock().unwrap_or_else(|e| e.into_inner());
                            let (fsw, rung) =
                                *slot.effective_policy.lock().unwrap_or_else(|e| e.into_inner());
                            return Some((sid, req, cur_uid, fsw, rung));
                        }
                        None
                    })
                    .collect();
                for (sid, req, cur_uid, fsw, rung) in due_resizes {
                    match maybe_resize_display(
                        &env,
                        session_id,
                        perms.input,
                        &req,
                        cur_uid,
                        fsw,
                        rung,
                        &ctl_tx,
                    )
                    .await
                    {
                        ResizeOutcome::Resized => {
                            if let Some(slot) = streams.get_mut(&sid) {
                                slot.deferred = Some(slot.current);
                                slot.last_rebuild = Instant::now() - MIN_REBUILD_INTERVAL;
                            }
                        }
                        ResizeOutcome::Cooldown => {
                            if let Some(slot) = streams.get_mut(&sid) {
                                slot.pending_match_resize =
                                    Some((req, Instant::now() + Duration::from_secs(2)));
                            }
                        }
                        ResizeOutcome::NoChange => {}
                    }
                }
                let now = Instant::now();
                for slot in streams.values_mut() {
                    if slot.deferred.is_some() && now >= slot.last_rebuild + MIN_REBUILD_INTERVAL
                        && let Some(next) = slot.deferred.take()
                    {
                        slot.current = next;
                        slot.built_key = slot.view.lock().unwrap_or_else(|e| e.into_inner()).size_key();
                        slot.last_rebuild = now;
                        slot.handle.request_rebuild(RebuildReason::Requested {
                            mode: next.0,
                            fps: next.1,
                            display: next.2,
                        });
                    }
                }
            }
            Ok(()) = focus.changed() => {
                if let Some(f) = focus.borrow_and_update().clone() {
                    let _ = ctl_tx.send(ControlBody::Focus(f));
                }
            }
            Some(inbound) = in_rx.recv() => match inbound {
                Inbound::Uni(StreamType::Input, recv_input) => {
                    match (&inject, &input_task) {
                        (Some(thread), None) => {
                            let tx = thread.sender();
                            input_task = Some(tokio::spawn(async move {
                                let _ = pump_input_stream(recv_input, tx).await;
                            }));
                        }
                        _ => recv_input.stop(),
                    }
                }
                Inbound::Uni(_, recv_other) => recv_other.stop(),
                Inbound::Bi(StreamType::Clipboard, send, clip_recv) => {
                    if perms.clipboard && clipboard.is_none() {
                        clipboard = start_clipboard(&env, send, clip_recv, bulk.clone());
                    } else {
                        clip_recv.stop();
                        drop(send);
                    }
                }
                Inbound::Bi(StreamType::File, send, file_recv) => match &transfers {
                    Some(t) => t.accept(send, file_recv),
                    // Refused unread: nothing is written without the permission.
                    None => transfer::refuse(send, file_recv),
                },
                Inbound::Bi(StreamType::Terminal, send, term_recv) => {
                    let task = if perms.terminal {
                        tokio::spawn(crate::shell::serve(send, term_recv, env.shell.clone()))
                    } else {
                        tokio::spawn(crate::shell::refuse(send, term_recv))
                    };
                    // Aborted with the session: the shells end with it.
                    shells.push(AbortOnDrop(Some(task)));
                }
                Inbound::Bi(_, send, other) => {
                    other.stop();
                    drop(send);
                }
            },
        }
    };

    // Invalidate this session's watcher registrations BEFORE teardown so any in-flight
    // rebuild cannot register a permanent stale watcher; defer the final idle display
    // restore until after `transport.shutdown()` joins all capture threads below.
    env.display_resize.close_session(session_id);

    // No transfer outlives its session; partial files are deleted by their tasks.
    *files.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if let Some(t) = &transfers {
        t.shutdown();
    }
    // Nothing more about the cursor after Goodbye, and no audio once the session ends.
    if let Some(c) = cursor_thread {
        let _ = tokio::task::spawn_blocking(move || c.stop()).await;
    }
    if let Some(a) = audio {
        a.shutdown().await;
    }
    let local_end = !matches!(reason, CloseReason::Unspecified);
    if local_end {
        let _ = ctl_tx.send(ControlBody::Bye(Goodbye {
            reason: reason as i32,
            message: message.clone(),
        }));
    }
    drop(ctl_tx);
    let _ = tokio::time::timeout(FLUSH_TIMEOUT * 2, writer).await;

    uni_task.abort();
    bi_task.abort();
    if let Some(task) = input_task.take() {
        task.abort();
    }
    conn.close(close::for_reason(reason).into(), message.as_bytes());

    // These block until their threads finish, and input is released last so that
    // nothing can arrive after the release.
    let _ = tokio::task::spawn_blocking(move || {
        transport.shutdown();
        if let Some(c) = clipboard {
            c.stop();
        }
        if let Some(thread) = inject {
            let _ = thread.stop();
        }
    })
    .await;

    // Now that all capture/rebuild threads have stopped, run the final idle display
    // restore check if no other native or browser watcher remains.
    let should_restore = env.display_resize.can_restore_idle();
    maybe_restore_displays(&env, should_restore, None).await;
    message
}

pub(crate) fn start_clipboard(
    env: &Arc<SessionEnv>,
    send: FramedSend,
    recv: FramedRecv,
    bulk: Arc<BulkLimiter>,
) -> Option<ClipSession> {
    let channel = ClipChannel::default();
    let backend = match env.platform.clipboard() {
        Ok(b) => b,
        Err(e) => {
            env.ui
                .event(AgentEvent::Warning(format!("clipboard unavailable: {e}")));
            return None;
        }
    };
    let ui = env.ui.clone();
    Some(channel.spawn(
        backend,
        env.device,
        (send, recv),
        ClipCallbacks {
            on_gate_release: Box::new(|_| {}),
            on_gate_progress: Box::new(|_| {}),
            on_notice: Box::new(move |n| ui.event(AgentEvent::ClipboardNotice(n))),
            // Nobody sits at the host to read a toolbar; the viewer shows both ways.
            // The log gets the copies that took a while, so "the paste waited" can be
            // told from what crossed and how long it took (the lines are timestamped).
            on_progress: Box::new(|p| eprintln!("{}", clipboard_log_line(&p))),
        },
        bulk,
    ))
}

/// One line of agent.log for a large copy: sizes and stages only, never content.
fn clipboard_log_line(p: &ClipProgress) -> String {
    let way = match p.direction {
        ClipDirection::Receiving => "from the viewer",
        ClipDirection::Sending => "to the viewer",
    };
    let stage = match p.stage {
        ClipStage::Moving => "on its way",
        ClipStage::Done => "across",
        ClipStage::Dropped => "given up",
    };
    format!(
        "nexa-agent: clipboard: {:?} {way} {stage}: {} of {} KiB",
        p.kind,
        p.done / 1024,
        p.size / 1024
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> ScreenInfo {
        ScreenInfo {
            display_id: 7,
            uid: 77,
            origin_points: (100.0, 50.0),
            size_points: (1512.0, 982.0),
            size_pixels: (3024, 1964),
            refresh_hz: 120,
            name: "test".into(),
            resizable: false,
            scale_x100: 200,
        }
    }

    #[test]
    fn retina_pixels_halve_and_offset_by_the_origin() {
        assert_eq!(
            pixels_to_points(&screen(), (3024, 1964), 300, 100),
            (250.0, 100.0)
        );
    }

    #[test]
    fn scaled_streams_map_to_the_whole_display() {
        let (x, y) = pixels_to_points(&screen(), (1512, 982), 756, 491);
        assert_eq!((x, y), (856.0, 541.0));
    }

    #[test]
    fn out_of_range_is_clamped_to_the_display() {
        assert_eq!(
            pixels_to_points(&screen(), (3024, 1964), -500, -500),
            (100.0, 50.0)
        );
        let (x, y) = pixels_to_points(&screen(), (3024, 1964), 99_999, 99_999);
        assert!(x < 100.0 + 1512.0 && y < 50.0 + 982.0);
    }

    #[test]
    fn host_points_map_back_to_stream_pixels_and_only_on_the_display() {
        let s = screen();
        for (px, py) in [(0, 0), (300, 100), (3023, 1963)] {
            let (x, y) = pixels_to_points(&s, (3024, 1964), px, py);
            assert_eq!(points_to_pixels(&s, (3024, 1964), x, y), Some((px, py)));
        }
        assert_eq!(
            points_to_pixels(&s, (1512, 982), 856.0, 541.0),
            Some((756, 491))
        );
        assert_eq!(points_to_pixels(&s, (3024, 1964), 99.0, 60.0), None);
        assert_eq!(points_to_pixels(&s, (3024, 1964), 1612.0, 60.0), None);
    }

    #[test]
    fn geometry_follows_the_streamed_display() {
        let g = Geometry::new_single(screen(), (1512, 982), 1);
        assert_eq!(
            g.to_points(0, 10, 10),
            None,
            "input for another display is dropped"
        );
        assert_eq!(g.to_points(1, 0, 0), Some((100.0, 50.0)));
        assert_eq!(g.points_to_stream(101.0, 51.0), Some((1, 1, 1)));
        assert_eq!(g.stream_pixels_per_point(), 1.0);
    }

    #[test]
    fn multistream_geometry_addresses_by_stream_id_and_supports_cross_monitor_drag() {
        let d0 = ScreenInfo {
            display_id: 1,
            uid: 101,
            origin_points: (0.0, 0.0),
            size_points: (1920.0, 1080.0),
            size_pixels: (1920, 1080),
            refresh_hz: 60,
            name: "Left".into(),
            resizable: false,
            scale_x100: 100,
        };
        let d1 = ScreenInfo {
            display_id: 2,
            uid: 202,
            origin_points: (1920.0, 0.0),
            size_points: (2560.0, 1440.0),
            size_pixels: (2560, 1440),
            refresh_hz: 60,
            name: "Right".into(),
            resizable: false,
            scale_x100: 100,
        };
        let g = Geometry::new(true, vec![d0.clone(), d1.clone()]);
        g.set_stream(0, d0, (1920, 1080), 0, None);
        g.set_stream(1, d1, (2560, 1440), 1, None);

        // Stream 0 and Stream 1 address independently by stream_id.
        assert_eq!(g.to_points(0, 100, 200), Some((100.0, 200.0)));
        assert_eq!(g.to_points(1, 100, 200), Some((2020.0, 200.0)));
        assert_eq!(g.to_points(2, 10, 10), None, "unbound stream_id dropped");

        // Cursor position resolves back to stream_id.
        assert_eq!(g.points_to_stream(100.0, 200.0), Some((0, 100, 200)));
        assert_eq!(g.points_to_stream(2020.0, 200.0), Some((1, 100, 200)));

        // Cross-monitor drag from stream 0 past x=1920 lands on display 1 cleanly.
        assert_eq!(g.to_points(0, 2020, 200), Some((2020.0, 200.0)));

        // Removing stream 1 immediately drops input addressed to stream 1.
        g.remove_stream(1);
        assert_eq!(g.to_points(1, 100, 200), None);
    }

    fn view(quality: StreamQuality, lines: u32, window: (u32, u32)) -> View {
        View {
            quality,
            lines,
            window,
        }
    }

    #[test]
    fn the_picture_follows_the_viewer_s_choices() {
        const ANY: (u32, u32) = (u32::MAX, u32::MAX);
        let window = (1440, 900);
        // Auto fits the window; with no window said, the host's own pixels.
        assert_eq!(view(StreamQuality::Auto, 0, window).bound(), window);
        assert_eq!(view(StreamQuality::Auto, 0, (0, 0)).bound(), ANY);
        // A tiny window still gets a readable picture.
        assert_eq!(
            view(StreamQuality::Auto, 0, (300, 200)).bound(),
            SMALLEST_WINDOW
        );
        // Follow window (match_display=true) streams matched pixels without window-clamping.
        let req = StreamRequest {
            match_display: true,
            lines: LINES_AUTO,
            window_w: 1440,
            window_h: 900,
            ..Default::default()
        };
        assert_eq!(View::of(&req).bound(), ANY);
        // Clear is the host's own pixels, Weak at most 720 lines, whatever the window.
        assert_eq!(view(StreamQuality::Clear, 0, window).bound(), ANY);
        assert_eq!(
            view(StreamQuality::Weak, 0, window).bound(),
            (u32::MAX, 720)
        );
        // A resolution chosen wins over the quality's.
        assert_eq!(view(StreamQuality::Weak, LINES_NATIVE, window).bound(), ANY);
        assert_eq!(
            view(StreamQuality::Clear, 1080, window).bound(),
            (u32::MAX, 1080)
        );
    }

    #[test]
    fn quality_sets_the_ceiling_and_weak_the_frame_rate() {
        let at = |q| view(q, 0, (0, 0));
        assert_eq!(at(StreamQuality::Auto).ceiling_bps(), MAX_RATE_BPS);
        assert_eq!(at(StreamQuality::Clear).ceiling_bps(), MAX_RATE_BPS);
        assert!(at(StreamQuality::Balanced).ceiling_bps() < MAX_RATE_BPS);
        assert!(at(StreamQuality::Weak).ceiling_bps() < at(StreamQuality::Balanced).ceiling_bps());
        assert_eq!(at(StreamQuality::Weak).fps_cap(), 30);
        assert_eq!(at(StreamQuality::Auto).fps_cap(), 0);
    }

    #[test]
    fn bitrate_stays_in_range() {
        assert_eq!(bitrate_for(100, 100, 1), MIN_BITRATE);
        assert_eq!(bitrate_for(7680, 4320, 120), MAX_BITRATE);
    }

    #[test]
    fn rebuilder_preserves_degrade_rung_and_applies_sw_tier_on_encoder_fallback() {
        use nexa_media::{CaptureEvent, EncodeOpts, EncodedMeta, EncoderCaps, FrameId, Recovery};
        use nexa_wire::control::{Chroma, Codec, CodecCap};

        struct DummyCap;
        impl Capturer for DummyCap {
            fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
                Ok(CaptureEvent::Idle)
            }
        }
        struct DummyEnc(bool);
        impl Encoder for DummyEnc {
            fn caps(&self) -> EncoderCaps {
                EncoderCaps {
                    hardware: self.0,
                    ..Default::default()
                }
            }
            fn encode(
                &mut self,
                _: &nexa_media::CapturedFrame,
                id: FrameId,
                _: EncodeOpts,
                _: &mut Vec<u8>,
            ) -> nexa_media::Result<EncodedMeta> {
                Ok(EncodedMeta {
                    frame_id: id,
                    key: true,
                    recovery_point: true,
                })
            }
            fn set_bitrate(&mut self, _: u32) -> nexa_media::Result<()> {
                Ok(())
            }
            fn invalidate_from(&mut self, _: FrameId) -> nexa_media::Result<Recovery> {
                Ok(Recovery::Idr)
            }
            fn on_frame_acked(&mut self, _: FrameId) {}
            fn force_idr(&mut self) {}
        }

        struct FakePlatform {
            forced_sw_calls: Mutex<Vec<(u32, u32, u32, bool)>>,
        }
        impl Platform for FakePlatform {
            fn screen(&self) -> Result<ScreenInfo, String> {
                Ok(ScreenInfo {
                    display_id: 1,
                    uid: 1001,
                    origin_points: (0.0, 0.0),
                    size_points: (3840.0, 2160.0),
                    size_pixels: (3840, 2160),
                    refresh_hz: 120,
                    name: "4K".into(),
                    resizable: false,
                    scale_x100: 100,
                })
            }
            fn capturer(&self, _: CaptureConfig) -> nexa_media::Result<Box<dyn Capturer>> {
                Ok(Box::new(DummyCap))
            }
            fn encoder(&self, cfg: EncoderConfig) -> nexa_media::Result<Box<dyn Encoder>> {
                self.encoder_for(cfg, false)
            }
            fn encoder_for(
                &self,
                cfg: EncoderConfig,
                force_software: bool,
            ) -> nexa_media::Result<Box<dyn Encoder>> {
                self.forced_sw_calls
                    .lock()
                    .unwrap()
                    .push((cfg.width, cfg.height, cfg.fps, force_software));
                Ok(Box::new(DummyEnc(!force_software)))
            }
            fn hardware_encoder_active(&self) -> bool {
                true
            }
            fn sw_profile(&self) -> Option<SwEncodeProfile> {
                Some(SwEncodeProfile {
                    tier: nexa_media::sw_probe::SwEncodeTier::B,
                    max_pixels: 2560 * 1440,
                    max_edge: 4096,
                    max_fps: 30,
                    host_mpix_per_sec: 110,
                    max_bitrate_bps: 20_000_000,
                    probed: true,
                    probed_rungs: Vec::new(),
                    override_applied: None,
                    override_fps: None,
                })
            }
            fn input_available(&self) -> bool {
                false
            }
            fn input_sink(&self) -> Result<Box<dyn nexa_session::input::InputSink>, String> {
                Err("unused".into())
            }
            fn clipboard(&self) -> Result<Box<dyn nexa_session::clip::ClipPlatform>, String> {
                Err("unused".into())
            }
        }

        let plat = Arc::new(FakePlatform {
            forced_sw_calls: Mutex::new(Vec::new()),
        });
        let cap = CodecCap {
            codec: Codec::H264 as i32,
            chroma: Chroma::Yuv420 as i32,
            max_w: 4096,
            max_h: 2304,
        };
        let caps = Caps {
            encode: vec![cap.clone()],
            decode: vec![cap],
            rfi: false,
            ltr: false,
            max_fps: 120,
            max_streams: 4,
        };
        let geometry = Arc::new(Geometry::new_single(
            plat.screen().unwrap(),
            (3840, 2160),
            0,
        ));
        let builder = Arc::new(Builder {
            platform: plat.clone(),
            host: caps.clone(),
            viewer: caps,
            geometry,
            viewer_draws_cursor: false,
            cursor: Arc::new(CursorControl::default()),
            budget: Arc::new(EncodeBudget::new(250)),
        });
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        let (fail_tx, _fail_rx) = mpsc::unbounded_channel();
        let mut rebuilder = Rebuilder {
            session_id: 1,
            stream_id: 0,
            builder: builder.clone(),
            display_resize: Arc::new(crate::agent::DisplayResizeGuard::new(Default::default())),
            mode: Mode::Office,
            fps: 60,
            display: 0,
            display_uid: Arc::new(Mutex::new(1001)),
            pending_uid: Arc::new(Mutex::new(None)),
            degrade_rung: 0,
            force_software: false,
            effective_policy: Arc::new(Mutex::new((false, 0))),
            view: Arc::new(Mutex::new(view(StreamQuality::Clear, 0, (0, 0)))),
            logged_mode: Arc::new(Mutex::new((3840, 2160, 60))),
            wanted_bps: Arc::new(Mutex::new(HashMap::new())),
            transport: None,
            display_id: Arc::new(AtomicU32::new(1)),
            control: ctl_tx,
            failed: fail_tx,
            unavailable_since: None,
        };

        // 1. Transient HW -> SW fallback drops 4K@60 down to probed Tier B (2560x1440@30).
        let r1 = rebuilder
            .rebuild(RebuildReason::EncoderFallback { transient: true })
            .unwrap();
        assert_eq!(r1.size, (2560, 1440));
        assert_eq!(r1.fps, 30);
        assert_eq!(r1.degrade_rung, 0);

        // 2. Stage 2 overload rung 1 steps 1440p -> 1080p.
        let r2 = rebuilder
            .rebuild(RebuildReason::Overload { degrade_rung: 1 })
            .unwrap();
        assert_eq!(r2.size, (1920, 1080));
        assert_eq!(r2.degrade_rung, 1);

        // 3. Subsequent AccessLost preserves both force_software and degrade_rung = 1.
        let r3 = rebuilder.rebuild(RebuildReason::AccessLost).unwrap();
        assert_eq!(r3.size, (1920, 1080));
        assert_eq!(r3.degrade_rung, 1);

        // 4. Explicit Overload step-up back to rung 0 restores 2560x1440.
        let r4 = rebuilder
            .rebuild(RebuildReason::Overload { degrade_rung: 0 })
            .unwrap();
        assert_eq!(r4.size, (2560, 1440));
        assert_eq!(r4.degrade_rung, 0);

        let calls = plat.forced_sw_calls.lock().unwrap();
        assert!(calls.iter().all(|c| c.3), "all post-fallback builds must pass force_software=true");
    }

    #[test]
    fn display_resize_guard_enforces_input_policy_and_exclusive_viewer() {
        use crate::agent::{DisplayResizeConfig, DisplayResizeGuard};
        use nexa_media::display_mode::DisplayResizePolicy;

        let guard = DisplayResizeGuard::new(DisplayResizeConfig {
            policy: DisplayResizePolicy::Virtual,
            extra_resizable: vec!["OptInMonitor".into()],
            allow_dpi_sync: false,
            restore_dir: None,
        });

        let vdd = ScreenInfo {
            display_id: 1,
            uid: 111,
            origin_points: (0.0, 0.0),
            size_points: (1920.0, 1080.0),
            size_pixels: (1920, 1080),
            refresh_hz: 60,
            name: "Virtual Display".into(),
            resizable: true,
            scale_x100: 100,
        };
        let phys = ScreenInfo {
            uid: 222,
            name: "DELL P2425D".into(),
            resizable: false,
            ..vdd.clone()
        };
        let opt_in = ScreenInfo {
            uid: 333,
            name: "OptInMonitor".into(),
            resizable: false,
            ..vdd.clone()
        };

        // View-only session (perms_input = false) is ALWAYS denied.
        assert!(!guard.can_touch_display(1, false, &vdd));
        // Physical monitor is denied under default Virtual policy; opt-in monitor is allowed.
        assert!(!guard.can_touch_display(1, true, &phys));
        assert!(guard.can_touch_display(1, true, &opt_in));
        // Exclusive owner with input permission is allowed on virtual display.
        guard.register_watcher(1, 0, vdd.uid);
        assert!(guard.can_touch_display(1, true, &vdd));
        // Second viewer joining the same display locks OS resize.
        guard.register_watcher(2, 0, vdd.uid);
        assert!(!guard.can_touch_display(1, true, &vdd));
        assert!(!guard.can_touch_display(2, true, &vdd));
        // Active browser session also locks OS resize.
        guard.unregister_session(2);
        assert!(guard.can_touch_display(1, true, &vdd));
        let browsers = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let b2 = browsers.clone();
        guard.set_browser_counter(Arc::new(move || b2.load(Relaxed)));
        assert!(!guard.can_touch_display(1, true, &vdd));
        browsers.store(0, Relaxed);
        assert!(guard.can_touch_display(1, true, &vdd));
        // Cooldown enforces 2s minimum spacing and unregister triggers restore once mutated.
        let t0 = Instant::now();
        assert!(guard.cooldown_ready(vdd.uid, t0));
        guard.note_mutated(vdd.uid, t0);
        assert!(!guard.cooldown_ready(vdd.uid, t0 + Duration::from_secs(1)));
        assert!(guard.cooldown_ready(vdd.uid, t0 + Duration::from_secs(2)));
        assert!(guard.can_restore_for_session(1, true));
        assert!(!guard.can_restore_for_session(1, false));
        guard.register_watcher(2, 0, vdd.uid);
        assert!(!guard.can_restore_for_session(1, true));
        guard.unregister_session(2);
        assert!(guard.can_restore_for_session(1, true));
        assert!(guard.unregister_session(1));
    }
}
