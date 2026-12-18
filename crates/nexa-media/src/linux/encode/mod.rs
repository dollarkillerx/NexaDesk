//! Linux video encoder registry: real 1-frame capability probing, complete
//! driver/GPU-keyed `caps.json` caching, and automatic hardware-to-software fallback.
//!
//! Backend priority ladder:
//! 1. [`NvencEncoder`] (`dlopen` CUDA + NVENC: HEVC 4:4:4 / 4:2:0, H.264, RFI, 120fps)
//! 2. `[Phase 2 slot]` `VaapiBackend` (`dlopen` libva + libva-drm: Intel / AMD hardware)
//! 3. [`OpenH264Encoder`] (CPU BSD-2-Clause fallback: H.264 4:2:0 @ 1080p30 + LTR)

use std::sync::OnceLock;

use nexa_wire::control::{Caps, Chroma, Codec};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    Nvenc,
    /// Reserved for Phase 2 (`dlopen libva.so.2 + libva-drm.so.2`).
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

/// Pure inputs for computing the Linux `caps.json` cache key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxCapsKeyInputs {
    pub kernel_release: String,
    pub render_node_pci: String,
    pub selected_cuda_pci: String,
    pub nvidia_driver: String,
    pub drm_driver: String,
    pub libva_driver_override: String,
    pub encoder_override: String,
}

/// Builds a complete Linux [`CapsKey`] capturing render node PCI ID, selected CUDA PCI ID,
/// NVIDIA driver version, DRM/VA driver identity, kernel release, and any explicit override.
pub fn build_linux_caps_key(inp: &LinuxCapsKeyInputs) -> CapsKey {
    CapsKey {
        os_build: format!(
            "linux|k={}|nv={}|drm={}|va={}|ov={}",
            inp.kernel_release,
            inp.nvidia_driver,
            inp.drm_driver,
            inp.libva_driver_override,
            inp.encoder_override
        ),
        gpu: format!(
            "render={}|cuda={}",
            inp.render_node_pci, inp.selected_cuda_pci
        ),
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
    } else {
        skipped.push((
            EncoderKind::Nvenc,
            format!(
                "skipped by NEXA_LINUX_ENCODER={} override",
                forced.unwrap().as_str()
            ),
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

    // 3. BSD-2-Clause OpenH264 CPU software fallback (capped at 1080p30 + LTR)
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
            "software encoding via OpenH264 (capped at 1080p30; hardware skipped: {hw_summary})"
        )),
        skipped,
    }
}

/// Probes and caches Linux video encoder capabilities, persisting valid results in
/// `caps.json` keyed by `(render_node_pci, selected_cuda_pci, nvidia_driver, drm_driver,
/// libva_driver, encoder_override, PROBE_VERSION)`.
pub fn probe_report() -> EncoderReport {
    static CACHED_REPORT: OnceLock<EncoderReport> = OnceLock::new();
    CACHED_REPORT
        .get_or_init(|| {
            let report = probe_live_uncached();
            let key = build_linux_caps_key(&LinuxCapsKeyInputs {
                kernel_release: kernel_release(),
                render_node_pci: report
                    .render_node_pci
                    .clone()
                    .unwrap_or_else(|| "none".into()),
                selected_cuda_pci: report
                    .selected_cuda_pci
                    .clone()
                    .unwrap_or_else(|| "none".into()),
                nvidia_driver: report
                    .nvidia_driver
                    .clone()
                    .unwrap_or_else(|| "none".into()),
                drm_driver: report.drm_driver.clone().unwrap_or_else(|| "none".into()),
                libva_driver_override: report
                    .vaapi_vendor
                    .clone()
                    .or_else(|| std::env::var("LIBVA_DRIVER_NAME").ok())
                    .unwrap_or_else(|| "auto".into()),
                encoder_override: std::env::var("NEXA_LINUX_ENCODER")
                    .unwrap_or_else(|_| "auto".into()),
            });
            if let Some(path) = caps_cache::default_path()
                && !report.caps.encode.is_empty()
            {
                let _ = caps_cache::store(&path, &key, &report.caps);
            }
            report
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

    // 1. Hardware NVENC
    if NvencEncoder::available() {
        match NvencEncoder::new(config) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(nv_err) => {
                eprintln!(
                    "[nexa-media/linux] NVENC open failed ({nv_err}); trying VA-API / OpenH264"
                );
            }
        }
    }

    // 2. Hardware VA-API (Intel iHD / AMD radeonsi)
    if VaapiEncoder::available() {
        match VaapiEncoder::new(config) {
            Ok(enc) => return Ok(Box::new(enc)),
            Err(va_err) => {
                if config.codec == Codec::H264 && config.chroma == Chroma::Yuv420 {
                    eprintln!(
                        "[nexa-media/linux] VA-API open failed ({va_err}); falling back to OpenH264"
                    );
                } else {
                    return Err(va_err);
                }
            }
        }
    }

    // 3. Software fallback (H.264 4:2:0 @ <= 1080p30)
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
    fn linux_caps_key_invalidates_on_driver_or_cuda_pci_change() {
        let base = LinuxCapsKeyInputs {
            kernel_release: "6.12.0".into(),
            render_node_pci: "0000:01:00.0".into(),
            selected_cuda_pci: "0000:01:00.0".into(),
            nvidia_driver: "570.124".into(),
            drm_driver: "nvidia".into(),
            libva_driver_override: "auto".into(),
            encoder_override: "auto".into(),
        };
        let k_base = build_linux_caps_key(&base);

        let mut nv_bumped = base.clone();
        nv_bumped.nvidia_driver = "575.01".into();
        assert_ne!(k_base, build_linux_caps_key(&nv_bumped));

        let mut cuda_changed = base.clone();
        cuda_changed.selected_cuda_pci = "0000:02:00.0".into();
        assert_ne!(k_base, build_linux_caps_key(&cuda_changed));

        let mut ov_changed = base.clone();
        ov_changed.encoder_override = "openh264".into();
        assert_ne!(k_base, build_linux_caps_key(&ov_changed));

        // Verify caps_cache round-trip + invalidation with Linux keys.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caps.json");
        let caps = Caps {
            encode: vec![CodecCap {
                codec: Codec::H264 as i32,
                chroma: Chroma::Yuv420 as i32,
                max_w: 1920,
                max_h: 1080,
            }],
            decode: vec![],
            rfi: false,
            ltr: true,
            max_fps: 30,
        };
        caps_cache::store(&path, &k_base, &caps).unwrap();
        assert_eq!(caps_cache::load(&path, &k_base), Some(caps));
        assert_eq!(caps_cache::load(&path, &build_linux_caps_key(&nv_bumped)), None);
        assert_eq!(
            caps_cache::load(&path, &build_linux_caps_key(&cuda_changed)),
            None
        );
    }
}
