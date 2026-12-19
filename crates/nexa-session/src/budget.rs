//! Host-wide software CPU encode-budget controller (single actuator).
//!
//! All active host streams (native QUIC sessions and browser WebRTC streams) report
//! per-frame active CPU busy time (`capture/convert + encode`) into one shared
//! [`EncodeBudget`]. Only this controller makes FPS throttle and resolution-rung
//! decisions, preventing multi-session oscillation across up to `MAX_SESSIONS = 4`
//! concurrent streams.
//!
//! Control stages:
//! 1. **Stage 1 — Soft FPS throttling (in-place, no rebuild)**: triggered when a software
//!    stream's EMA busy time exceeds `0.80 * target_interval` for >= 3 s (>= 15 active
//!    frames) OR when aggregate host software pixel-rate demand exceeds the probed host
//!    budget. Non-focused background streams throttle first so the focused stream keeps
//!    60–70% of host budget; idle streams (0–2 fps) draw near-zero budget.
//! 2. **Stage 2 — Resolution rung step-down (rebuild)**: triggered only when sustained
//!    overload persists at <= 15 fps (`ema_busy_ms > 55 ms` for >= 5 s). Increments
//!    `degrade_rung` (durable in `Rebuilder`) up to rung 3 (720p).
//! 3. **Hysteresis step-up**: at least 15 s at `< 0.45 * next_interval` before FPS step-up;
//!    at least 30 s with exponential backoff (`30 s -> 60 s -> 120 s`) on repeat trip before
//!    resolution rung step-up.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// Overload trigger fraction of the current frame interval (leaves clear margin above the
/// 0.55 admission threshold used by `sw_probe`).
const OVERLOAD_FRACTION: f64 = 0.80;
/// Headroom fraction required before stepping FPS or resolution back up.
/// Sits cleanly between the 0.55 `sw_probe` admission ceiling and 0.80 overload trigger
/// so a Tier B stream admitted near 18 ms (0.54 × 33.3 ms) can recover to 30 fps cleanly.
const HEADROOM_FRACTION: f64 = 0.65;
/// Sustained overload duration before Stage 1 FPS step-down.
const OVERLOAD_HOLD: Duration = Duration::from_secs(3);
/// Minimum active content frames during `OVERLOAD_HOLD` before stepping down.
const OVERLOAD_MIN_FRAMES: u32 = 15;
/// Busy time threshold at <= 15 fps for Stage 2 resolution rung step-down.
const SEVERE_BUSY_MS: f64 = 55.0;
/// Sustained severe overload duration before incrementing `degrade_rung`.
const SEVERE_HOLD: Duration = Duration::from_secs(5);
/// Minimum FPS floor for Stage 1 before Stage 2 resolution step-down kicks in.
const MIN_SOFT_FPS: u32 = 15;
/// Maximum degrade rung (0 = native/probed, 1 = 1440p, 2 = 1080p, 3 = 720p).
pub const MAX_DEGRADE_RUNG: u8 = 3;
/// Sustained headroom duration before stepping FPS back up.
const FPS_STEP_UP_HOLD: Duration = Duration::from_secs(15);
/// Base sustained headroom duration before stepping resolution rung back up.
const RUNG_STEP_UP_BASE: Duration = Duration::from_secs(30);
/// Recency window treating a stream as having active user input focus.
const FOCUS_WINDOW: Duration = Duration::from_secs(10);
/// Streams below this content FPS are considered idle and exempt from host-budget draw.
const IDLE_CONTENT_FPS: f64 = 2.0;

/// Discrete FPS ladder used for Stage 1 in-place throttling.
const FPS_LADDER: [u32; 5] = [60, 45, 30, 20, 15];

/// Identifier for one registered stream inside [`EncodeBudget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamBudgetId(u64);

/// Directive returned by [`EncodeBudget::report_frame`] to the reporting stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetDirective {
    pub target_fps: u32,
    pub target_degrade_rung: u8,
}

#[derive(Clone, Debug)]
struct StreamSlot {
    hardware: bool,
    width: u32,
    height: u32,
    configured_fps: u32,
    effective_fps: u32,
    degrade_rung: u8,
    ema_busy_ms: f64,
    recent_content_fps: f64,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    overloaded_since: Option<Instant>,
    overload_frames: u32,
    severe_since: Option<Instant>,
    fps_headroom_since: Option<Instant>,
    rung_headroom_since: Option<Instant>,
    rung_trip_count: u32,
}

