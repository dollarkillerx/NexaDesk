//! Linux Wayland session brokers: unified abstraction over
//! - [`MutterDirectBroker`] (`org.gnome.Mutter.RemoteDesktop` + `ScreenCast` + `DisplayConfig`)
//!   for headless / `--consent unattended` GNOME and `--virtual-monitor`.
//! - [`PortalBroker`] (`org.freedesktop.portal.RemoteDesktop` v2 + `ScreenCast` + `Clipboard`)
//!   for interactive GNOME Wayland, KDE Plasma 6 Wayland, and Flatpak/Snap sandboxes.

use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use zbus::blocking::{Connection, Proxy};

use crate::{MediaError, Result};

pub mod mutter;
pub mod portal;

pub use mutter::{LinuxDesktopSession, MutterDirectBroker};
pub use portal::PortalBroker;

/// Default D-Bus / XDG Portal application identifier matching NexaDesk's bundle ID.
pub const DEFAULT_PORTAL_APP_ID: &str = "cc.nyxnet.nexadesk";

/// Default timeout waiting for interactive portal consent dialog on `RemoteDesktop.Start`.
pub const DEFAULT_PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokerKind {
    MutterDirect,
    Portal,
}

impl BrokerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MutterDirect => "mutter-direct",
            Self::Portal => "xdg-desktop-portal",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinuxDisplay {
    pub display_id: u32,
    pub connector: String,
    pub name: String,
    pub origin_points: (f64, f64),
    pub size_points: (f64, f64),
    pub size_pixels: (u32, u32),
    pub scale: f64,
    pub refresh_hz: u32,
    pub primary: bool,
    /// Optional EIS / PipeWire `mapping-id` when known (e.g. virtual monitor or Portal).
    pub mapping_id: String,
}

#[derive(Clone, Debug)]
pub struct StreamTarget {
    pub pipewire_fd: Option<Arc<OwnedFd>>,
    pub node_id: u32,
    pub mapping_id: String,
    pub connector: String,
    pub width: u32,
    pub height: u32,
}

/// Shared D-Bus clipboard channel bound to the broker's owning D-Bus connection peer.
pub enum ClipboardChannel {
    Mutter {
        conn: Connection,
        session_path: String,
    },
    Portal {
        conn: Connection,
        session_path: String,
    },
    None,
}

/// Persistent single-use rotating token storage for `PortalBroker` (`PersistMode = 2`).
/// Implementations MUST store the token with `0600` permissions (e.g. `nexa_auth::FileKeyStore`).
pub trait RestoreTokenStore: Send + Sync {
    fn load(&self) -> Option<String>;
    fn save(&self, token: &str) -> Result<()>;
    fn clear(&self) -> Result<()>;
}

#[derive(Clone)]
pub struct BrokerConfig {
    pub use_virtual_monitor: bool,
    pub unattended: bool,
    pub app_id: String,
    pub start_timeout: Duration,
    pub restore_token_store: Option<Arc<dyn RestoreTokenStore>>,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            use_virtual_monitor: false,
            unattended: false,
            app_id: DEFAULT_PORTAL_APP_ID.to_owned(),
            start_timeout: DEFAULT_PORTAL_START_TIMEOUT,
            restore_token_store: None,
        }
    }
}

/// Unified Wayland capture/input/clipboard session broker.
pub trait SessionBroker: Send + Sync {
    fn kind(&self) -> BrokerKind;
    fn displays(&self) -> Result<Vec<LinuxDisplay>>;
    fn ensure_stream(&self, display_id: u32) -> Result<StreamTarget>;
    fn connect_eis(&self) -> Result<OwnedFd>;
    fn clipboard_channel(&self) -> Result<ClipboardChannel>;
    fn shutdown(&self);
}

/// Pure-data snapshot of the Linux desktop environment used to select a broker
/// deterministically (and test selection rules offline).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrokerProbe {
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub dbus_available: bool,
    pub in_sandbox: bool,
    pub portal_rd_version: Option<u32>,
    pub mutter_rd_available: bool,
    pub unattended: bool,
    pub use_virtual_monitor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerChoice {
    MutterDirect,
    Portal,
    Unsupported { reason: String, fix: String },
}

