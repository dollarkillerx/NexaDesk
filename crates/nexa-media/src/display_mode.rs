//! Virtual-display identification, mode selection, multi-display reflow, and
//! crash-safe restore journal (Phase 3).
//!
//! Pure platform-independent logic lives here so every invariant (VDD allowlist,
//! HiDPI logical-1:1 calculation, 5% anti-thrash threshold, multi-monitor reflow
//! touched-display set, and atomic restore journal persistence) is exhaustively
//! unit-tested on all platforms.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use serde::{Deserialize, Serialize};

/// Host operator policy controlling which displays may have their OS mode mutated
/// when a viewer enables "Match window resolution".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayResizePolicy {
    /// Never mutate any OS display resolution or scale.
    Never,
    /// Only mutate displays positively identified as allowlisted virtual displays
    /// (e.g. MttVDD / Parsec VDD / Sunshine VDD / Linux Mutter `MetaVirtualMonitor`)
    /// or explicitly opted in via `--resizable-display`.
    #[default]
    Virtual,
    /// Allow resizing any attached display when the session has `input` permission
    /// and exclusive viewer ownership.
    All,
}

impl DisplayResizePolicy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" | "off" | "none" => Ok(Self::Never),
            "virtual" | "vdd" => Ok(Self::Virtual),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid --allow-display-resize value '{other}' (expected virtual, all, or never)"
            )),
        }
    }
}

/// A candidate display mode reported by the OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayModeSpec {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// Geometry of an active display on the virtual desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayRect {
    pub uid: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Snapshot of a display's original pre-session OS mode, persisted atomically to
/// `display-restore.json` before the first mutation so crashes/kill-9 can replay it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRestoreEntry {
    pub display_uid: u64,
    pub device_name: String,
    #[serde(default)]
    pub monitor_path: String,
    #[serde(default)]
    pub adapter_path: String,
    pub adapter_luid_hi: i32,
    pub adapter_luid_lo: u32,
    pub target_id: u32,
    /// True when `target_id` was populated from a live CCD query (distinguishes valid
    /// `target_id == 0` from legacy/unpopulated entries).
    #[serde(default)]
    pub has_target_id: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub dpi_scale_x100: u32,
}