impl StreamSlot {
    fn new(
        hardware: bool,
        width: u32,
        height: u32,
        configured_fps: u32,
        degrade_rung: u8,
    ) -> Self {
        let fps = configured_fps.max(1);
        Self {
            hardware,
            width,
            height,
            configured_fps: fps,
            effective_fps: fps,
            degrade_rung: degrade_rung.min(MAX_DEGRADE_RUNG),
            ema_busy_ms: 0.0,
            recent_content_fps: 0.0,
            last_frame_at: None,
            last_input_at: None,
            overloaded_since: None,
            overload_frames: 0,
            severe_since: None,
            fps_headroom_since: None,
            rung_headroom_since: None,
            rung_trip_count: 0,
        }
    }

    fn is_focused(&self, now: Instant) -> bool {
        self.last_input_at
            .is_some_and(|t| now.saturating_duration_since(t) <= FOCUS_WINDOW)
    }

    /// Active pixel rate in pixels/second contributed by this software stream.
    fn active_pixels_per_sec(&self, now: Instant) -> f64 {
        if self.hardware {
            return 0.0;
        }
        // Decay content FPS if the stream has been quiet for > 1 s.
        let idle_for = self
            .last_frame_at
            .map(|t| now.saturating_duration_since(t))
            .unwrap_or(Duration::MAX);
        if idle_for > Duration::from_secs(2) || self.recent_content_fps < IDLE_CONTENT_FPS {
            return 0.0;
        }
        f64::from(self.width) * f64::from(self.height) * self.recent_content_fps
    }
}

/// Host-wide CPU encode-budget controller shared across all active sessions.
pub struct EncodeBudget {
    next_id: AtomicU64,
    host_budget_pix_per_sec: AtomicU64,
    streams: Mutex<HashMap<StreamBudgetId, StreamSlot>>,
}

impl EncodeBudget {
    /// Creates a host-wide budget with aggregate software capacity `host_mpix_per_sec` (MPix/s).
    pub fn new(host_mpix_per_sec: u32) -> Self {
        let pix = u64::from(host_mpix_per_sec.max(20)) * 1_000_000;
        Self {
            next_id: AtomicU64::new(1),
            host_budget_pix_per_sec: AtomicU64::new(pix),
            streams: Mutex::new(HashMap::new()),
        }
    }

    /// Updates the aggregate host software pixel-rate capacity (e.g. after async probe completes).
    pub fn set_host_mpix_per_sec(&self, host_mpix_per_sec: u32) {
        let pix = u64::from(host_mpix_per_sec.max(20)) * 1_000_000;
        self.host_budget_pix_per_sec.store(pix, Relaxed);
    }

