//! Linux video encoder registry: real 1-frame capability probing, complete
//! driver/GPU-keyed `caps.json` caching, and automatic hardware-to-software fallback.
//!
//! Backend priority ladder:
//! 1. [`NvencEncoder`] (`dlopen` CUDA + NVENC: HEVC 4:4:4 / 4:2:0, H.264, RFI, 120fps)
//! 2. `[Phase 2 slot]` `VaapiBackend` (`dlopen` libva + libva-drm: Intel / AMD hardware)
//! 3. [`OpenH264Encoder`] (CPU BSD-2-Clause fallback: H.264 4:2:0 @ 1080p30 + LTR)

use std::{
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

/// Set to `true` only when this process's live startup probe confirmed no hardware
/// encoder works. Prevents a stale disk cache from permanently locking out NVENC/VA-API
/// after a transient startup failure.
static LIVE_SOFTWARE_ONLY: AtomicBool = AtomicBool::new(false);

use nexa_wire::control::{Caps, Chroma, Codec};
use serde::{Deserialize, Serialize};

use crate::{
    Encoder, EncoderConfig, MediaError, Result,
    caps_cache::{self, CapsKey},
};

pub mod nvenc;
pub mod openh264;
pub mod vaapi;
pub mod vaapi_headers;
pub mod vulkan_probe;

pub use nvenc::{NvencEncoder, NvencProbeResult};
pub use openh264::{OPENH264_MAX_FPS, OPENH264_MAX_HEIGHT, OPENH264_MAX_WIDTH, OpenH264Encoder};
pub use vaapi::{VaapiEncoder, VaapiNode, VaapiProbeResult};
pub use vulkan_probe::{VulkanVideoDevice, VulkanVideoProbe, probe_vulkan_video};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderKind {
    Nvenc,
    /// `dlopen libva.so.2 + libva-drm.so.2` (Intel iHD / AMD radeonsi).
    Vaapi,
    OpenH264,
}

impl EncoderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
            Self::OpenH264 => "openh264",
        }
    }

    pub fn is_hardware(self) -> bool {
        matches!(self, Self::Nvenc | Self::Vaapi)
    }
}

/// Complete Linux capability probe outcome used by `nexa-agent` startup and `doctor`.
#[derive(Clone, Debug)]
pub struct EncoderReport {
    pub caps: Caps,
    pub primary: EncoderKind,
    pub render_node_pci: Option<String>,
    pub selected_cuda_pci: Option<String>,
    pub vaapi_vendor: Option<String>,
    pub nvidia_driver: Option<String>,
    pub drm_driver: Option<String>,
    /// Populated when running in degraded software mode (`OpenH264`).
    pub degraded_reason: Option<String>,
    /// Ordered list of higher-priority backends that were skipped and why.
    pub skipped: Vec<(EncoderKind, String)>,
}

/// Pure inputs for computing the Linux `caps.json` cache key BEFORE running any GPU probe.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxCapsKeyInputs {
    pub kernel_release: String,
    pub render_node_pci: String,
    /// Deterministic sorted inventory of all DRM render nodes (`pci=driver`, plus any
    /// explicit `NEXA_NVENC_PCI` override) computable purely from sysfs/env before probing.
    pub drm_topology: String,
    pub nvidia_driver: String,
    pub drm_driver: String,
    pub libva_driver_override: String,
    pub encoder_override: String,
    pub sw_max_res_override: String,
}

/// Builds a complete Linux [`CapsKey`] capturing compositor render node PCI ID, full DRM
/// GPU topology / explicit CUDA PCI override, NVIDIA driver version, DRM/VA driver identity,
/// kernel release, and any explicit encoder override — computable prior to probing so
/// `caps.json` can be queried before invoking hardware probes.
pub fn build_linux_caps_key(inp: &LinuxCapsKeyInputs) -> CapsKey {
    CapsKey {
        os_build: format!(
            "linux|k={}|nv={}|drm={}|va={}|ov={}|sw={}",
            inp.kernel_release,
            inp.nvidia_driver,
            inp.drm_driver,
            inp.libva_driver_override,
            inp.encoder_override,
            inp.sw_max_res_override,
        ),
        gpu: format!(
            "render={}|topo={}",
            inp.render_node_pci, inp.drm_topology
        ),
    }
}

