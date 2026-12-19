//! Adaptive software-encoder capability probe and pixel-area tiering.
//!
//! Replaces hardcoded 1080p software ceilings with a bottom-up, realistic-frame
//! micro-benchmark that runs through each platform's real pixel-conversion + encode
//! entry point:
//! - Windows: `bgra_to_nv12_into` + `MfEncoder`
//! - Linux: `OpenH264Encoder` (`fill_i420_from_bgra` + OpenH264 encode)
//!
//! Admission thresholds are strictly <= 0.55 * frame_interval (9 ms for 60 fps,
//! 18 ms for 30 fps) so that tiers leave clear headroom below the runtime
//! `EncodeBudget` overload trigger (0.80 * frame_interval) and never oscillate.

use std::{
    fmt,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

/// Environment variable overriding the probed software-encoder ceiling.
/// Accepts `720p`, `1080p`, `1440p`, `4k`/`2160p`, `WxH`, or `WxH@FPS`.
pub const SW_MAX_RES_ENV: &str = "NEXA_SW_MAX_RES";

/// Admission ceiling for 60 fps (<= 0.55 * 16.67 ms).
pub const ADMIT_60FPS_MS: f64 = 9.0;
/// Admission ceiling for 30 fps (<= 0.55 * 33.33 ms).
pub const ADMIT_30FPS_MS: f64 = 18.0;

/// Bottom-up probe ladder in ascending pixel-area order.
pub const PROBE_RUNGS: [(u32, u32); 4] = [
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

/// Coarse software-encoding performance tier derived from the micro-benchmark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SwEncodeTier {
    /// 720p@30 fallback for heavily constrained CPUs / small VMs.
    D,
    /// 1080p@30 (or 1080p@60 when 1080p <= 9 ms but 1440p exceeds 30 fps budget).
    C,
    /// 1440p@30 (sharpness-first Office tier; supports portrait 1440x2560 too).
    B,
    /// 1440p@60.
    A,
    /// 4K@30 / 1440p@60 / 5120x1440@30 (requires >= 8 logical cores).
    S,
}

impl SwEncodeTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::S => "S",
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
        }
    }
}

impl fmt::Display for SwEncodeTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Measured timing for one probe rung through the real conversion + encode path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RungTiming {
    pub idr_ms: f64,
    pub median_p_ms: f64,
}

impl RungTiming {
    /// Effective busy time per frame combining steady-state P-frame cost and amortized IDR spike.
    pub fn t_busy_ms(self) -> f64 {
        self.median_p_ms.max(self.idr_ms / 2.5)
    }
}

/// Recorded sample for a single rung in [`SwEncodeProfile::probed_rungs`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RungSample {
    pub width: u32,
    pub height: u32,
    pub idr_ms: f64,
    pub median_p_ms: f64,
    pub t_busy_ms: f64,
}

/// Effective software-encoder capability profile used by `caps()`, encoders, `Builder`,
/// and the host-wide `EncodeBudget`.
#[derive(Clone, Debug, PartialEq)]
pub struct SwEncodeProfile {
    pub tier: SwEncodeTier,
    /// Maximum encoded pixel area (`w * h`), orientation-independent.
    pub max_pixels: u32,
    /// Maximum single dimension (`max(w, h)`), preserving ultrawide & portrait shapes.
    pub max_edge: u32,
    pub max_fps: u32,
    /// Aggregate host software pixel-rate budget in MPix/s across all concurrent streams.
    pub host_mpix_per_sec: u32,
    /// Maximum target bitrate for the software encoder at this tier.
    pub max_bitrate_bps: u32,
    /// True when produced by a completed benchmark; false for the conservative startup default.
    pub probed: bool,
    pub probed_rungs: Vec<RungSample>,
    pub override_applied: Option<String>,
    /// Explicit `@FPS` ceiling from an override (`None` when override specified resolution only).
    pub override_fps: Option<u32>,
}

impl SwEncodeProfile {
    /// Conservative placeholder returned immediately while the background probe is running.
    pub fn conservative_default() -> Self {
        Self {
            tier: SwEncodeTier::C,
            max_pixels: 1920 * 1080,
            max_edge: 2560,
            max_fps: 30,
            host_mpix_per_sec: 78,
            max_bitrate_bps: 12_000_000,
            probed: false,
            probed_rungs: Vec::new(),
            override_applied: None,
            override_fps: None,
        }
    }

