//! PipeWire-free Linux host preflight & `doctor` diagnostics.
//!
//! Intentionally lives outside the `linux-desktop` Cargo feature (pure Rust stdlib only,
//! zero `libpipewire` / `zbus` / C dependencies) so `nexa-term-host doctor` works on minimal
//! headless servers where `libpipewire-0.3.so.0` is absent, while `nexa-agent doctor` layers
//! live D-Bus broker, encoder registry, and PipeWire audio probes on top.
//!
//! Security invariant: NEVER reads or prints secret file contents (`host-password`,
//! `device-key`, `portal-restore-token`); inspects only filesystem metadata (existence,
//! symlink status, and Unix mode bits).

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Ok {
        detail: String,
    },
    Degraded {
        reason: String,
        impact: String,
        fix: String,
    },
    Unsupported {
        reason: String,
        fix: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DistroInfo {
    pub id: String,
    pub id_like: Vec<String>,
    pub pretty_name: String,
    pub version_id: String,
}

impl DistroInfo {
    pub fn parse_os_release(content: &str) -> Self {
        let mut info = Self::default();
        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            match k.trim() {
                "ID" => info.id = v.to_ascii_lowercase(),
                "ID_LIKE" => {
                    info.id_like = v
                        .split_whitespace()
                        .map(|s| s.to_ascii_lowercase())
                        .collect();
                }
                "PRETTY_NAME" => info.pretty_name = v,
                "VERSION_ID" => info.version_id = v,
                _ => {}
            }
        }
        info
    }

    pub fn detect() -> Self {
        fs::read_to_string("/etc/os-release")
            .map(|s| Self::parse_os_release(&s))
            .unwrap_or_default()
    }

    pub fn is_family(&self, name: &str) -> bool {
        self.id == name || self.id_like.iter().any(|x| x == name)
    }

    pub fn display_name(&self) -> String {
        if !self.pretty_name.is_empty() {
            self.pretty_name.clone()
        } else if !self.id.is_empty() {
            self.id.clone()
        } else {
            "Linux (unknown distribution)".into()
        }
    }

    /// Distro-specific hint for enabling hardware video encoding (NVIDIA / Intel / AMD).
    pub fn hw_encode_hint(&self, drm_driver: Option<&str>) -> String {
        if self.is_family("fedora") {
            match drm_driver {
                Some("amdgpu" | "radeon") => {
                    "Fedora ships patent-stripped Mesa; install RPM Fusion `mesa-va-drivers-freeworld` (or use NVIDIA proprietary drivers for NVENC).".into()
                }
                Some("i915" | "xe") => {
                    "Install `intel-media-driver` from RPM Fusion and ensure your user is in the `render` / `video` group.".into()
                }
                _ => {
                    "On Fedora, install proprietary NVIDIA drivers for NVENC, or RPM Fusion `mesa-va-drivers-freeworld` / `intel-media-driver` for VA-API.".into()
                }
            }
        } else if self.is_family("ubuntu") || self.is_family("debian") {
            match drm_driver {
                Some("i915" | "xe") => {
                    "Install `intel-media-va-driver-non-free` (or `intel-media-driver`) and add your user to the `render` group.".into()
                }
                Some("amdgpu" | "radeon") => {
                    "Install `mesa-va-drivers` and add your user to the `render` group.".into()
                }
                _ => {
                    "On Ubuntu/Debian, install `nvidia-driver-*` for NVENC or `intel-media-driver` / `mesa-va-drivers` for VA-API.".into()
                }
            }
        } else if self.is_family("arch") {
            "On Arch Linux, install `nvidia-utils` for NVENC, `intel-media-driver` (Intel), or `libva-mesa-driver` (AMD).".into()
        } else if self.is_family("nixos") {
            "On NixOS, enable `hardware.graphics.enable = true` (and `hardware.nvidia` for NVENC or `intel-media-driver` for Intel).".into()
        } else {
            "Install NVIDIA proprietary drivers (`libcuda.so.1` + `libnvidia-encode.so.1`) for NVENC, or Intel/AMD VA-API drivers (`intel-media-driver` / Mesa VA-API).".into()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderNodeInfo {
    pub path: String,
    pub pci_slot: Option<String>,
    pub driver: Option<String>,
    pub accessible: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecretFileMeta {
    pub exists: bool,
    pub is_symlink: bool,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageMeta {
    pub data_dir: PathBuf,
    pub dir_exists: bool,
    pub dir_mode: Option<u32>,
    pub host_password: SecretFileMeta,
    pub device_key: SecretFileMeta,
    pub portal_restore_token: SecretFileMeta,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreflightSnapshot {
    pub distro: DistroInfo,
    pub running_as_root: bool,
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub xdg_runtime_dir: Option<String>,
    pub dbus_address: Option<String>,
    pub in_sandbox: bool,
    pub render_nodes: Vec<RenderNodeInfo>,
    pub storage: Option<StorageMeta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreflightReport {
    pub distro: DistroInfo,
    pub items: Vec<CheckItem>,
}

impl PreflightReport {
    pub fn push(&mut self, name: impl Into<String>, status: CheckStatus) {
        self.items.push(CheckItem {
            name: name.into(),
            status,
        });
    }

    pub fn has_unsupported(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.status, CheckStatus::Unsupported { .. }))
    }

    pub fn has_degraded(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.status, CheckStatus::Degraded { .. }))
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "NexaDesk Linux Doctor ({})", self.distro.display_name());
        for item in &self.items {
            match &item.status {
                CheckStatus::Ok { detail } => {
                    let _ = writeln!(out, "  [OK]          {}: {detail}", item.name);
                }
                CheckStatus::Degraded {
                    reason,
                    impact,
                    fix,
                } => {
                    let _ = writeln!(out, "  [DEGRADED]    {}: {reason}", item.name);
                    let _ = writeln!(out, "                impact: {impact}");
                    let _ = writeln!(out, "                fix:    {fix}");
                }
                CheckStatus::Unsupported { reason, fix } => {
                    let _ = writeln!(out, "  [UNSUPPORTED] {}: {reason}", item.name);
                    let _ = writeln!(out, "                fix:    {fix}");
                }
            }
        }
        out
    }
}

fn inspect_secret_meta(path: &Path) -> SecretFileMeta {
    match fs::symlink_metadata(path) {
        Ok(m) => SecretFileMeta {
            exists: true,
            is_symlink: m.file_type().is_symlink(),
            mode: Some(m.permissions().mode() & 0o777),
        },
        Err(_) => SecretFileMeta::default(),
    }
}

fn inspect_storage(data_dir: &Path) -> StorageMeta {
    let (dir_exists, dir_mode) = match fs::symlink_metadata(data_dir) {
        Ok(m) => (true, Some(m.permissions().mode() & 0o777)),
        Err(_) => (false, None),
    };
    StorageMeta {
        data_dir: data_dir.to_path_buf(),
        dir_exists,
        dir_mode,
        host_password: inspect_secret_meta(&data_dir.join("host-password")),
        device_key: inspect_secret_meta(&data_dir.join("device-key")),
        portal_restore_token: inspect_secret_meta(&data_dir.join("portal-restore-token")),
    }
}

pub fn scan_render_nodes() -> Vec<RenderNodeInfo> {
    let mut nodes = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return nodes;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();

    for name in names {
        let dev_path = format!("/dev/dri/{name}");
        let uevent = fs::read_to_string(format!("/sys/class/drm/{name}/device/uevent")).ok();
        let mut pci_slot = None;
        let mut driver = None;
        if let Some(text) = uevent {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("PCI_SLOT_NAME=") {
                    pci_slot = Some(v.trim().to_owned());
                } else if let Some(v) = line.strip_prefix("DRIVER=") {
                    driver = Some(v.trim().to_owned());
                }
            }
        }
        let accessible = fs::OpenOptions::new().read(true).open(&dev_path).is_ok();
        nodes.push(RenderNodeInfo {
            path: dev_path,
            pci_slot,
            driver,
            accessible,
        });
    }
    nodes
}

/// Collects a PipeWire-free snapshot of the current Linux host.
pub fn collect_basic_snapshot(data_dir: Option<&Path>) -> PreflightSnapshot {
    let running_as_root = unsafe { libc::geteuid() == 0 };
    let in_sandbox = Path::new("/.flatpak-info").exists()
        || std::env::var_os("FLATPAK_ID").is_some()
        || std::env::var_os("SNAP").is_some();

    PreflightSnapshot {
        distro: DistroInfo::detect(),
        running_as_root,
        session_type: std::env::var("XDG_SESSION_TYPE").ok(),
        wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
        xdg_runtime_dir: std::env::var("XDG_RUNTIME_DIR").ok(),
        dbus_address: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
        in_sandbox,
        render_nodes: scan_render_nodes(),
        storage: data_dir.map(inspect_storage),
    }
}

/// Evaluates a [`PreflightSnapshot`] into structured [`PreflightReport`] items.
pub fn evaluate_basic(snap: &PreflightSnapshot) -> PreflightReport {
    let mut report = PreflightReport {
        distro: snap.distro.clone(),
        items: Vec::new(),
    };

    // 1. Privilege check (never run as root)
    if snap.running_as_root {
        report.push(
            "privilege",
            CheckStatus::Unsupported {
                reason: "running as root (uid 0) is not supported".into(),
                fix: "Run NexaDesk as the unprivileged desktop user owning the Wayland session.".into(),
            },
        );
    } else {
        report.push(
            "privilege",
            CheckStatus::Ok {
                detail: "unprivileged user session".into(),
            },
        );
    }

    // 2. Session & display cutline (modern Wayland vs X11 vs CLI-only)
    let session = snap
        .session_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    let has_wayland = snap
        .wayland_display
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || session.as_deref() == Some("wayland");

    if session.as_deref() == Some("x11") && !has_wayland {
        report.push(
            "session",
            CheckStatus::Unsupported {
                reason: "X11 session detected (XDG_SESSION_TYPE=x11); modern Wayland + PipeWire + EIS required".into(),
                fix: "Log into a Wayland session (GNOME Wayland or KDE Plasma 6 Wayland), or use `nexa-term-host` for CLI access.".into(),
            },
        );
    } else if has_wayland {
        let detail = format!(
            "Wayland ({}{})",
            snap.wayland_display.as_deref().unwrap_or("wayland"),
            if snap.in_sandbox { ", sandboxed" } else { "" }
        );
        report.push("session", CheckStatus::Ok { detail });
    } else if snap.dbus_address.is_none() && snap.xdg_runtime_dir.is_none() {
        report.push(
            "session",
            CheckStatus::Unsupported {
                reason: "CLI-only environment (no WAYLAND_DISPLAY, XDG_RUNTIME_DIR, or DBUS_SESSION_BUS_ADDRESS)".into(),
                fix: "Use `nexa-term-host` on headless CLI servers, or start a graphical Wayland session (e.g. headless GNOME).".into(),
            },
        );
    } else {
        report.push(
            "session",
            CheckStatus::Degraded {
                reason: "WAYLAND_DISPLAY is unset (headless or non-graphical user session)".into(),
                impact: "Desktop sharing requires an active Wayland compositor (such as headless gnome-shell).".into(),
                fix: "Start a Wayland session (or use `nexa-term-host` for CLI-only remote access).".into(),
            },
        );
    }

    // 3. User D-Bus environment
    if snap.dbus_address.is_some() || snap.xdg_runtime_dir.is_some() {
        report.push(
            "dbus-env",
            CheckStatus::Ok {
                detail: "user runtime / D-Bus environment set".into(),
            },
        );
    } else {
        report.push(
            "dbus-env",
            CheckStatus::Unsupported {
                reason: "neither DBUS_SESSION_BUS_ADDRESS nor XDG_RUNTIME_DIR is set".into(),
                fix: "Run inside a logged-in systemd user session or export XDG_RUNTIME_DIR=/run/user/$(id -u) and DBUS_SESSION_BUS_ADDRESS.".into(),
            },
        );
    }

    // 4. DRM render nodes
    if snap.render_nodes.is_empty() {
        report.push(
            "gpu-drm",
            CheckStatus::Degraded {
                reason: "no /dev/dri/renderD* GPU render node found".into(),
                impact: "Hardware encoding unavailable; will fall back to CPU OpenH264 (capped at 1080p30).".into(),
                fix: snap.distro.hw_encode_hint(None),
            },
        );
    } else {
        let accessible: Vec<&RenderNodeInfo> =
            snap.render_nodes.iter().filter(|n| n.accessible).collect();
        let first_driver = snap
            .render_nodes
            .first()
            .and_then(|n| n.driver.as_deref());
        if accessible.is_empty() {
            report.push(
                "gpu-drm",
                CheckStatus::Degraded {
                    reason: format!(
                        "DRM render node(s) present ({}) but not readable by current user",
                        snap.render_nodes
                            .iter()
                            .map(|n| n.path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    impact: "GPU hardware encoding cannot access render nodes; falls back to CPU OpenH264.".into(),
                    fix: format!(
                        "Add your user to the `render` and `video` groups (`sudo usermod -aG render,video $USER`) and re-login. {}",
                        snap.distro.hw_encode_hint(first_driver)
                    ),
                },
            );
        } else {
            let desc = accessible
                .iter()
                .map(|n| {
                    format!(
                        "{} (driver={}, pci={})",
                        n.path,
                        n.driver.as_deref().unwrap_or("unknown"),
                        n.pci_slot.as_deref().unwrap_or("unknown")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            report.push("gpu-drm", CheckStatus::Ok { detail: desc });
        }
    }

    // 5. Credential storage hygiene (metadata-only, zero secret reads!)
    if let Some(ref st) = snap.storage {
        let mut issues = Vec::new();
        if st.dir_exists
            && let Some(mode) = st.dir_mode
            && mode & 0o077 != 0
        {
            issues.push(format!("data dir mode is {mode:04o} (expected 0700)"));
        }
        for (label, meta) in [
            ("host-password", &st.host_password),
            ("device-key", &st.device_key),
            ("portal-restore-token", &st.portal_restore_token),
        ] {
            if meta.exists {
                if meta.is_symlink {
                    issues.push(format!("{label} is a symlink (refused by FileKeyStore)"));
                } else if let Some(mode) = meta.mode
                    && mode & 0o077 != 0
                {
                    issues.push(format!("{label} mode is {mode:04o} (expected 0600)"));
                }
            }
        }
        if issues.is_empty() {
            let pw_state = if st.host_password.exists {
                "set"
            } else {
                "not set"
            };
            let tok_state = if st.portal_restore_token.exists {
                "present"
            } else {
                "none"
            };
            report.push(
                "storage",
                CheckStatus::Ok {
                    detail: format!(
                        "{} (password={pw_state}, portal-token={tok_state})",
                        st.data_dir.display()
                    ),
                },
            );
        } else {
            report.push(
                "storage",
                CheckStatus::Degraded {
                    reason: issues.join("; "),
                    impact: "Loose permissions or symlinks are rejected by FileKeyStore for security.".into(),
                    fix: format!(
                        "Run `chmod 700 {}` and `chmod 600` on secret files (never symlink key files).",
                        st.data_dir.display()
                    ),
                },
            );
        }
    }

    report
}

/// Runs the full PipeWire-free Linux preflight on the current host.
pub fn run_basic(data_dir: Option<&Path>) -> PreflightReport {
    let snap = collect_basic_snapshot(data_dir);
    evaluate_basic(&snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_and_cli_only_are_classified_unsupported() {
        let x11 = evaluate_basic(&PreflightSnapshot {
            distro: DistroInfo::parse_os_release("ID=ubuntu\nPRETTY_NAME=\"Ubuntu 24.04\"\n"),
            session_type: Some("x11".into()),
            dbus_address: Some("unix:path=/run/user/1000/bus".into()),
            ..Default::default()
        });
        assert!(x11.has_unsupported());
        let txt = x11.render();
        assert!(txt.contains("X11"), "{txt}");
        assert!(txt.contains("Wayland"), "{txt}");

        let cli = evaluate_basic(&PreflightSnapshot {
            distro: DistroInfo::parse_os_release("ID=debian\nPRETTY_NAME=\"Debian 13\"\n"),
            ..Default::default()
        });
        assert!(cli.has_unsupported());
        let cli_txt = cli.render();
        assert!(cli_txt.contains("nexa-term-host"), "{cli_txt}");
    }

    #[test]
    fn distro_hints_cover_fedora_ubuntu_arch_and_nixos() {
        let fedora = DistroInfo::parse_os_release("ID=fedora\nPRETTY_NAME=\"Fedora 41\"\n");
        assert!(
            fedora
                .hw_encode_hint(Some("amdgpu"))
                .contains("mesa-va-drivers-freeworld")
        );

        let ubuntu =
            DistroInfo::parse_os_release("ID=ubuntu\nID_LIKE=debian\nPRETTY_NAME=\"Ubuntu 24.04\"\n");
        assert!(
            ubuntu
                .hw_encode_hint(Some("i915"))
                .contains("intel-media")
        );

        let arch = DistroInfo::parse_os_release("ID=arch\nPRETTY_NAME=\"Arch Linux\"\n");
        assert!(arch.hw_encode_hint(None).contains("libva-mesa-driver"));

        let nixos = DistroInfo::parse_os_release("ID=nixos\nPRETTY_NAME=\"NixOS 26.05\"\n");
        assert!(nixos.hw_encode_hint(None).contains("hardware.graphics"));
    }

    #[test]
    fn doctor_never_reads_or_leaks_secret_contents() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

        let canary_pw = "CANARY-ARGON2-HASH-DO-NOT-PRINT-12345";
        let canary_key = "CANARY-ED25519-PRIVATE-KEY-67890";
        let canary_tok = "CANARY-PORTAL-RESTORE-TOKEN-ABCDE";

        for (name, secret) in [
            ("host-password", canary_pw),
            ("device-key", canary_key),
            ("portal-restore-token", canary_tok),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, secret).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let report = run_basic(Some(dir.path()));
        let rendered = report.render();
        assert!(!rendered.contains(canary_pw), "leaked password: {rendered}");
        assert!(!rendered.contains(canary_key), "leaked device key: {rendered}");
        assert!(!rendered.contains(canary_tok), "leaked restore token: {rendered}");
        assert!(rendered.contains("password=set"), "{rendered}");
        assert!(rendered.contains("portal-token=present"), "{rendered}");
    }
}