/// Collects a sorted, deterministic inventory of all readable `/sys/class/drm/renderD*`
/// devices (`pci:driver`) plus any explicit `NEXA_NVENC_PCI` override, without opening
/// any GPU driver or running a probe.
pub fn detect_drm_topology() -> String {
    let mut items: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        let mut nodes: Vec<_> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("renderD"))
            })
            .collect();
        nodes.sort_by_key(|e| e.file_name());
        for entry in nodes {
            let Ok(text) = std::fs::read_to_string(entry.path().join("device/uevent")) else {
                continue;
            };
            let mut pci = String::new();
            let mut drv = String::new();
            for line in text.lines() {
                if let Some(slot) = line.strip_prefix("PCI_SLOT_NAME=") {
                    pci = slot.trim().to_owned();
                } else if let Some(d) = line.strip_prefix("DRIVER=") {
                    drv = d.trim().to_owned();
                }
            }
            if !pci.is_empty() || !drv.is_empty() {
                items.push(format!("{pci}:{drv}"));
            }
        }
    }
    items.sort();
    items.dedup();
    if let Ok(ov) = std::env::var("NEXA_NVENC_PCI") {
        let s = ov.trim();
        if !s.is_empty() {
            items.push(format!("nvenc_pci={s}"));
        }
    }
    if items.is_empty() {
        "none".into()
    } else {
        items.join(",")
    }
}

pub fn detect_nvidia_driver_version() -> Option<String> {
    if let Ok(v) = std::fs::read_to_string("/sys/module/nvidia/version") {
        let s = v.trim();
        if !s.is_empty() {
            return Some(s.to_owned());
        }
    }
    if let Ok(v) = std::fs::read_to_string("/proc/driver/nvidia/version")
        && let Some(line) = v.lines().next()
    {
        let s = line.trim();
        if !s.is_empty() {
            return Some(s.to_owned());
        }
    }
    None
}