    /// Maximum software frame rate admitted for a concrete stream resolution `(width, height)`.
    ///
    /// Uses the smallest probed rung covering `width * height` so a Tier B host whose
    /// 1080p rung passed `<= ADMIT_60FPS_MS` (9 ms) still runs 60 fps at `<= 1080p`
    /// while capping `1440p` at 30 fps. Locks to `<= 30 fps` when `degrade_rung > 0`
    /// so an overloaded stream stepping down from 1440p to 1080p never jumps to 60 fps
    /// and re-triggers overload.
    pub fn fps_for(&self, width: u32, height: u32, degrade_rung: u8) -> u32 {
        let base = if !self.probed_rungs.is_empty() {
            let area = u64::from(width.max(2)) * u64::from(height.max(2));
            let covering = self
                .probed_rungs
                .iter()
                .filter(|r| u64::from(r.width) * u64::from(r.height) >= area)
                .min_by_key(|r| u64::from(r.width) * u64::from(r.height))
                .or_else(|| {
                    self.probed_rungs
                        .iter()
                        .max_by_key(|r| u64::from(r.width) * u64::from(r.height))
                });
            match covering {
                Some(r) if r.t_busy_ms <= ADMIT_60FPS_MS => 60,
                Some(_) => 30,
                None => self.max_fps,
            }
        } else {
            self.max_fps
        };
        let capped = match self.override_fps {
            Some(ov_fps) => ov_fps.max(1),
            None => base.max(1),
        };
        if degrade_rung > 0 {
            capped.min(30)
        } else {
            capped
        }
    }

    /// Maximum FPS to advertise in `Caps.max_fps` across all admitted resolutions
    /// (so wire negotiation does not clamp `1080p@60` on a Tier B host down to 30 fps).
    pub fn caps_max_fps(&self) -> u32 {
        if let Some(ov_fps) = self.override_fps {
            return ov_fps.max(1);
        }
        let best_rung = self
            .probed_rungs
            .iter()
            .filter(|r| u64::from(r.width) * u64::from(r.height) <= u64::from(self.max_pixels))
            .map(|r| if r.t_busy_ms <= ADMIT_60FPS_MS { 60 } else { 30 })
            .max()
            .unwrap_or(self.max_fps);
        best_rung.max(self.max_fps).max(1)
    }

    /// Concise human-readable diagnostic summary for startup logs and `nexa-agent doctor`.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "tier {} (max_pixels={}, max_edge={}, max_fps={}, budget={} MPix/s, max_bitrate={:.1} Mbit/s",
            self.tier,
            self.max_pixels,
            self.max_edge,
            self.max_fps,
            self.host_mpix_per_sec,
            f64::from(self.max_bitrate_bps) / 1e6,
        );
        if !self.probed {
            s.push_str(", probing");
        }
        if let Some(ref ov) = self.override_applied {
            s.push_str(&format!(", override={ov}"));
        }
        s.push(')');
        if !self.probed_rungs.is_empty() {
            s.push_str(" [");
            for (i, r) in self.probed_rungs.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&format!(
                    "{}x{}: {:.1}ms (P={:.1}ms, IDR={:.1}ms)",
                    r.width, r.height, r.t_busy_ms, r.median_p_ms, r.idr_ms
                ));
            }
            s.push(']');
        }
        s
    }
}

/// Parsed user override from `--sw-max-resolution` or `NEXA_SW_MAX_RES`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwResOverride {
    pub raw: String,
    pub max_pixels: u32,
    pub max_edge: u32,
    pub max_fps: Option<u32>,
}