/// Selects the right Tier 1 Linux broker according to the modern-only cutline:
/// - Fail fast on X11 or CLI-only environments with actionable guidance.
/// - Under `--consent unattended`, allow ONLY `MutterDirectBroker` (never `PortalBroker`).
/// - Under Flatpak/Snap sandbox, allow ONLY `PortalBroker` (`RemoteDesktop` v2).
/// - On interactive desktops (GNOME / KDE Plasma 6), prefer `PortalBroker` v2,
///   falling back to `MutterDirectBroker` if portal v2 is absent or `--virtual-monitor` is requested.
pub fn select_broker_kind(p: &BrokerProbe) -> BrokerChoice {
    let session = p
        .session_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    let has_wayland = p
        .wayland_display
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || session.as_deref() == Some("wayland");

    if session.as_deref() == Some("x11") && !has_wayland {
        return BrokerChoice::Unsupported {
            reason: "X11 desktop sessions are not supported (modern Wayland + PipeWire + EIS required)".into(),
            fix: "Switch to a Wayland session (GNOME Wayland or KDE Plasma 6 Wayland) at the login screen, or use `nexa-term-host` for CLI-only access.".into(),
        };
    }

    if !p.dbus_available {
        return BrokerChoice::Unsupported {
            reason: "No user D-Bus session is reachable (CLI-only / missing XDG_RUNTIME_DIR or DBUS_SESSION_BUS_ADDRESS)".into(),
            fix: "For CLI-only headless servers, use `nexa-term-host`. For a graphical headless desktop, start a GNOME Wayland user session and export XDG_RUNTIME_DIR / DBUS_SESSION_BUS_ADDRESS.".into(),
        };
    }

    if !has_wayland && !p.mutter_rd_available && p.portal_rd_version.is_none() {
        return BrokerChoice::Unsupported {
            reason: "No active Wayland desktop session detected (WAYLAND_DISPLAY unset and no Wayland desktop broker found)".into(),
            fix: "Use `nexa-term-host` for headless CLI servers, or start a graphical Wayland session (GNOME / KDE Plasma 6 / headless gnome-shell).".into(),
        };
    }

    if p.unattended {
        if p.mutter_rd_available && !p.in_sandbox {
            return BrokerChoice::MutterDirect;
        }
        return BrokerChoice::Unsupported {
            reason: "`--consent unattended` cannot use xdg-desktop-portal (portal requires interactive consent dialogs and would block headless startup)".into(),
            fix: "Run inside a headless/active GNOME Mutter session where `org.gnome.Mutter.RemoteDesktop` is available (not sandboxed), or omit `--consent unattended` on interactive desktops.".into(),
        };
    }

    let portal_v2 = p.portal_rd_version.is_some_and(|v| v >= 2);

    if p.in_sandbox {
        if portal_v2 {
            return BrokerChoice::Portal;
        }
        return BrokerChoice::Unsupported {
            reason: format!(
                "Sandboxed (Flatpak/Snap) session requires org.freedesktop.portal.RemoteDesktop v2 (found {:?})",
                p.portal_rd_version
            ),
            fix: "Update xdg-desktop-portal and your desktop portal backend (xdg-desktop-portal-gnome or xdg-desktop-portal-kde) to a version supporting RemoteDesktop v2 + ConnectToEIS.".into(),
        };
    }

    if p.use_virtual_monitor && p.mutter_rd_available {
        return BrokerChoice::MutterDirect;
    }

    if portal_v2 {
        return BrokerChoice::Portal;
    }

    if p.mutter_rd_available {
        return BrokerChoice::MutterDirect;
    }

    BrokerChoice::Unsupported {
        reason: match p.portal_rd_version {
            Some(v) => format!(
                "Desktop portal RemoteDesktop version {v} is too old (version >= 2 with ConnectToEIS required) and Mutter RemoteDesktop is unavailable"
            ),
            None => "No supported Wayland RemoteDesktop broker found (neither xdg-desktop-portal RemoteDesktop v2 nor GNOME Mutter RemoteDesktop)".into(),
        },
        fix: "Install and enable xdg-desktop-portal with xdg-desktop-portal-gnome (GNOME) or xdg-desktop-portal-kde (KDE Plasma 6). Tiling Wayland compositors (Hyprland/Sway/Niri/COSMIC) are planned for Phase 3 via ExtWaylandBroker.".into(),
    }
}

/// Probes the live Linux session environment over D-Bus without opening any screen-cast
/// or triggering any permission dialog.
pub fn probe_live(config: &BrokerConfig) -> BrokerProbe {
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let in_sandbox = Path::new("/.flatpak-info").exists()
        || std::env::var_os("FLATPAK_ID").is_some()
        || std::env::var_os("SNAP").is_some();

    let mut probe = BrokerProbe {
        session_type,
        wayland_display,
        dbus_available: false,
        in_sandbox,
        portal_rd_version: None,
        mutter_rd_available: false,
        unattended: config.unattended,
        use_virtual_monitor: config.use_virtual_monitor,
    };

    let Ok(conn) = Connection::session() else {
        return probe;
    };
    probe.dbus_available = true;

    if let Ok(p) = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
    ) && let Ok(ver) = p.get_property::<u32>("version")
    {
        probe.portal_rd_version = Some(ver);
    }

    if !in_sandbox
        && let Ok(p) = Proxy::new(
            &conn,
            "org.gnome.Mutter.RemoteDesktop",
            "/org/gnome/Mutter/RemoteDesktop",
            "org.gnome.Mutter.RemoteDesktop",
        )
        && p.get_property::<u32>("SupportedDeviceTypes").is_ok()
    {
        probe.mutter_rd_available = true;
    }

    probe
}