    /// Registers a stream and returns an RAII guard that unregisters it on drop.
    pub fn register(
        self: &Arc<Self>,
        hardware: bool,
        width: u32,
        height: u32,
        configured_fps: u32,
        degrade_rung: u8,
    ) -> StreamBudgetGuard {
        let id = StreamBudgetId(self.next_id.fetch_add(1, Relaxed));
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                StreamSlot::new(hardware, width, height, configured_fps, degrade_rung),
            );
        StreamBudgetGuard {
            budget: Arc::clone(self),
            id,
        }
    }

    /// Unregisters a stream (called automatically by [`StreamBudgetGuard::drop`]).
    pub fn unregister(&self, id: StreamBudgetId) {
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Notes user input on stream `id` so focus priority weighting keeps 60–70% of host budget
    /// on the actively controlled stream.
    pub fn note_input(&self, id: StreamBudgetId, now: Instant) {
        if let Some(slot) = self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
        {
            slot.last_input_at = Some(now);
        }
    }

    /// Updates geometry/capabilities after a pipeline rebuild while preserving focus and
    /// backoff history.
    pub fn update_pipeline(
        &self,
        id: StreamBudgetId,
        hardware: bool,
        width: u32,
        height: u32,
        configured_fps: u32,
        degrade_rung: u8,
    ) {
        if let Some(slot) = self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
        {
            let fps = configured_fps.max(1);
            slot.hardware = hardware;
            slot.width = width;
            slot.height = height;
            slot.configured_fps = fps;
            slot.effective_fps = fps;
            slot.degrade_rung = degrade_rung.min(MAX_DEGRADE_RUNG);
            slot.ema_busy_ms = 0.0;
            slot.overloaded_since = None;
            slot.overload_frames = 0;
            slot.severe_since = None;
            slot.fps_headroom_since = None;
            slot.rung_headroom_since = None;
        }
    }

    /// Reports one **active content frame's** CPU busy duration (`capture/convert + encode`,
    /// excluding idle waits and `REPEAT` frames) and returns the authoritative directive.
    pub fn report_frame(
        &self,
        id: StreamBudgetId,
        busy: Duration,
        now: Instant,
    ) -> BudgetDirective {
        let host_budget = self.host_budget_pix_per_sec.load(Relaxed) as f64;
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(&id) else {
            return BudgetDirective {
                target_fps: 30,
                target_degrade_rung: 0,
            };
        };

        if slot.hardware {
            return BudgetDirective {
                target_fps: slot.configured_fps,
                target_degrade_rung: 0,
            };
        }

        // 1. Update EMA busy time & active content FPS.
        let busy_ms = busy.as_secs_f64() * 1000.0;
        if slot.last_frame_at.is_none() {
            slot.ema_busy_ms = busy_ms;
            slot.recent_content_fps = f64::from(slot.effective_fps).min(30.0);
        } else {
            slot.ema_busy_ms = 0.2 * busy_ms + 0.8 * slot.ema_busy_ms;
            if let Some(prev) = slot.last_frame_at {
                let dt = now.saturating_duration_since(prev).as_secs_f64();
                let inst_fps = if dt > 0.001 { (1.0 / dt).min(240.0) } else { 240.0 };
                slot.recent_content_fps = 0.2 * inst_fps + 0.8 * slot.recent_content_fps;
            }
        }
        slot.last_frame_at = Some(now);

        // 2. Inspect aggregate host-wide software pixel-rate demand & focus priority.
        let mut total_pix_s = 0.0f64;
        let mut any_other_focused = false;
        let mut any_unfocused_can_shed = false;
        let mut active_sw_streams = 0usize;
        for (&other_id, s) in map.iter() {
            let rate = s.active_pixels_per_sec(now);
            if rate > 0.0 {
                total_pix_s += rate;
                active_sw_streams += 1;
                if other_id != id && !s.is_focused(now) && s.effective_fps > MIN_SOFT_FPS {
                    any_unfocused_can_shed = true;
                }
            }
            if other_id != id && s.is_focused(now) && rate > 0.0 {
                any_other_focused = true;
            }
        }

        let slot = map.get_mut(&id).expect("checked above");
        let self_focused = slot.is_focused(now);
        let target_interval_ms = 1000.0 / f64::from(slot.effective_fps.max(1));

        // Focus-weighted host overload check: when multiple active software streams exceed
        // host capacity, unfocused streams shed load first (leaving 60–70% for the focused
        // stream). The focused stream only sheds for aggregate host budget once unfocused
        // streams have already reached `MIN_SOFT_FPS` (or if its own `frame_overloaded` trips).
        let host_overloaded = if active_sw_streams > 1 && total_pix_s > host_budget {
            if !self_focused && any_other_focused {
                true
            } else if self_focused && any_unfocused_can_shed {
                false
            } else {
                slot.active_pixels_per_sec(now) > host_budget * 0.70
                    || total_pix_s > host_budget * 1.15
            }
        } else {
            total_pix_s > host_budget
        };

        let frame_overloaded = slot.ema_busy_ms > OVERLOAD_FRACTION * target_interval_ms;

        if frame_overloaded || host_overloaded {
            slot.fps_headroom_since = None;
            slot.rung_headroom_since = None;
            let since = *slot.overloaded_since.get_or_insert(now);
            slot.overload_frames = slot.overload_frames.saturating_add(1);

            if now.saturating_duration_since(since) >= OVERLOAD_HOLD
                && slot.overload_frames >= OVERLOAD_MIN_FRAMES
            {
                let next_lower = step_down_fps(slot.effective_fps);
                if next_lower < slot.effective_fps {
                    slot.effective_fps = next_lower;
                    slot.overloaded_since = None;
                    slot.overload_frames = 0;
                    slot.severe_since = None;
                }
            }

            // Stage 2: resolution rung step-down only if already at <= 15 fps and still > 55 ms for 5 s.
            if slot.effective_fps <= MIN_SOFT_FPS && slot.ema_busy_ms > SEVERE_BUSY_MS {
                let severe_since = *slot.severe_since.get_or_insert(now);
                if now.saturating_duration_since(severe_since) >= SEVERE_HOLD
                    && slot.degrade_rung < MAX_DEGRADE_RUNG
                {
                    slot.degrade_rung += 1;
                    slot.rung_trip_count = slot.rung_trip_count.saturating_add(1);
                    slot.severe_since = None;
                    slot.overloaded_since = None;
                    slot.overload_frames = 0;
                }
            } else {
                slot.severe_since = None;
            }
        } else {
            slot.overloaded_since = None;
            slot.overload_frames = 0;
            slot.severe_since = None;

            // Step-up hysteresis: only when host pixel-rate also has headroom (< 75% budget).
            let host_has_headroom = total_pix_s < host_budget * 0.75;
            if slot.effective_fps < slot.configured_fps {
                let candidate_fps = step_up_fps(slot.effective_fps, slot.configured_fps);
                let next_interval_ms = 1000.0 / f64::from(candidate_fps.max(1));
                if host_has_headroom && slot.ema_busy_ms < HEADROOM_FRACTION * next_interval_ms {
                    let since = *slot.fps_headroom_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= FPS_STEP_UP_HOLD {
                        slot.effective_fps = candidate_fps;
                        slot.fps_headroom_since = None;
                    }
                } else {
                    slot.fps_headroom_since = None;
                }
                slot.rung_headroom_since = None;
            } else if slot.degrade_rung > 0 {
                let cur_interval_ms = 1000.0 / f64::from(slot.configured_fps.max(1));
                if host_has_headroom && slot.ema_busy_ms < HEADROOM_FRACTION * cur_interval_ms {
                    let since = *slot.rung_headroom_since.get_or_insert(now);
                    let shift = slot.rung_trip_count.saturating_sub(1).min(2); // 1x, 2x, 4x => 30s, 60s, 120s
                    let hold = RUNG_STEP_UP_BASE * (1u32 << shift);
                    if now.saturating_duration_since(since) >= hold {
                        slot.degrade_rung -= 1;
                        slot.rung_headroom_since = None;
                    }
                } else {
                    slot.rung_headroom_since = None;
                }
            }
        }

        BudgetDirective {
            target_fps: slot.effective_fps,
            target_degrade_rung: slot.degrade_rung,
        }
    }
}