/// Parses a software resolution override (`720p`, `1080p`, `1440p`, `4k`/`2160p`, `WxH`, or `WxH@FPS`).
pub fn parse_sw_res_override(raw: &str) -> Result<SwResOverride, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty resolution override".into());
    }
    let (res_part, fps_part) = match trimmed.split_once('@') {
        Some((r, f)) => {
            let fps: u32 = f
                .trim()
                .parse()
                .map_err(|_| format!("invalid fps in '{trimmed}'"))?;
            if !(1..=120).contains(&fps) {
                return Err(format!("fps must be between 1 and 120 in '{trimmed}'"));
            }
            (r.trim(), Some(fps))
        }
        None => (trimmed, None),
    };
    let lower = res_part.to_ascii_lowercase();
    let (w, h): (u32, u32) = match lower.as_str() {
        "720p" | "hd" => (1280, 720),
        "1080p" | "fhd" => (1920, 1080),
        "1440p" | "qhd" | "2k" => (2560, 1440),
        "2160p" | "4k" | "uhd" => (3840, 2160),
        other => {
            let (ws, hs) = other
                .split_once('x')
                .ok_or_else(|| format!("expected WxH[@FPS] or 720p/1080p/1440p/4k, got '{trimmed}'"))?;
            let w: u32 = ws
                .trim()
                .parse()
                .map_err(|_| format!("invalid width in '{trimmed}'"))?;
            let h: u32 = hs
                .trim()
                .parse()
                .map_err(|_| format!("invalid height in '{trimmed}'"))?;
            if !(320..=8192).contains(&w) || !(240..=8192).contains(&h) {
                return Err(format!("dimensions out of range (320..=8192 x 240..=8192) in '{trimmed}'"));
            }
            (w & !1, h & !1)
        }
    };
    let max_pixels = w
        .checked_mul(h)
        .ok_or_else(|| format!("pixel count overflow in '{trimmed}'"))?;
    let max_edge = w.max(h).max(1920);
    Ok(SwResOverride {
        raw: trimmed.to_owned(),
        max_pixels,
        max_edge,
        max_fps: fps_part,
    })
}

static CLI_OVERRIDE: Mutex<Option<SwResOverride>> = Mutex::new(None);

/// Registers a CLI override (`--sw-max-resolution`), taking precedence over `NEXA_SW_MAX_RES`.
pub fn set_cli_override(raw: &str) -> Result<SwResOverride, String> {
    let parsed = parse_sw_res_override(raw)?;
    *CLI_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = Some(parsed.clone());
    Ok(parsed)
}

/// Active override from CLI (`--sw-max-resolution`) or environment (`NEXA_SW_MAX_RES`).
pub fn active_override() -> Option<SwResOverride> {
    if let Some(ov) = CLI_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(ov);
    }
    let raw = std::env::var(SW_MAX_RES_ENV).ok()?;
    match parse_sw_res_override(&raw) {
        Ok(ov) => Some(ov),
        Err(e) => {
            eprintln!("nexa-media: ignoring invalid {SW_MAX_RES_ENV}: {e}");
            None
        }
    }
}

/// Applies an optional override to a probed [`SwEncodeProfile`].
pub fn apply_override(mut profile: SwEncodeProfile, ov: Option<SwResOverride>) -> SwEncodeProfile {
    let Some(ov) = ov else {
        return profile;
    };
    profile.max_pixels = ov.max_pixels;
    profile.max_edge = ov.max_edge;
    profile.override_fps = ov.max_fps;
    if let Some(fps) = ov.max_fps {
        profile.max_fps = fps;
    } else if !profile.probed_rungs.is_empty() {
        // Resolution-only override (e.g. `1440p` without `@FPS`): keep probed FPS for
        // the overridden area rather than promoting a 30 fps host into Tier A 60 fps.
        let area = u64::from(profile.max_pixels);
        let covering = profile
            .probed_rungs
            .iter()
            .filter(|r| u64::from(r.width) * u64::from(r.height) >= area)
            .min_by_key(|r| u64::from(r.width) * u64::from(r.height))
            .or_else(|| {
                profile
                    .probed_rungs
                    .iter()
                    .max_by_key(|r| u64::from(r.width) * u64::from(r.height))
            });
        if let Some(r) = covering {
            profile.max_fps = if r.t_busy_ms <= ADMIT_60FPS_MS { 60 } else { 30 };
        }
    }
    profile.tier = if profile.max_pixels >= 3840 * 2160 {
        SwEncodeTier::S
    } else if profile.max_pixels >= 2560 * 1440 {
        if profile.max_fps >= 60 {
            SwEncodeTier::A
        } else {
            SwEncodeTier::B
        }
    } else if profile.max_pixels >= 1920 * 1080 {
        SwEncodeTier::C
    } else {
        SwEncodeTier::D
    };
    let peak_mpix_per_sec =
        (u64::from(profile.max_pixels) * u64::from(profile.max_fps.max(1))) as f64 / 1_000_000.0;
    let alt_1080_mpix = if profile.max_pixels >= 1920 * 1080 {
        (1920.0 * 1080.0 * f64::from(profile.fps_for(1920, 1080, 0))) / 1_000_000.0
    } else {
        0.0
    };
    profile.host_mpix_per_sec = (peak_mpix_per_sec.max(alt_1080_mpix) * 1.25)
        .ceil()
        .max(36.0) as u32;
    profile.max_bitrate_bps = bitrate_cap_for_pixels(profile.max_pixels, profile.max_fps);
    profile.probed = true;
    profile.override_applied = Some(ov.raw);
    profile
}