/// Selects and instantiates the appropriate [`SessionBroker`] for this Linux host.
/// Honors `NEXA_LINUX_BROKER=mutter|portal` override for deterministic testing.
pub fn open_broker(config: BrokerConfig) -> Result<Arc<dyn SessionBroker>> {
    if let Ok(forced) = std::env::var("NEXA_LINUX_BROKER") {
        match forced.trim().to_ascii_lowercase().as_str() {
            "mutter" | "mutter-direct" => {
                return Ok(MutterDirectBroker::new(config.use_virtual_monitor));
            }
            "portal" | "xdg-desktop-portal" => {
                if config.unattended {
                    return Err(MediaError::Unsupported(
                        "PortalBroker is not allowed under --consent unattended",
                    ));
                }
                return Ok(PortalBroker::new(config)?);
            }
            _ => {}
        }
    }

    let probe = probe_live(&config);
    match select_broker_kind(&probe) {
        BrokerChoice::MutterDirect => Ok(MutterDirectBroker::new(config.use_virtual_monitor)),
        BrokerChoice::Portal => Ok(PortalBroker::new(config)?),
        BrokerChoice::Unsupported { reason, fix } => {
            Err(MediaError::Other(format!("{reason}. {fix}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_fails_fast_with_wayland_guidance() {
        let choice = select_broker_kind(&BrokerProbe {
            session_type: Some("x11".into()),
            wayland_display: None,
            dbus_available: true,
            ..Default::default()
        });
        match choice {
            BrokerChoice::Unsupported { reason, fix } => {
                assert!(reason.contains("X11"));
                assert!(fix.contains("Wayland"));
            }
            other => panic!("expected Unsupported on X11, got {other:?}"),
        }
    }

    #[test]
    fn cli_only_fails_fast_pointing_to_term_host() {
        let choice = select_broker_kind(&BrokerProbe {
            dbus_available: false,
            ..Default::default()
        });
        match choice {
            BrokerChoice::Unsupported { fix, .. } => {
                assert!(fix.contains("nexa-term-host"));
            }
            other => panic!("expected Unsupported on CLI-only, got {other:?}"),
        }
    }

    #[test]
    fn unattended_uses_mutter_and_refuses_portal() {
        // Headless GNOME with Mutter available -> MutterDirect even if portal v2 is present.
        let ok = select_broker_kind(&BrokerProbe {
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            portal_rd_version: Some(2),
            mutter_rd_available: true,
            unattended: true,
            ..Default::default()
        });
        assert_eq!(ok, BrokerChoice::MutterDirect);

        // KDE / portal-only with --consent unattended -> MUST refuse PortalBroker.
        let refused = select_broker_kind(&BrokerProbe {
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            portal_rd_version: Some(2),
            mutter_rd_available: false,
            unattended: true,
            ..Default::default()
        });
        match refused {
            BrokerChoice::Unsupported { reason, .. } => {
                assert!(reason.contains("unattended"));
                assert!(reason.contains("portal"));
            }
            other => panic!("unattended must reject PortalBroker, got {other:?}"),
        }
    }

    #[test]
    fn interactive_gnome_and_kde_prefer_portal_v2() {
        let gnome = select_broker_kind(&BrokerProbe {
            session_type: Some("wayland".into()),
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            portal_rd_version: Some(2),
            mutter_rd_available: true,
            unattended: false,
            ..Default::default()
        });
        assert_eq!(gnome, BrokerChoice::Portal);

        let kde = select_broker_kind(&BrokerProbe {
            session_type: Some("wayland".into()),
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            portal_rd_version: Some(2),
            mutter_rd_available: false,
            unattended: false,
            ..Default::default()
        });
        assert_eq!(kde, BrokerChoice::Portal);
    }

    #[test]
    fn sandbox_never_falls_back_to_mutter() {
        let sandbox_ok = select_broker_kind(&BrokerProbe {
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            in_sandbox: true,
            portal_rd_version: Some(2),
            mutter_rd_available: true,
            use_virtual_monitor: true,
            ..Default::default()
        });
        assert_eq!(sandbox_ok, BrokerChoice::Portal);

        let sandbox_old = select_broker_kind(&BrokerProbe {
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            in_sandbox: true,
            portal_rd_version: Some(1),
            mutter_rd_available: true,
            ..Default::default()
        });
        assert!(matches!(sandbox_old, BrokerChoice::Unsupported { .. }));
    }

    #[test]
    fn virtual_monitor_selects_mutter_outside_sandbox() {
        let choice = select_broker_kind(&BrokerProbe {
            wayland_display: Some("wayland-0".into()),
            dbus_available: true,
            portal_rd_version: Some(2),
            mutter_rd_available: true,
            use_virtual_monitor: true,
            ..Default::default()
        });
        assert_eq!(choice, BrokerChoice::MutterDirect);
    }
}
