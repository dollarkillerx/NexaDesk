//! Linux host platform hooks for `nexa-agent` (docs/LINUX.md): file keystore in
//! `$XDG_CONFIG_HOME/nexadesk`, real-frame NVENC capability probing, SIGINT/SIGTERM
//! shutdown, and a waiting main thread.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use nexa_agent::{Agent, Platform};
use nexa_auth::{FileKeyStore, KeyStore};
use nexa_media::linux::{
    BrokerChoice, BrokerConfig, RestoreTokenStore, open_broker, probe_live, select_broker_kind,
};
use nexa_wire::control::{Caps, Os};

pub const OS: Os = Os::Linux;

struct LinuxRuntimeContext {
    virtual_monitor: bool,
    unattended: bool,
    data_dir: PathBuf,
}

static RUNTIME_CTX: OnceLock<LinuxRuntimeContext> = OnceLock::new();

pub fn set_runtime_context(virtual_monitor: bool, unattended: bool, data_dir: PathBuf) {
    let _ = RUNTIME_CTX.set(LinuxRuntimeContext {
        virtual_monitor,
        unattended,
        data_dir,
    });
}

/// Persistent single-use rotating `restore_token` storage backed by `FileKeyStore` (`0600`).
pub struct FileRestoreTokenStore {
    store: FileKeyStore,
}

impl FileRestoreTokenStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            store: FileKeyStore::new(data_dir.join("portal-restore-token")),
        }
    }
}

impl RestoreTokenStore for FileRestoreTokenStore {
    fn load(&self) -> Option<String> {
        let bytes = self.store.load().ok()??;
        let text = String::from_utf8(bytes.to_vec()).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn save(&self, token: &str) -> nexa_media::Result<()> {
        self.store
            .store(token.as_bytes())
            .map_err(|e| nexa_media::MediaError::Other(format!("save portal restore_token: {e}")))
    }

    fn clear(&self) -> nexa_media::Result<()> {
        self.store
            .delete()
            .map_err(|e| nexa_media::MediaError::Other(format!("clear portal restore_token: {e}")))
    }
}

pub fn broker_config() -> BrokerConfig {
    let mut cfg = BrokerConfig::default();
    if let Some(ctx) = RUNTIME_CTX.get() {
        cfg.use_virtual_monitor = ctx.virtual_monitor;
        cfg.unattended = ctx.unattended;
        cfg.restore_token_store = Some(Arc::new(FileRestoreTokenStore::new(&ctx.data_dir)));
    }
    cfg
}

/// The fixed password's Argon2id verifier (`0600` file inside `data_dir`).
/// Never falls back to `"."`; callers must pass a validated `data_dir`.
pub fn password_store(data_dir: &Path) -> Box<dyn KeyStore> {
    Box::new(FileKeyStore::new(data_dir.join("host-password")))
}

/// Ensures `dir` exists with mode `0700` on Linux so secrets inside are private to the user.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("data directory: {e}"))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("data directory permissions (0700): {e}"))?;
    Ok(())
}

pub fn device_key_store(data_dir: &Path) -> Box<dyn KeyStore> {
    Box::new(FileKeyStore::new(data_dir.join("device-key")))
}

pub fn default_data_dir() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("nexadesk"));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME is not set".to_owned())?;
    Ok(PathBuf::from(home).join(".config").join("nexadesk"))
}

pub fn default_downloads() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME is not set".to_owned())?;
    Ok(PathBuf::from(home).join("Downloads").join("NexaDesk"))
}

pub fn computer_name() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "Linux".to_owned())
}

pub fn local_names() -> Vec<String> {
    let host = computer_name();
    let mut out = Vec::new();
    if !host.is_empty() && !host.contains('.') {
        out.push(format!("{host}.local"));
    }
    out
}

pub fn prepare() {}

pub fn check_permissions() -> Result<(), String> {
    let cfg = broker_config();
    let probe = probe_live(&cfg);
    match select_broker_kind(&probe) {
        BrokerChoice::MutterDirect | BrokerChoice::Portal | BrokerChoice::ExtWayland => Ok(()),
        BrokerChoice::Unsupported { reason, fix } => Err(format!("{reason}\n  fix: {fix}")),
    }
}

pub fn caps() -> Caps {
    let report = nexa_media::linux::probe_report();
    if report.caps.encode.is_empty() {
        eprintln!("nexa-agent: warning: no video encoder passed probe");
    } else if let Some(ref reason) = report.degraded_reason {
        eprintln!(
            "nexa-agent: DEGRADED video encoder={} ({} profile(s), max_fps={}): {reason}",
            report.primary.as_str(),
            report.caps.encode.len(),
            report.caps.max_fps,
        );
    } else {
        eprintln!(
            "nexa-agent: Linux video encoder={} ({} codec profiles, cuda_pci={}, rfi={}, ltr={}, max_fps={})",
            report.primary.as_str(),
            report.caps.encode.len(),
            report.selected_cuda_pci.as_deref().unwrap_or("n/a"),
            report.caps.rfi,
            report.caps.ltr,
            report.caps.max_fps,
        );
    }
    report.caps
}