fn bitrate_cap_for_pixels(max_pixels: u32, max_fps: u32) -> u32 {
    if max_pixels >= 3840 * 2160 {
        35_000_000
    } else if max_pixels >= 2560 * 1440 {
        if max_fps >= 60 {
            28_000_000
        } else {
            20_000_000
        }
    } else if max_pixels >= 1920 * 1080 {
        if max_fps >= 60 {
            16_000_000
        } else {
            12_000_000
        }
    } else {
        6_000_000
    }
}

/// Generates a deterministic, realistic desktop-like BGRA test frame (high-contrast text/grid
/// bands, thin 1 px borders, and smooth gradient panels) so software encoders exercise real
/// transform/quantization/motion-estimation work instead of flat-gray skip blocks.
///
/// `shift_x` translates an active ~25% foreground window/editor viewport horizontally to
/// simulate typical desktop interaction (scrolling/typing/dragging a window) without
/// triggering pathological full-screen hash-search stalls in screen-content encoders.
pub fn make_procedural_bgra(width: u32, height: u32, shift_x: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w * h * 4];
    let shift = shift_x as usize;

    // Active moving foreground region (~50% width x 50% height = ~25% of frame area).
    let win_y0 = h / 4;
    let win_y1 = (h * 3) / 4;
    let win_x0 = (w / 4 + shift).min(w);
    let win_x1 = ((w * 3) / 4 + shift).min(w);

    for y in 0..h {
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        let in_win_y = y >= win_y0 && y < win_y1;
        let is_grid_y = y % 48 == 0;
        let in_bg_panel_y = y >= h / 8 && y < (h * 7) / 8;
        for x in 0..w {
            let p = x * 4;
            let in_win = in_win_y && x >= win_x0 && x < win_x1;
            let (b, g, r) = if in_win {
                let is_win_border =
                    y == win_y0 || y + 1 == win_y1 || x == win_x0 || x + 1 == win_x1;
                if is_win_border {
                    (140u8, 152u8, 168u8)
                } else {
                    let lx = x.wrapping_sub(win_x0);
                    let ly = y.wrapping_sub(win_y0);
                    let char_row = ly % 18;
                    let char_col = lx % 10;
                    let line_hash = ((ly / 18).wrapping_mul(31) ^ (lx / 10).wrapping_mul(17)) & 7;
                    if (3..=12).contains(&char_row)
                        && (1..=7).contains(&char_col)
                        && ((char_row ^ char_col ^ line_hash) & 3) != 0
                    {
                        match line_hash & 3 {
                            0 => (230, 232, 236),
                            1 => (240, 196, 120),
                            2 => (140, 212, 168),
                            _ => (150, 186, 245),
                        }
                    } else {
                        (30, 32, 38)
                    }
                }
            } else if is_grid_y || x % 128 == 0 {
                (76u8, 82u8, 92u8)
            } else if in_bg_panel_y && x >= w / 10 && x < (w * 9) / 10 {
                // Static background IDE/text content (exercises full-frame IDR complexity).
                let char_row = y % 18;
                let char_col = x % 10;
                let line_hash = ((y / 18).wrapping_mul(29) ^ (x / 10).wrapping_mul(13)) & 7;
                if (3..=11).contains(&char_row)
                    && (1..=6).contains(&char_col)
                    && ((char_row ^ char_col ^ line_hash) & 3) != 0
                {
                    (192, 198, 206)
                } else {
                    (24, 25, 30)
                }
            } else {
                let gx = ((x * 160) / w.max(1)) as u8;
                let gy = ((y * 140) / h.max(1)) as u8;
                (
                    40u8.saturating_add(gx),
                    34u8.saturating_add(gy / 2),
                    30u8.saturating_add(gy),
                )
            };
            row[p] = b;
            row[p + 1] = g;
            row[p + 2] = r;
            row[p + 3] = 255;
        }
    }
    buf
}