pub fn detect_primary_drm_driver() -> Option<String> {
    let mut nodes: Vec<_> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort_by_key(|e| e.file_name());
    for entry in nodes {
        if let Ok(uevent) = std::fs::read_to_string(entry.path().join("device/uevent")) {
            for line in uevent.lines() {
                if let Some(drv) = line.strip_prefix("DRIVER=") {
                    let s = drv.trim();
                    if !s.is_empty() {
                        return Some(s.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "unknown".into())
}

fn encoder_override() -> Option<EncoderKind> {
    let val = std::env::var("NEXA_LINUX_ENCODER").ok()?;
    match val.trim().to_ascii_lowercase().as_str() {
        "nvenc" => Some(EncoderKind::Nvenc),
        "vaapi" | "va-api" => Some(EncoderKind::Vaapi),
        "openh264" | "software" | "sw" => Some(EncoderKind::OpenH264),
        _ => None,
    }
}

fn probe_live_uncached() -> EncoderReport {
    let render_node_pci = nvenc::primary_drm_render_pci();
    let nvidia_driver = detect_nvidia_driver_version();
    let drm_driver = detect_primary_drm_driver();
    let forced = encoder_override();

    let mut skipped = Vec::new();

    // 1. NVIDIA NVENC (unless explicitly overridden to vaapi or openh264)
    if forced.is_none() || forced == Some(EncoderKind::Nvenc) {
        let nv = nvenc::probe_detailed();
        if !nv.caps.encode.is_empty() {
            return EncoderReport {
                caps: nv.caps,
                primary: EncoderKind::Nvenc,
                render_node_pci,
                selected_cuda_pci: nv.selected_cuda_pci,
                vaapi_vendor: None,
                nvidia_driver,
                drm_driver,
                degraded_reason: None,
                skipped,
            };
        }
        let reason = nv
            .skip_reason
            .unwrap_or_else(|| "NVENC unavailable".to_owned());
        skipped.push((EncoderKind::Nvenc, reason));
        if forced == Some(EncoderKind::Nvenc) {
            return EncoderReport {
                caps: Caps {
                    encode: Vec::new(),
                    decode: Vec::new(),
                    rfi: false,
                    ltr: false,
                    max_fps: 60,
                    max_streams: 0,
                },
                primary: EncoderKind::Nvenc,
                render_node_pci,
                selected_cuda_pci: None,
                vaapi_vendor: None,
                nvidia_driver,
                drm_driver,
                degraded_reason: Some(
                    "NEXA_LINUX_ENCODER=nvenc was forced but NVENC probe failed".into(),
                ),
                skipped,
            };
        }
    } else if let Some(kind) = forced {
        skipped.push((
            EncoderKind::Nvenc,
            format!("skipped by NEXA_LINUX_ENCODER={} override", kind.as_str()),
        ));
    }

    // 2. VA-API hardware encoder (Intel iHD / AMD radeonsi)
    if forced.is_none() || forced == Some(EncoderKind::Vaapi) {
        let va = vaapi::probe_detailed();
        if !va.caps.encode.is_empty() {
            return EncoderReport {
                caps: va.caps,
                primary: EncoderKind::Vaapi,
                render_node_pci: va.pci_slot.or(render_node_pci),
                selected_cuda_pci: None,
                vaapi_vendor: va.vendor,
                nvidia_driver,
                drm_driver,
                degraded_reason: None,
                skipped,
            };
        }
        let reason = va
            .skip_reason
            .unwrap_or_else(|| "VA-API unavailable".to_owned());
        skipped.push((EncoderKind::Vaapi, reason));
        if forced == Some(EncoderKind::Vaapi) {
            return EncoderReport {
                caps: Caps {
                    encode: Vec::new(),
                    decode: Vec::new(),
                    rfi: false,
                    ltr: false,
                    max_fps: 60,
                    max_streams: 0,
                },
                primary: EncoderKind::Vaapi,
                render_node_pci,
                selected_cuda_pci: None,
                vaapi_vendor: va.vendor,
                nvidia_driver,
                drm_driver,
                degraded_reason: Some(
                    "NEXA_LINUX_ENCODER=vaapi was forced but VA-API 1-frame probe failed".into(),
                ),
                skipped,
            };
        }
    } else {
        skipped.push((
            EncoderKind::Vaapi,
            "skipped by NEXA_LINUX_ENCODER=openh264 override".into(),
        ));
    }

    // 3. BSD-2-Clause OpenH264 CPU software fallback (probed adaptive tier + LTR)
    LIVE_SOFTWARE_ONLY.store(true, Relaxed);
    let sw_profile = openh264::sw_profile();
    let sw_caps = openh264::probe_caps();
    let hw_summary = skipped
        .iter()
        .map(|(k, r)| format!("{}: {r}", k.as_str()))
        .collect::<Vec<_>>()
        .join("; ");

    EncoderReport {
        caps: sw_caps,
        primary: EncoderKind::OpenH264,
        render_node_pci,
        selected_cuda_pci: None,
        vaapi_vendor: None,
        nvidia_driver,
        drm_driver,
        degraded_reason: Some(format!(
            "software encoding via OpenH264 ({}; hardware skipped: {hw_summary})",
            sw_profile.summary()
        )),
        skipped,
    }
}

const REPORT_CACHE_FILE: &str = "linux-encoder-report.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedReportMeta {
    key: CapsKey,
    probe_version: u32,
    primary: EncoderKind,
    render_node_pci: Option<String>,
    selected_cuda_pci: Option<String>,
    vaapi_vendor: Option<String>,
    nvidia_driver: Option<String>,
    drm_driver: Option<String>,
    degraded_reason: Option<String>,
    skipped: Vec<(EncoderKind, String)>,
}

fn pre_probe_key_inputs() -> LinuxCapsKeyInputs {
    let va_env = match (
        std::env::var("LIBVA_DRIVER_NAME").ok(),
        std::env::var("LIBVA_DRIVERS_PATH").ok(),
    ) {
        (Some(n), Some(p)) => format!("{n}@{p}"),
        (Some(n), None) => n,
        (None, Some(p)) => format!("auto@{p}"),
        (None, None) => "auto".into(),
    };
    LinuxCapsKeyInputs {
        kernel_release: kernel_release(),
        render_node_pci: nvenc::primary_drm_render_pci().unwrap_or_else(|| "none".into()),
        drm_topology: detect_drm_topology(),
        nvidia_driver: detect_nvidia_driver_version().unwrap_or_else(|| "none".into()),
        drm_driver: detect_primary_drm_driver().unwrap_or_else(|| "none".into()),
        libva_driver_override: va_env,
        encoder_override: std::env::var("NEXA_LINUX_ENCODER").unwrap_or_else(|_| "auto".into()),
        sw_max_res_override: crate::sw_probe::active_override()
            .map(|o| o.raw)
            .unwrap_or_else(|| "auto".into()),
    }
}

fn load_cached_report(cache_dir: &Path, key: &CapsKey) -> Option<EncoderReport> {
    let caps = caps_cache::load(&cache_dir.join(caps_cache::FILE_NAME), key)?;
    let meta_path = cache_dir.join(REPORT_CACHE_FILE);
    let raw = std::fs::read(&meta_path).ok()?;
    if raw.len() > 64 * 1024 {
        return None;
    }
    let meta: CachedReportMeta = serde_json::from_slice(&raw).ok()?;
    if meta.key != *key || meta.probe_version != caps_cache::PROBE_VERSION {
        return None;
    }
    Some(EncoderReport {
        caps,
        primary: meta.primary,
        render_node_pci: meta.render_node_pci,
        selected_cuda_pci: meta.selected_cuda_pci,
        vaapi_vendor: meta.vaapi_vendor,
        nvidia_driver: meta.nvidia_driver,
        drm_driver: meta.drm_driver,
        degraded_reason: meta.degraded_reason,
        skipped: meta.skipped,
    })
}

fn store_cached_report(cache_dir: &Path, key: &CapsKey, report: &EncoderReport) {
    if report.caps.encode.is_empty() {
        return;
    }
    // Never persist a software-fallback probe to disk when a DRM render node exists
    // (unless explicitly forced via `NEXA_LINUX_ENCODER=openh264`): a transient driver or
    // VA-API startup failure must not permanently disable hardware encoding across restarts.
    if report.primary == EncoderKind::OpenH264
        && report.render_node_pci.is_some()
        && encoder_override() != Some(EncoderKind::OpenH264)
    {
        return;
    }
    if caps_cache::store(&cache_dir.join(caps_cache::FILE_NAME), key, &report.caps).is_err() {
        return;
    }
    let meta = CachedReportMeta {
        key: key.clone(),
        probe_version: caps_cache::PROBE_VERSION,
        primary: report.primary,
        render_node_pci: report.render_node_pci.clone(),
        selected_cuda_pci: report.selected_cuda_pci.clone(),
        vaapi_vendor: report.vaapi_vendor.clone(),
        nvidia_driver: report.nvidia_driver.clone(),
        drm_driver: report.drm_driver.clone(),
        degraded_reason: report.degraded_reason.clone(),
        skipped: report.skipped.clone(),
    };
    let Ok(json) = serde_json::to_vec_pretty(&meta) else {
        return;
    };
    let tmp = cache_dir.join(format!(".{REPORT_CACHE_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, cache_dir.join(REPORT_CACHE_FILE));
    }
}

fn probe_report_with_cache(
    cache_dir: Option<&Path>,
    key: &CapsKey,
    live_probe: impl FnOnce() -> EncoderReport,
) -> EncoderReport {
    if let Some(dir) = cache_dir
        && let Some(cached) = load_cached_report(dir, key)
    {
        return cached;
    }
    let report = live_probe();
    if let Some(dir) = cache_dir {
        store_cached_report(dir, key, &report);
    }
    report
}

/// Probes and caches Linux video encoder capabilities, querying `caps.json` (plus
/// companion metadata) using a pre-probe sysfs/env hardware fingerprint BEFORE invoking
/// any live hardware probe.
pub fn probe_report() -> EncoderReport {
    static CACHED_REPORT: OnceLock<EncoderReport> = OnceLock::new();
    CACHED_REPORT
        .get_or_init(|| {
            let key = build_linux_caps_key(&pre_probe_key_inputs());
            let cache_dir = caps_cache::default_path().and_then(|p| p.parent().map(Path::to_path_buf));
            probe_report_with_cache(cache_dir.as_deref(), &key, probe_live_uncached)
        })
        .clone()
}

/// Probed capabilities exposed by the Linux encoder registry.
pub fn probe_caps() -> Caps {
    probe_report().caps
}

/// Creates the best matching Linux video encoder for `config` according to the active
/// `EncoderRegistry` ladder (`NvencBackend` -> `VaapiBackend` -> `OpenH264Backend`).
pub fn create_encoder(config: EncoderConfig) -> Result<Box<dyn Encoder>> {
    let forced = encoder_override();

    if forced == Some(EncoderKind::OpenH264) {
        return Ok(Box::new(OpenH264Encoder::new(config)?));
    }
    if forced == Some(EncoderKind::Nvenc) {
        return Ok(Box::new(NvencEncoder::new(config)?));
    }
    if forced == Some(EncoderKind::Vaapi) {
        return Ok(Box::new(VaapiEncoder::new(config)?));
    }

    // If THIS process's live probe already confirmed no hardware encoder works, go
    // straight to OpenH264 instead of re-probing NVENC/VA-API on every stream rebuild.
    if forced.is_none()
        && LIVE_SOFTWARE_ONLY.load(Relaxed)
        && config.codec == Codec::H264
        && config.chroma == Chroma::Yuv420
    {
        return Ok(Box::new(OpenH264Encoder::new(config)?));
    }

    let mut tried_hw = false;

    // 1. Hardware NVENC
    if NvencEncoder::available() {
        tried_hw = true;
        match NvencEncoder::new(config) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(nv_err) => {
                eprintln!(
                    "[nexa-media/linux] NVENC open failed ({nv_err}); trying VA-API / software rebuild"
                );
            }
        }
    }

    // 2. Hardware VA-API (Intel iHD / AMD radeonsi)
    if VaapiEncoder::available() {
        tried_hw = true;
        match VaapiEncoder::new(config) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(va_err) => {
                if config.codec == Codec::H264 && config.chroma == Chroma::Yuv420 {
                    eprintln!(
                        "[nexa-media/linux] VA-API open failed ({va_err}); requesting software rebuild"
                    );
                } else {
                    return Err(va_err);
                }
            }
        }
    }

    // If hardware encoding was advertised and negotiated, never silently fall through to
    // OpenH264 at hardware-sized dimensions/fps: signal `NeedsRebuild` so the caller
    // latches software mode and re-negotiates within the software tier.
    if tried_hw {
        return Err(MediaError::NeedsRebuild(
            "hardware H.264 init failed; renegotiate pipeline for software tier".into(),
        ));
    }

    // 3. Software fallback (H.264 4:2:0, host already negotiated software caps via sw_probe)
    if config.codec == Codec::H264 && config.chroma == Chroma::Yuv420 {
        return Ok(Box::new(OpenH264Encoder::new(config)?));
    }

    Err(MediaError::Unsupported(
        "no hardware encoder available for requested codec/chroma (OpenH264 supports H.264 4:2:0)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexa_wire::control::CodecCap;

    #[test]
    fn linux_caps_key_invalidates_on_driver_or_topology_change_and_hits_disk_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let base = LinuxCapsKeyInputs {
            kernel_release: "6.12.0".into(),
            render_node_pci: "0000:01:00.0".into(),
            drm_topology: "0000:01:00.0:nvidia".into(),
            nvidia_driver: "570.124".into(),
            drm_driver: "nvidia".into(),
            libva_driver_override: "auto".into(),
            encoder_override: "auto".into(),
            sw_max_res_override: "auto".into(),
        };
        let k_base = build_linux_caps_key(&base);

        let mut nv_bumped = base.clone();
        nv_bumped.nvidia_driver = "575.01".into();
        let k_nv = build_linux_caps_key(&nv_bumped);
        assert_ne!(k_base, k_nv);

        let mut topo_changed = base.clone();
        topo_changed.drm_topology = "0000:02:00.0:nvidia".into();
        let k_topo = build_linux_caps_key(&topo_changed);
        assert_ne!(k_base, k_topo);

        let mut ov_changed = base.clone();
        ov_changed.encoder_override = "openh264".into();
        assert_ne!(k_base, build_linux_caps_key(&ov_changed));

        // Verify `probe_report_with_cache` actually reads from disk and skips live probing on hit.
        let dir = tempfile::tempdir().unwrap();
        let caps = Caps {
            encode: vec![CodecCap {
                codec: Codec::H264 as i32,
                chroma: Chroma::Yuv420 as i32,
                max_w: 1920,
                max_h: 1080,
            }],
            decode: vec![],
            rfi: true,
            ltr: false,
            max_fps: 60,
            max_streams: 0,
        };
        let mk_report = |c: &Caps| EncoderReport {
            caps: c.clone(),
            primary: EncoderKind::Nvenc,
            render_node_pci: Some("0000:01:00.0".into()),
            selected_cuda_pci: Some("0000:01:00.0".into()),
            vaapi_vendor: None,
            nvidia_driver: Some("570.124".into()),
            drm_driver: Some("nvidia".into()),
            degraded_reason: None,
            skipped: Vec::new(),
        };

        let probes = AtomicUsize::new(0);
        // 1. Cold cache -> runs live probe once and persists to disk.
        let r1 = probe_report_with_cache(Some(dir.path()), &k_base, || {
            probes.fetch_add(1, Ordering::SeqCst);
            mk_report(&caps)
        });
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(r1.primary, EncoderKind::Nvenc);
        assert_eq!(r1.caps, caps);

        // 2. Warm cache with identical key -> MUST NOT call live probe!
        let r2 = probe_report_with_cache(Some(dir.path()), &k_base, || {
            probes.fetch_add(1, Ordering::SeqCst);
            panic!("warm cache hit must skip live hardware probe");
        });
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(r2.primary, EncoderKind::Nvenc);
        assert_eq!(r2.selected_cuda_pci.as_deref(), Some("0000:01:00.0"));
        assert_eq!(r2.caps, caps);

        // 3. Key change (driver bumped or topology changed) -> cache miss -> re-probes.
        let _r3 = probe_report_with_cache(Some(dir.path()), &k_nv, || {
            probes.fetch_add(1, Ordering::SeqCst);
            mk_report(&caps)
        });
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(
            caps_cache::load(&dir.path().join(caps_cache::FILE_NAME), &k_topo),
            None
        );
    }
}