impl DisplayRestoreEntry {
    /// True when two entries identify the same physical/virtual monitor via stable CCD
    /// identity (falling back to `display_uid` only when neither carries CCD metadata).
    pub fn same_monitor(&self, other: &Self) -> bool {
        if !self.monitor_path.is_empty() && !other.monitor_path.is_empty() {
            if !self.monitor_path.eq_ignore_ascii_case(&other.monitor_path) {
                return false;
            }
            if !self.adapter_path.is_empty() && !other.adapter_path.is_empty() {
                return self.adapter_path.eq_ignore_ascii_case(&other.adapter_path);
            }
            return true;
        }
        let self_has_luid = (self.adapter_luid_hi != 0 || self.adapter_luid_lo != 0)
            && (self.has_target_id || self.target_id != 0);
        let other_has_luid = (other.adapter_luid_hi != 0 || other.adapter_luid_lo != 0)
            && (other.has_target_id || other.target_id != 0);
        if self_has_luid && other_has_luid {
            return self.adapter_luid_hi == other.adapter_luid_hi
                && self.adapter_luid_lo == other.adapter_luid_lo
                && self.target_id == other.target_id;
        }
        if !self.monitor_path.is_empty() || !other.monitor_path.is_empty() {
            return false;
        }
        self.display_uid == other.display_uid
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct JournalFile {
    version: u32,
    entries: Vec<DisplayRestoreEntry>,
}

/// Crash-safe atomic JSON journal for restoring mutated displays back to their
/// pre-session mode on disconnect, clean shutdown, or next startup after a crash.
#[derive(Clone, Debug)]
pub struct DisplayRestoreJournal {
    path: PathBuf,
}

impl DisplayRestoreJournal {
    pub const FILENAME: &'static str = "display-restore.json";

    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(Self::FILENAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads saved entries, returning `Ok(vec![])` only when the journal file does not
    /// exist and propagating I/O or JSON parse errors so corrupt recovery data is never
    /// silently overwritten.
    pub fn load_checked(&self) -> std::io::Result<Vec<DisplayRestoreEntry>> {
        let bytes = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        serde_json::from_slice::<JournalFile>(&bytes)
            .map(|j| j.entries)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    pub fn load(&self) -> Vec<DisplayRestoreEntry> {
        self.load_checked().unwrap_or_default()
    }

    /// Records the original snapshot for each display if not already recorded.
    /// Existing entries for the same monitor identity are preserved so repeated resizes
    /// during a session always restore back to the pre-session original mode, while a
    /// distinct replacement monitor reusing a GDI name still gets its own entry.
    pub fn record_originals(&self, originals: &[DisplayRestoreEntry]) -> std::io::Result<()> {
        if originals.is_empty() {
            return Ok(());
        }
        let mut entries = self.load_checked()?;
        let mut changed = false;
        for entry in originals {
            if !entries.iter().any(|e| e.same_monitor(entry)) {
                entries.push(entry.clone());
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        self.write_atomic(&entries)
    }

    /// Removes restored entries matching any of `restored_entries` (by stable monitor
    /// identity) and deletes the file once empty.
    pub fn remove_entries(&self, restored: &[DisplayRestoreEntry]) -> std::io::Result<()> {
        if restored.is_empty() {
            return Ok(());
        }
        let entries: Vec<_> = self
            .load_checked()?
            .into_iter()
            .filter(|e| !restored.iter().any(|r| e.same_monitor(r)))
            .collect();
        if entries.is_empty() {
            self.clear()
        } else {
            self.write_atomic(&entries)
        }
    }

    /// Removes restored entries (by `display_uid`) and deletes the file once empty.
    pub fn remove_uids(&self, restored_uids: &[u64]) -> std::io::Result<()> {
        if restored_uids.is_empty() {
            return Ok(());
        }
        let set: HashSet<u64> = restored_uids.iter().copied().collect();
        let entries: Vec<_> = self
            .load_checked()?
            .into_iter()
            .filter(|e| !set.contains(&e.display_uid))
            .collect();
        if entries.is_empty() {
            self.clear()
        } else {
            self.write_atomic(&entries)
        }
    }

    pub fn clear(&self) -> std::io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn write_atomic(&self, entries: &[DisplayRestoreEntry]) -> std::io::Result<()> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_vec_pretty(&JournalFile {
            version: 1,
            entries: entries.to_vec(),
        })
        .map_err(std::io::Error::other)?;
        let pid = std::process::id();
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        // Only remove a temp path that this call actually created; retry collisions
        // without touching any pre-existing file at that name.
        let (tmp, mut file) = {
            let mut created = None;
            for _ in 0..32 {
                let seq = TMP_SEQ.fetch_add(1, Relaxed);
                let tmp_name = format!("display-restore.{pid}.{seq}.tmp");
                let candidate = self
                    .path
                    .parent()
                    .map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));
                match opts.open(&candidate) {
                    Ok(f) => {
                        created = Some((candidate, f));
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            created.ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "failed to allocate unique temp file for display-restore journal",
                )
            })?
        };
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}

/// Explicit hardware/driver/PnP allowlist for virtual displays on Windows (Plan H5).
///
/// Deliberately does **not** trust `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED`
/// because DisplayLink USB physical monitors report `INDIRECT_WIRED`, while MttVDD
/// often reports `HDMI`. Unknown devices conservatively return `false`.
pub fn is_known_virtual_display(
    adapter_path: &str,
    monitor_path: &str,
    friendly_name: &str,
) -> bool {
    let adapter = adapter_path.to_ascii_lowercase();
    let monitor = monitor_path.to_ascii_lowercase();
    let name = friendly_name.to_ascii_lowercase();

    // Physical USB/DisplayLink monitors must never be misclassified as virtual displays.
    if adapter.contains("displaylink")
        || monitor.contains("displaylink")
        || name.contains("displaylink")
        || adapter.contains("vid_17e9")
        || monitor.contains("vid_17e9")
    {
        return false;
    }

    const ALLOWLIST: &[&str] = &[
        "mtt1337",
        "mttvdd",
        "vdd by mtt",
        "virtual display driver",
        "virtualdisplaydriver",
        "parsecvda",
        "parsec virtual",
        "sudovda",
        "sunshine",
        "iddsampledriver",
        "indirectdisplay",
        "amyuni",
    ];
    for token in ALLOWLIST {
        if adapter.contains(token) || monitor.contains(token) || name.contains(token) {
            return true;
        }
    }

    // Windows root-enumerated Indirect Display Drivers (`ROOT\DISPLAY\...` or
    // `\\?\ROOT#DISPLAY#...`) are virtual displays; PCI/USB/ACPI adapters are excluded.
    (adapter.contains("root#display") || adapter.contains(r"root\display"))
        && !adapter.contains("pci#")
        && !adapter.contains("usb#")
}

/// Computes the target OS display pixel dimensions from a viewer's window size and
/// display scale factor (`scale_x100`, e.g. `200` for 2× Retina), clamped to encoder
/// edge limits `(max_w, max_h)` and optional pixel-area ceiling `max_pixels` (`0` = uncapped).
///
/// When `allow_dpi_sync == false` (Windows default) and `scale_x100 > 100`, targets
/// logical 1:1 dimensions (`window / scale`) before applying encoder caps so a 2× Retina
/// viewer displays crisp integer-scaled fonts without mutating Windows registry DPI settings.
pub fn compute_target_pixels(
    window_w: u32,
    window_h: u32,
    scale_x100: u32,
    allow_dpi_sync: bool,
    max_w: u32,
    max_h: u32,
    max_pixels: u64,
) -> (u32, u32) {
    let eff_scale = if !allow_dpi_sync && scale_x100 > 100 {
        scale_x100
    } else {
        100
    };
    let mut w = (u64::from(window_w) * 100 / u64::from(eff_scale)) as u32;
    let mut h = (u64::from(window_h) * 100 / u64::from(eff_scale)) as u32;
    w = w.max(640);
    h = h.max(480);

    // Clamp to encoder edge maximums while preserving aspect ratio.
    let cap_w = max_w.max(640);
    let cap_h = max_h.max(480);
    if w > cap_w || h > cap_h {
        let sx = f64::from(cap_w) / f64::from(w);
        let sy = f64::from(cap_h) / f64::from(h);
        let s = sx.min(sy);
        w = ((f64::from(w) * s).floor() as u32).max(640);
        h = ((f64::from(h) * s).floor() as u32).max(480);
    }
    // Clamp to optional pixel-area ceiling (e.g. software encoder tier cap) while
    // preserving aspect ratio so the host never renders a larger desktop only to downscale it.
    let area = u64::from(w) * u64::from(h);
    if max_pixels > 0 && area > max_pixels {
        let s = (max_pixels as f64 / area as f64).sqrt();
        w = ((f64::from(w) * s).floor() as u32).clamp(640, cap_w);
        h = ((f64::from(h) * s).floor() as u32).clamp(480, cap_h);
        // If enforcing a minimum edge pushed area back over `max_pixels` (e.g. tall
        // portrait 640x1920 under Tier D), shrink the other axis within the remaining budget.
        if u64::from(w) * u64::from(h) > max_pixels {
            if w <= 640 {
                h = ((max_pixels / u64::from(w)) as u32).clamp(480, cap_h);
            } else if h <= 480 {
                w = ((max_pixels / u64::from(h)) as u32).clamp(640, cap_w);
            } else {
                h = ((max_pixels / u64::from(w)) as u32).clamp(480, cap_h);
            }
        }
    }
    // Round down to even pixels for YUV 4:2:0 encoders.
    (w & !1, h & !1)
}

/// Anti-thrash guard: returns `true` only when the requested size differs from the
/// current OS display dimensions by at least 5% in width or height.
pub fn is_significant_resize(cur_w: u32, cur_h: u32, target_w: u32, target_h: u32) -> bool {
    if cur_w == 0 || cur_h == 0 || target_w == 0 || target_h == 0 {
        return false;
    }
    let dw = cur_w.abs_diff(target_w) as f64 / f64::from(cur_w);
    let dh = cur_h.abs_diff(target_h) as f64 / f64::from(cur_h);
    dw >= 0.05 || dh >= 0.05
}

/// Chooses the best OS-supported mode within encoder edge caps `(max_w, max_h)` and
/// optional pixel-area ceiling `max_pixels` (`0` = uncapped) for `(target_w, target_h)`:
/// 1. Exact `(target_w, target_h)` match (preferring `>= 60 Hz`, then highest Hz).
/// 2. Closest aspect ratio, then closest total pixel dimensions, preferring `>= 60 Hz`.
pub fn choose_best_mode(
    available: &[DisplayModeSpec],
    target_w: u32,
    target_h: u32,
    max_w: u32,
    max_h: u32,
    max_pixels: u64,
) -> Option<DisplayModeSpec> {
    let valid: Vec<DisplayModeSpec> = available
        .iter()
        .copied()
        .filter(|m| {
            m.width >= 640
                && m.height >= 480
                && m.width <= max_w
                && m.height <= max_h
                && (max_pixels == 0 || u64::from(m.width) * u64::from(m.height) <= max_pixels)
        })
        .collect();
    if valid.is_empty() {
        return None;
    }

    // Exact dimension match first.
    let exact: Vec<DisplayModeSpec> = valid
        .iter()
        .copied()
        .filter(|m| m.width == target_w && m.height == target_h)
        .collect();
    if !exact.is_empty() {
        return exact
            .into_iter()
            .max_by_key(|m| (m.refresh_hz >= 60, m.refresh_hz));
    }

    let target_aspect = f64::from(target_w) / f64::from(target_h.max(1));
    let target_area = f64::from(target_w) * f64::from(target_h);

    valid.into_iter().min_by(|a, b| {
        let score = |m: DisplayModeSpec| {
            let aspect = f64::from(m.width) / f64::from(m.height.max(1));
            let aspect_err = (aspect - target_aspect).abs();
            let area_err = (f64::from(m.width) * f64::from(m.height) - target_area).abs()
                / target_area.max(1.0);
            let dim_err = (f64::from(m.width) - f64::from(target_w)).abs()
                / f64::from(target_w.max(1))
                + (f64::from(m.height) - f64::from(target_h)).abs() / f64::from(target_h.max(1));
            // Penalize < 60 Hz slightly so 60 Hz wins ties.
            let hz_penalty = if m.refresh_hz >= 60 { 0.0 } else { 0.15 };
            // Primary: aspect ratio closeness, secondary: dimension/area closeness.
            aspect_err * 4.0 + dim_err + area_err * 0.5 + hz_penalty
        };
        score(*a)
            .partial_cmp(&score(*b))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    })
}

/// Computes non-overlapping virtual-desktop positions after resizing `target_uid` to
/// `(new_w, new_h)`. Returns `(updated_rects, touched_uids)` where `touched_uids`
/// contains `target_uid` plus every neighboring display whose `(x, y)` moved — allowing
/// the host to enforce permissions, `resizable`, and exclusive-viewer gates on **all**
/// affected displays before committing atomically.
pub fn reflow_display_rects(
    rects: &[DisplayRect],
    target_uid: u64,
    new_w: u32,
    new_h: u32,
) -> (Vec<DisplayRect>, Vec<u64>) {
    let Some(idx) = rects.iter().position(|r| r.uid == target_uid) else {
        return (rects.to_vec(), Vec::new());
    };
    let old = rects[idx];
    let dx = new_w as i32 - old.width as i32;
    let dy = new_h as i32 - old.height as i32;

    let mut out = rects.to_vec();
    out[idx].width = new_w;
    out[idx].height = new_h;
    let mut touched = vec![target_uid];

    if dx == 0 && dy == 0 {
        return (out, touched);
    }

    let old_right = old.x + old.width as i32;
    let old_bottom = old.y + old.height as i32;

    for (i, r) in out.iter_mut().enumerate() {
        if i == idx {
            continue;
        }
        let mut moved = false;
        // Horizontally to the right of the resized display (adjacent or further right).
        let y_overlap = r.y < old_bottom && (r.y + r.height as i32) > old.y;
        if dx != 0 && r.x >= old_right && y_overlap {
            r.x += dx;
            moved = true;
        }
        // Vertically below the resized display.
        let x_overlap = r.x < old_right && (r.x + r.width as i32) > old.x;
        if dy != 0 && r.y >= old_bottom && x_overlap {
            r.y += dy;
            moved = true;
        }
        if moved {
            touched.push(r.uid);
        }
    }

    (out, touched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_identifies_known_vdds_and_rejects_displaylink_and_physical() {
        // Real falcon-win11 MttVDD values:
        assert!(is_known_virtual_display(
            r"\\?\ROOT#DISPLAY#0000#{1ca05180-a699-450a-9a0c-de4fbe3ddd89}",
            r"\\?\DISPLAY#MTT1337#1&28a6823a&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}",
            "Generic Monitor (VDD by MTT)",
        ));
        assert!(is_known_virtual_display(
            r"ROOT\DISPLAY\0000",
            "",
            "Virtual Display Driver",
        ));
        assert!(is_known_virtual_display("", "", "Parsec Virtual Display"));
        assert!(is_known_virtual_display(
            "",
            r"DISPLAY\SUDOVDA\1",
            "Generic Monitor"
        ));

        // Physical & DisplayLink USB must NEVER be classified as virtual!
        assert!(!is_known_virtual_display(
            r"\\?\USB#VID_17E9&PID_6006#...",
            r"\\?\DISPLAY#DEL42AA#...",
            "DisplayLink USB Monitor",
        ));
        assert!(!is_known_virtual_display(
            r"PCI\VEN_1AF4&DEV_1050",
            r"DISPLAY\RHT1234\4&1B0E5CB1&0&UID0",
            "Integrated Monitor (QEMU Monitor)",
        ));
        assert!(!is_known_virtual_display(
            r"PCI\VEN_10DE&DEV_2684",
            r"DISPLAY\DEL42AA\5&1234",
            "DELL P2425D",
        ));
    }

    #[test]
    fn target_pixels_respect_hidpi_logical_default_and_encoder_caps() {
        // Retina 2560x1664 @ 2x with allow_dpi_sync=false -> logical 1:1 (1280x832),
        // even under a Tier C 1080p area cap (logical 1280x832 is already well within 1080p).
        assert_eq!(
            compute_target_pixels(2560, 1664, 200, false, 2560, 2560, 1920 * 1080),
            (1280, 832)
        );
        // DELL P2425D 2560x1440 @ 1x -> full 2560x1440 when uncapped (0) or Tier B.
        assert_eq!(
            compute_target_pixels(2560, 1440, 100, false, 2560, 1440, 0),
            (2560, 1440)
        );
        // Linux 2560x1440 on Tier C (edge 2560, area 1920x1080) -> clamped cleanly to 1920x1080.
        assert_eq!(
            compute_target_pixels(2560, 1440, 100, true, 2560, 2560, 1920 * 1080),
            (1920, 1080)
        );
        // 4K window on Tier B (2560x1440 max) -> aspect-preserved clamp to 2560x1440.
        assert_eq!(
            compute_target_pixels(3840, 2160, 100, false, 2560, 1440, 0),
            (2560, 1440)
        );
        // Retina 2560x1664 @ 2x with allow_dpi_sync=true on Tier B -> clamped to 2214x1440.
        let (w, h) = compute_target_pixels(2560, 1664, 200, true, 2560, 1440, 2560 * 1440);
        assert!(w <= 2560 && h <= 1440 && w % 2 == 0 && h % 2 == 0);
        assert!(u64::from(w) * u64::from(h) <= 2560 * 1440);
        // Tall narrow portrait (640x1920) under Tier D (1280x720 = 921,600 px) must not
        // exceed `max_pixels` after clamping the narrow axis to the 640 px floor.
        let (pw, ph) = compute_target_pixels(640, 1920, 100, true, 1920, 1920, 1280 * 720);
        assert!(pw >= 640 && ph >= 480 && pw % 2 == 0 && ph % 2 == 0);
        assert!(
            u64::from(pw) * u64::from(ph) <= 1280 * 720,
            "clamped target {pw}x{ph} exceeded Tier D pixel cap"
        );
    }

    #[test]
    fn choose_best_mode_prefers_exact_and_60hz_within_cap() {
        let modes = [
            DisplayModeSpec {
                width: 1440,
                height: 900,
                refresh_hz: 60,
            },
            DisplayModeSpec {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            DisplayModeSpec {
                width: 2560,
                height: 1440,
                refresh_hz: 30,
            },
            DisplayModeSpec {
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            },
            DisplayModeSpec {
                width: 3840,
                height: 2160,
                refresh_hz: 60,
            },
        ];
        // Exact match picks 60 Hz over 30 Hz.
        assert_eq!(
            choose_best_mode(&modes, 2560, 1440, 2560, 1440, 0),
            Some(DisplayModeSpec {
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            })
        );
        // 3840x2160 exceeds cap 2560x1440, so 2560x1440@60 is chosen.
        assert_eq!(
            choose_best_mode(&modes, 3840, 2160, 2560, 1440, 0),
            Some(DisplayModeSpec {
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            })
        );
        // Small viewer window (1280x800) on a high-cap encoder picks the nearest 16:10
        // discrete mode (1440x900) instead of failing with no mode within 1280x800.
        assert_eq!(
            choose_best_mode(&modes, 1280, 800, 3840, 3840, 3840 * 2160),
            Some(DisplayModeSpec {
                width: 1440,
                height: 900,
                refresh_hz: 60,
            })
        );
        // Tier C area cap (1080p) rejects 1440p/4K modes even when edge cap is 2560.
        assert_eq!(
            choose_best_mode(&modes, 2560, 1440, 2560, 2560, 1920 * 1080),
            Some(DisplayModeSpec {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            })
        );
    }

    #[test]
    fn reflow_shifts_adjacent_right_display_and_reports_all_touched_uids() {
        let rects = [
            DisplayRect {
                uid: 10,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            DisplayRect {
                uid: 20,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let (updated, touched) = reflow_display_rects(&rects, 10, 2560, 1440);
        assert_eq!(updated[0].width, 2560);
        assert_eq!(updated[0].height, 1440);
        assert_eq!(updated[1].x, 2560);
        assert_eq!(touched, vec![10, 20]);
    }

    #[test]
    fn restore_journal_atomic_roundtrip_preserves_original_across_resizes() {
        let dir = tempfile::tempdir().unwrap();
        let journal = DisplayRestoreJournal::new(dir.path());
        assert!(journal.load().is_empty());

        let orig = DisplayRestoreEntry {
            display_uid: 0xAA,
            device_name: "DISPLAY2".into(),
            monitor_path: r"\\?\DISPLAY#MTT1337#1".into(),
            adapter_path: r"\\?\ROOT#DISPLAY#0000".into(),
            adapter_luid_hi: 0,
            adapter_luid_lo: 12345,
            target_id: 256,
            has_target_id: true,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            pos_x: 0,
            pos_y: 0,
            dpi_scale_x100: 100,
        };
        journal.record_originals(std::slice::from_ref(&orig)).unwrap();

        // Second resize attempt must NOT overwrite the original 1920x1080 snapshot.
        let second = DisplayRestoreEntry {
            width: 2560,
            height: 1440,
            ..orig.clone()
        };
        journal.record_originals(std::slice::from_ref(&second)).unwrap();
        assert_eq!(journal.load_checked().unwrap(), vec![orig.clone()]);

        // A distinct replacement monitor reusing the same GDI name / display_uid must
        // keep its own entry instead of being conflated with an unplugged monitor.
        let replacement = DisplayRestoreEntry {
            monitor_path: r"\\?\DISPLAY#MTT1337#2".into(),
            target_id: 257,
            width: 2560,
            height: 1440,
            ..orig.clone()
        };
        journal
            .record_originals(std::slice::from_ref(&replacement))
            .unwrap();
        assert_eq!(journal.load_checked().unwrap(), vec![orig.clone(), replacement.clone()]);

        // Removing only the replacement keeps the original unplugged entry intact.
        journal.remove_entries(std::slice::from_ref(&replacement)).unwrap();
        assert_eq!(journal.load_checked().unwrap(), vec![orig]);

        // Removing the UID deletes the file cleanly.
        journal.remove_uids(&[0xAA]).unwrap();
        assert!(!journal.path().exists());
        assert!(journal.load_checked().unwrap().is_empty());

        // Corrupt journal must return an error rather than being silently overwritten.
        fs::write(journal.path(), b"{not json").unwrap();
        assert!(journal.load_checked().is_err());
        assert!(journal.record_originals(&[second]).is_err());
    }

    #[test]
    fn significant_resize_ignores_sub_five_percent_jitter() {
        assert!(!is_significant_resize(1920, 1080, 1960, 1100)); // ~2%
        assert!(is_significant_resize(1920, 1080, 2560, 1440)); // +33%
    }
}