/// Classifies measured bottom-up rung samples into a [`SwEncodeProfile`].
pub fn classify_rungs(samples: Vec<RungSample>, cores: usize) -> SwEncodeProfile {
    let find = |w: u32, h: u32| -> Option<f64> {
        samples
            .iter()
            .find(|s| s.width == w && s.height == h)
            .map(|s| s.t_busy_ms)
    };
    let t_2160 = find(3840, 2160);
    let t_1440 = find(2560, 1440);
    let t_1080 = find(1920, 1080);

    // Host budgets include a 1.25x margin over `max(area * fps)` across all admitted
    // operating points (e.g. Tier B covers both 1440p@30 = 110.6 MPix/s and 1080p@60 = 124.4 MPix/s)
    // so EncodeBudget never throttles a single stream at a tier it just admitted.
    let (tier, max_pixels, max_edge, max_fps, host_mpix_per_sec) =
        if cores >= 8
            && t_2160.is_some_and(|t| t <= ADMIT_30FPS_MS)
            && t_1440.is_some_and(|t| t <= ADMIT_60FPS_MS)
        {
            (SwEncodeTier::S, 3840 * 2160, 4096, 60, 315)
        } else if t_1440.is_some_and(|t| t <= ADMIT_60FPS_MS) {
            (SwEncodeTier::A, 2560 * 1440, 4096, 60, 280)
        } else if t_1440.is_some_and(|t| t <= ADMIT_30FPS_MS) {
            let b_budget = if t_1080.is_some_and(|t| t <= ADMIT_60FPS_MS) {
                156
            } else {
                140
            };
            (SwEncodeTier::B, 2560 * 1440, 4096, 30, b_budget)
        } else if t_1080.is_some_and(|t| t <= ADMIT_60FPS_MS) {
            (SwEncodeTier::C, 1920 * 1080, 2560, 60, 156)
        } else if t_1080.is_some_and(|t| t <= ADMIT_30FPS_MS) {
            (SwEncodeTier::C, 1920 * 1080, 2560, 30, 78)
        } else {
            (SwEncodeTier::D, 1280 * 720, 1920, 30, 36)
        };

    SwEncodeProfile {
        tier,
        max_pixels,
        max_edge,
        max_fps,
        host_mpix_per_sec,
        max_bitrate_bps: bitrate_cap_for_pixels(max_pixels, max_fps),
        probed: true,
        probed_rungs: samples,
        override_applied: None,
        override_fps: None,
    }
}