/// RAII handle that unregisters a stream from [`EncodeBudget`] when dropped.
pub struct StreamBudgetGuard {
    budget: Arc<EncodeBudget>,
    id: StreamBudgetId,
}

impl StreamBudgetGuard {
    pub fn id(&self) -> StreamBudgetId {
        self.id
    }

    pub fn budget(&self) -> &Arc<EncodeBudget> {
        &self.budget
    }
}

impl Drop for StreamBudgetGuard {
    fn drop(&mut self) {
        self.budget.unregister(self.id);
    }
}

fn step_down_fps(current: u32) -> u32 {
    for &rung in &FPS_LADDER {
        if rung < current {
            return rung;
        }
    }
    current.min(MIN_SOFT_FPS)
}

fn step_up_fps(current: u32, max_fps: u32) -> u32 {
    for &rung in FPS_LADDER.iter().rev() {
        if rung > current && rung <= max_fps {
            return rung;
        }
    }
    max_fps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_oscillation_under_steady_60_percent_load() {
        let budget = Arc::new(EncodeBudget::new(220));
        let g = budget.register(false, 2560, 1440, 30, 0);
        let t0 = Instant::now();
        // 60% of 33.3 ms = 20 ms -> strictly below 80% (26.6 ms) trigger.
        for i in 0..200 {
            let now = t0 + Duration::from_millis(i * 33);
            let d = budget.report_frame(g.id(), Duration::from_millis(20), now);
            assert_eq!(d.target_fps, 30);
            assert_eq!(d.target_degrade_rung, 0);
        }
    }

    #[test]
    fn stage1_throttles_fps_then_stage2_steps_down_resolution_rung() {
        let budget = Arc::new(EncodeBudget::new(110));
        let g = budget.register(false, 2560, 1440, 30, 0);
        let mut now = Instant::now();

        // Feed 30 ms frames (> 0.80 * 33.3 ms = 26.7 ms) for 4 seconds.
        let mut last = BudgetDirective {
            target_fps: 30,
            target_degrade_rung: 0,
        };
        for _ in 0..45 {
            now += Duration::from_millis(100);
            last = budget.report_frame(g.id(), Duration::from_millis(30), now);
        }
        assert!(last.target_fps < 30, "expected Stage 1 FPS step-down, got {last:?}");
        assert_eq!(last.target_degrade_rung, 0);

        // Push down to 15 fps and hold > 55 ms busy time for > 5 s -> Stage 2 rung step-down.
        for _ in 0..120 {
            now += Duration::from_millis(100);
            last = budget.report_frame(g.id(), Duration::from_millis(62), now);
        }
        assert_eq!(last.target_fps, 15);
        assert!(last.target_degrade_rung >= 1, "expected Stage 2 rung step-down, got {last:?}");
    }

    #[test]
    fn exponential_backoff_on_rung_step_up() {
        let budget = Arc::new(EncodeBudget::new(220));
        let g = budget.register(false, 2560, 1440, 15, 0);
        let mut now = Instant::now();

        // Trip rung 0 -> 1 (trip_count = 1 -> 30s hold).
        let mut d = BudgetDirective {
            target_fps: 15,
            target_degrade_rung: 0,
        };
        for _ in 0..60 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(62), now);
        }
        assert_eq!(d.target_degrade_rung, 1);

        // Give light load (10 ms < 0.45 * 66.7 ms) for 20 s -> must NOT step up yet.
        for _ in 0..200 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(10), now);
        }
        assert_eq!(d.target_degrade_rung, 1);

        // Continue another 15 s (total 35 s >= 30 s) -> steps back to rung 0.
        for _ in 0..150 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(10), now);
        }
        assert_eq!(d.target_degrade_rung, 0);

        // Second trip (trip_count = 2 -> 60s hold).
        for _ in 0..65 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(62), now);
        }
        assert_eq!(d.target_degrade_rung, 1);

        // 40 s of headroom is NOT enough on the second trip (needs 60 s).
        for _ in 0..400 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(10), now);
        }
        assert_eq!(d.target_degrade_rung, 1);

        // Another 25 s (total 65 s >= 60 s) -> steps back up.
        for _ in 0..250 {
            now += Duration::from_millis(100);
            d = budget.report_frame(g.id(), Duration::from_millis(10), now);
        }
        assert_eq!(d.target_degrade_rung, 0);
    }

    #[test]
    fn focus_priority_throttles_background_stream_first_while_idle_stream_is_free() {
        // Host budget 150 MPix/s: two 1440p@30 streams = 2 * 110.6 = 221 MPix/s > 150 MPix/s.
        let budget = Arc::new(EncodeBudget::new(150));
        let focused = budget.register(false, 2560, 1440, 30, 0);
        let background = budget.register(false, 2560, 1440, 30, 0);
        let mut now = Instant::now();
        budget.note_input(focused.id(), now);

        let mut d_foc = BudgetDirective { target_fps: 30, target_degrade_rung: 0 };
        let mut d_bg = BudgetDirective { target_fps: 30, target_degrade_rung: 0 };
        for _ in 0..110 {
            now += Duration::from_millis(33);
            budget.note_input(focused.id(), now);
            // Both report healthy per-frame encode time (12 ms), so ONLY host budget triggers.
            d_foc = budget.report_frame(focused.id(), Duration::from_millis(12), now);
            d_bg = budget.report_frame(background.id(), Duration::from_millis(12), now);
        }
        assert!(
            d_bg.target_fps < d_foc.target_fps,
            "background stream ({d_bg:?}) should throttle before focused stream ({d_foc:?})"
        );
    }

    #[test]
    fn hardware_streams_never_throttle_cpu_budget() {
        let budget = Arc::new(EncodeBudget::new(62));
        let hw = budget.register(true, 3840, 2160, 60, 0);
        let mut now = Instant::now();
        for _ in 0..60 {
            now += Duration::from_millis(100);
            let d = budget.report_frame(hw.id(), Duration::from_millis(80), now);
            assert_eq!(d.target_fps, 60);
            assert_eq!(d.target_degrade_rung, 0);
        }
    }
}