/// Full Linux desktop/GPU diagnostics (`nexa-agent doctor`).
/// Never reads or prints any secret file contents.
pub fn run_doctor(data_dir: &Path, unattended: bool, virtual_monitor: bool) -> Result<(), String> {
    use nexa_media::preflight::{CheckStatus, run_basic};

    let mut report = run_basic(Some(data_dir));

    // Live D-Bus session broker check
    let bcfg = BrokerConfig {
        unattended,
        use_virtual_monitor: virtual_monitor,
        ..Default::default()
    };
    let bprobe = probe_live(&bcfg);
    match select_broker_kind(&bprobe) {
        BrokerChoice::MutterDirect => report.push(
            "broker",
            CheckStatus::Ok {
                detail: format!(
                    "mutter-direct (portal_rd={:?}, unattended={unattended})",
                    bprobe.portal_rd_version
                ),
            },
        ),
        BrokerChoice::Portal => report.push(
            "broker",
            CheckStatus::Ok {
                detail: format!(
                    "xdg-desktop-portal (RemoteDesktop v{}, sandbox={})",
                    bprobe.portal_rd_version.unwrap_or(0),
                    bprobe.in_sandbox
                ),
            },
        ),
        BrokerChoice::ExtWayland => {
            report.push(
                "broker",
                CheckStatus::Ok {
                    detail: format!(
                        "ext-wayland (ext-image-copy-capture-v1, data_control={}, libei_socket={})",
                        bprobe.ext_wayland_data_control_available,
                        bprobe.ext_wayland_libei_available
                    ),
                },
            );
            if !bprobe.ext_wayland_libei_available {
                report.push(
                    "input-eis",
                    CheckStatus::Degraded {
                        reason: "LIBEI_SOCKET is not set for ext-wayland session".into(),
                        impact: "Session runs in honest view-only mode (capture + clipboard work; keyboard/mouse injection disabled).".into(),
                        fix: "Run inside a compositor/EIS bridge exposing LIBEI_SOCKET, or use GNOME/KDE Plasma 6 with xdg-desktop-portal RemoteDesktop v2.".into(),
                    },
                );
            }
        }
        BrokerChoice::Unsupported { reason, fix } => {
            report.push("broker", CheckStatus::Unsupported { reason, fix });
        }
    }

    // Encoder registry probe (NVENC -> OpenH264)
    let enc = nexa_media::linux::probe_report();
    if enc.caps.encode.is_empty() {
        report.push(
            "video-encoder",
            CheckStatus::Unsupported {
                reason: enc
                    .degraded_reason
                    .unwrap_or_else(|| "no video encoder passed 1-frame probe".into()),
                fix: report.distro.hw_encode_hint(enc.drm_driver.as_deref()),
            },
        );
    } else if enc.primary.is_hardware() {
        let extra = if let Some(ref vendor) = enc.vaapi_vendor {
            format!("vendor={vendor}")
        } else {
            format!(
                "cuda_pci={}",
                enc.selected_cuda_pci.as_deref().unwrap_or("n/a")
            )
        };
        report.push(
            "video-encoder",
            CheckStatus::Ok {
                detail: format!(
                    "{} ({} profiles, rfi={}, max_fps={}, {extra}, render_pci={})",
                    enc.primary.as_str(),
                    enc.caps.encode.len(),
                    enc.caps.rfi,
                    enc.caps.max_fps,
                    enc.render_node_pci.as_deref().unwrap_or("n/a"),
                ),
            },
        );
    } else {
        report.push(
            "video-encoder",
            CheckStatus::Degraded {
                reason: enc
                    .degraded_reason
                    .unwrap_or_else(|| "running on CPU OpenH264 software fallback".into()),
                impact: "Software H.264 capped at 1080p30; higher CPU usage than hardware encode."
                    .into(),
                fix: report.distro.hw_encode_hint(enc.drm_driver.as_deref()),
            },
        );
    }

    // Informational Vulkan Video readiness probe (`dlopen libvulkan.so.1`, zero hard link)
    let vk = nexa_media::linux::probe_vulkan_video();
    let vk_detail = if !vk.loader_present {
        vk.note
            .unwrap_or_else(|| "libvulkan.so.1 not installed".into())
    } else if vk.devices.is_empty() {
        vk.note
            .unwrap_or_else(|| "no Vulkan physical devices found".into())
    } else {
        vk.devices
            .iter()
            .map(|d| d.summary())
            .collect::<Vec<_>>()
            .join("; ")
    };
    report.push(
        "vulkan-video",
        CheckStatus::Ok {
            detail: format!("readiness probe (informational; NVENC/VA-API active): {vk_detail}"),
        },
    );

    // PipeWire system audio availability (gracefully degrades without blocking video)
    match nexa_media::linux::probe_audio_available() {
        Ok(()) => report.push(
            "audio",
            CheckStatus::Ok {
                detail: "PipeWire sink monitor available (48 kHz stereo -> Opus)".into(),
            },
        ),
        Err(e) => report.push(
            "audio",
            CheckStatus::Degraded {
                reason: format!("{e}"),
                impact: "System audio streaming disabled; video and input still work normally."
                    .into(),
                fix: "Start PipeWire + WirePlumber user services (`systemctl --user enable --now pipewire wireplumber`) if audio streaming is desired.".into(),
            },
        ),
    }

    print!("{}", report.render());
    if report.has_unsupported() {
        Err("one or more required Linux host checks are unsupported (see above)".into())
    } else {
        Ok(())
    }
}

pub fn platform() -> Arc<dyn Platform> {
    let cfg = broker_config();
    let broker = open_broker(cfg.clone()).unwrap_or_else(|e| {
        eprintln!("nexa-agent: warning: broker selection failed ({e}); falling back to MutterDirect");
        nexa_media::linux::MutterDirectBroker::new(cfg.use_virtual_monitor)
    });
    eprintln!("nexa-agent: Linux session broker = {}", broker.kind().as_str());
    Arc::new(crate::real::RealPlatform::from_broker(broker))
}

pub async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
}

pub fn main_loop(_agent: &Arc<Agent>, quit: &AtomicBool) {
    while !quit.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
}