/// Runs the bottom-up software-encoder micro-benchmark.
///
/// `bench_rung(w, h, frame_a, frame_b)` must benchmark **end-to-end CPU cost** through the
/// platform's real pixel-conversion + encode entry point (1 warmup IDR + 2 timed P-frames
/// alternating `frame_b`/`frame_a` + 1 timed IDR) and return `None` if initialization or
/// encoding fails at `(w, h)`.
///
/// Stops at the first rung that fails or exceeds [`ADMIT_30FPS_MS`] so weak CPUs finish
/// quickly without choking on a 4K IDR.
pub fn run_bottom_up_probe<F>(mut bench_rung: F) -> SwEncodeProfile
where
    F: FnMut(u32, u32, &[u8], &[u8]) -> Option<RungTiming>,
{
    let ov = active_override();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    // If an explicit override was requested, skip expensive rungs beyond the override.
    let mut samples = Vec::with_capacity(PROBE_RUNGS.len());
    for &(w, h) in &PROBE_RUNGS {
        if let Some(ref o) = ov
            && w * h > o.max_pixels
        {
            break;
        }
        let frame_a = make_procedural_bgra(w, h, 0);
        let frame_b = make_procedural_bgra(w, h, 24);
        let Some(timing) = bench_rung(w, h, &frame_a, &frame_b) else {
            break;
        };
        let t_busy = timing.t_busy_ms();
        samples.push(RungSample {
            width: w,
            height: h,
            idr_ms: timing.idr_ms,
            median_p_ms: timing.median_p_ms,
            t_busy_ms: t_busy,
        });
        if t_busy > ADMIT_30FPS_MS {
            break;
        }
        // Only probe 4K when the CPU has enough cores and headroom at 1440p for Tier S.
        if (w, h) == (2560, 1440) && (cores < 8 || t_busy > ADMIT_60FPS_MS) {
            break;
        }
    }
    let profile = classify_rungs(samples, cores);
    apply_override(profile, ov)
}

/// Coordinates async startup probing, lazy HW->SW fallback probing, and at-most-once
/// bounded re-probing (in case a startup CPU spike caused an abnormally low initial tier).
pub struct SwProbeCoordinator {
    state: Arc<(Mutex<ProbeState>, Condvar)>,
    reprobed: AtomicBool,
}

struct ProbeState {
    started: bool,
    ready: bool,
    profile: SwEncodeProfile,
}

impl Default for SwProbeCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl SwProbeCoordinator {
    pub fn new() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(ProbeState {
                    started: false,
                    ready: false,
                    profile: apply_override(SwEncodeProfile::conservative_default(), active_override()),
                }),
                Condvar::new(),
            )),
            reprobed: AtomicBool::new(false),
        }
    }

    /// Starts the probe on a background thread (idempotent). Returns immediately.
    pub fn start_async<F>(&self, probe_fn: F)
    where
        F: FnOnce() -> SwEncodeProfile + Send + 'static,
    {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.started {
            return;
        }
        st.started = true;
        drop(st);

        let shared = Arc::clone(&self.state);
        let _ = std::thread::Builder::new()
            .name("sw-enc-probe".into())
            .spawn(move || {
                let profile = probe_fn();
                let (lock, cv) = &*shared;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.profile = profile;
                st.ready = true;
                cv.notify_all();
            });
    }

    /// Returns the latest profile immediately (conservative default if async probe is still running).
    pub fn current(&self) -> SwEncodeProfile {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.profile.clone()
    }

    /// Ensures the probe has been started and waits up to `timeout` for completion;
    /// falls back to the conservative default if still running.
    pub fn wait_or_default<F>(&self, timeout: Duration, probe_fn: F) -> SwEncodeProfile
    where
        F: FnOnce() -> SwEncodeProfile + Send + 'static,
    {
        self.start_async(probe_fn);
        let (lock, cv) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.ready {
            return st.profile.clone();
        }
        let (st, _) = cv
            .wait_timeout_while(st, timeout, |s| !s.ready)
            .unwrap_or_else(|e| e.into_inner());
        st.profile.clone()
    }

    /// Runs synchronously if not yet ready (used by `doctor` and lazy HW->SW fallback).
    pub fn get_or_probe_sync<F>(&self, probe_fn: F) -> SwEncodeProfile
    where
        F: FnOnce() -> SwEncodeProfile + Send + 'static,
    {
        self.wait_or_default(Duration::from_secs(10), probe_fn)
    }

    /// Bounded at-most-once re-probe if the initial startup probe landed in Tier C/D
    /// (e.g., due to boot CPU contention) and sustained idle headroom is observed later.
    pub fn maybe_reprobe_async<F>(&self, probe_fn: F) -> bool
    where
        F: FnOnce() -> SwEncodeProfile + Send + 'static,
    {
        let current = self.current();
        if !current.probed
            || current.override_applied.is_some()
            || current.tier > SwEncodeTier::C
        {
            return false;
        }
        if self.reprobed.swap(true, Relaxed) {
            return false;
        }
        let shared = Arc::clone(&self.state);
        let _ = std::thread::Builder::new()
            .name("sw-enc-reprobe".into())
            .spawn(move || {
                let fresh = probe_fn();
                let (lock, cv) = &*shared;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if fresh.tier > st.profile.tier {
                    st.profile = fresh;
                }
                st.ready = true;
                cv.notify_all();
            });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procedural_bgra_has_nonzero_contrast_and_motion_delta() {
        let a = make_procedural_bgra(160, 120, 0);
        let b = make_procedural_bgra(160, 120, 24);
        assert_eq!(a.len(), 160 * 120 * 4);
        assert_ne!(a, b, "shifted frame must differ for realistic P-frame motion");
        let min_luma = a.as_chunks::<4>().0.iter().map(|p| p[1]).min().unwrap();
        let max_luma = a.as_chunks::<4>().0.iter().map(|p| p[1]).max().unwrap();
        assert!(max_luma - min_luma > 100, "expected high-contrast desktop detail");
    }

    #[test]
    fn bottom_up_probe_stops_on_first_overbudget_rung() {
        let mut called = Vec::new();
        let profile = run_bottom_up_probe(|w, h, _, _| {
            called.push((w, h));
            match (w, h) {
                (1280, 720) => Some(RungTiming { idr_ms: 10.0, median_p_ms: 4.0 }),
                (1920, 1080) => Some(RungTiming { idr_ms: 55.0, median_p_ms: 21.0 }), // > 18ms -> stop
                _ => panic!("must not probe higher rungs after exceeding 18 ms"),
            }
        });
        assert_eq!(called, vec![(1280, 720), (1920, 1080)]);
        assert_eq!(profile.tier, SwEncodeTier::D);
        assert_eq!(profile.max_pixels, 1280 * 720);
        assert_eq!(profile.max_fps, 30);
    }

    #[test]
    fn classify_tiers_honors_admission_thresholds_and_core_count() {
        let fast_all = vec![
            RungSample { width: 1280, height: 720, idr_ms: 4.0, median_p_ms: 2.0, t_busy_ms: 2.0 },
            RungSample { width: 1920, height: 1080, idr_ms: 8.0, median_p_ms: 4.0, t_busy_ms: 4.0 },
            RungSample { width: 2560, height: 1440, idr_ms: 15.0, median_p_ms: 7.5, t_busy_ms: 7.5 },
            RungSample { width: 3840, height: 2160, idr_ms: 35.0, median_p_ms: 14.0, t_busy_ms: 14.0 },
        ];
        // >= 8 cores -> Tier S (4K@30 / 1440p@60)
        let s = classify_rungs(fast_all.clone(), 16);
        assert_eq!(s.tier, SwEncodeTier::S);
        assert_eq!(s.max_pixels, 3840 * 2160);
        assert_eq!(s.max_fps, 60);

        // < 8 cores -> capped at Tier A (1440p@60)
        let a = classify_rungs(fast_all, 4);
        assert_eq!(a.tier, SwEncodeTier::A);
        assert_eq!(a.max_pixels, 2560 * 1440);
        assert_eq!(a.max_fps, 60);

        // 1440p at 14 ms -> Tier B (1440p@30)
        let b = classify_rungs(
            vec![
                RungSample { width: 1280, height: 720, idr_ms: 8.0, median_p_ms: 4.0, t_busy_ms: 4.0 },
                RungSample { width: 1920, height: 1080, idr_ms: 16.0, median_p_ms: 8.0, t_busy_ms: 8.0 },
                RungSample { width: 2560, height: 1440, idr_ms: 32.0, median_p_ms: 14.0, t_busy_ms: 14.0 },
            ],
            8,
        );
        assert_eq!(b.tier, SwEncodeTier::B);
        assert_eq!(b.max_pixels, 2560 * 1440);
        assert_eq!(b.max_fps, 30);
        // Per-resolution FPS: Tier B with 1080p <= 9 ms admits 60 fps at <= 1080p and 30 fps at 1440p.
        assert_eq!(b.fps_for(1920, 1080, 0), 60);
        assert_eq!(b.fps_for(1280, 720, 0), 60);
        assert_eq!(b.fps_for(2560, 1440, 0), 30);
        assert_eq!(b.caps_max_fps(), 60);
        assert!(b.host_mpix_per_sec >= 156);
        // Degraded streams stay locked <= 30 fps so stepping down to 1080p never re-overloads at 60 fps.
        assert_eq!(b.fps_for(1920, 1080, 1), 30);

        // Explicit `@FPS` override caps globally; resolution-only override preserves probed FPS.
        let b_res_ov = apply_override(b.clone(), Some(parse_sw_res_override("1440p").unwrap()));
        assert_eq!(b_res_ov.tier, SwEncodeTier::B);
        assert_eq!(b_res_ov.fps_for(2560, 1440, 0), 30);
        assert_eq!(b_res_ov.fps_for(1920, 1080, 0), 60);
        let b_fps_ov = apply_override(b, Some(parse_sw_res_override("1440p@30").unwrap()));
        assert_eq!(b_fps_ov.fps_for(1920, 1080, 0), 30);
        assert_eq!(b_fps_ov.caps_max_fps(), 30);

        // 1080p <= 9 ms, 1440p > 18 ms -> Tier C 1080p@60
        let c60 = classify_rungs(
            vec![
                RungSample { width: 1280, height: 720, idr_ms: 8.0, median_p_ms: 4.0, t_busy_ms: 4.0 },
                RungSample { width: 1920, height: 1080, idr_ms: 18.0, median_p_ms: 8.5, t_busy_ms: 8.5 },
                RungSample { width: 2560, height: 1440, idr_ms: 55.0, median_p_ms: 21.0, t_busy_ms: 22.0 },
            ],
            8,
        );
        assert_eq!(c60.tier, SwEncodeTier::C);
        assert_eq!(c60.max_pixels, 1920 * 1080);
        assert_eq!(c60.max_fps, 60);
    }

    #[test]
    fn parse_override_variants() {
        let o1 = parse_sw_res_override("1440p").unwrap();
        assert_eq!((o1.max_pixels, o1.max_edge, o1.max_fps), (2560 * 1440, 2560, None));

        let o2 = parse_sw_res_override("2560x1440@30").unwrap();
        assert_eq!((o2.max_pixels, o2.max_edge, o2.max_fps), (2560 * 1440, 2560, Some(30)));

        let o3 = parse_sw_res_override("4k@60").unwrap();
        assert_eq!((o3.max_pixels, o3.max_edge, o3.max_fps), (3840 * 2160, 3840, Some(60)));

        assert!(parse_sw_res_override("not-a-res").is_err());
        assert!(parse_sw_res_override("1920x1080@0").is_err());
        assert!(parse_sw_res_override("100x100").is_err());
    }

    #[test]
    fn coordinator_async_wait_and_bounded_reprobe() {
        let coord = SwProbeCoordinator::new();
        assert!(!coord.current().probed);

        let p = coord.wait_or_default(Duration::from_secs(2), || {
            classify_rungs(
                vec![
                    RungSample { width: 1280, height: 720, idr_ms: 10.0, median_p_ms: 5.0, t_busy_ms: 5.0 },
                    RungSample { width: 1920, height: 1080, idr_ms: 25.0, median_p_ms: 14.0, t_busy_ms: 14.0 },
                ],
                4,
            )
        });
        assert!(p.probed);
        assert_eq!(p.tier, SwEncodeTier::C);

        // First re-probe allowed when Tier <= C; second call is rejected (bounded).
        assert!(coord.maybe_reprobe_async(|| {
            classify_rungs(
                vec![
                    RungSample { width: 1280, height: 720, idr_ms: 6.0, median_p_ms: 3.0, t_busy_ms: 3.0 },
                    RungSample { width: 1920, height: 1080, idr_ms: 12.0, median_p_ms: 6.0, t_busy_ms: 6.0 },
                    RungSample { width: 2560, height: 1440, idr_ms: 25.0, median_p_ms: 12.0, t_busy_ms: 12.0 },
                ],
                8,
            )
        }));
        assert!(!coord.maybe_reprobe_async(SwEncodeProfile::conservative_default));
    }
}
