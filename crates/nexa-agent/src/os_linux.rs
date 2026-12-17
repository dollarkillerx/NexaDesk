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
use nexa_wire::control::{Caps, Os};

pub const OS: Os = Os::Linux;

static USE_VIRTUAL_MONITOR: OnceLock<bool> = OnceLock::new();

pub fn set_virtual_monitor(enabled: bool) {
    let _ = USE_VIRTUAL_MONITOR.set(enabled);
}

pub fn use_virtual_monitor() -> bool {
    USE_VIRTUAL_MONITOR.get().copied().unwrap_or(false)
}

pub fn password_store() -> Box<dyn KeyStore> {
    let dir = default_data_dir().unwrap_or_else(|_| PathBuf::from("."));
    Box::new(FileKeyStore::new(dir.join("host-password")))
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
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && std::env::var_os("XDG_RUNTIME_DIR").is_none()
    {
        return Err(
            "no user D-Bus session (set XDG_RUNTIME_DIR / DBUS_SESSION_BUS_ADDRESS)".into(),
        );
    }
    Ok(())
}

pub fn caps() -> Caps {
    let caps = nexa_media::linux::caps();
    if caps.encode.is_empty() {
        eprintln!("nexa-agent: warning: no hardware video encoder passed probe");
    } else {
        eprintln!(
            "nexa-agent: Linux video encoder ready ({} codec profiles, rfi={}, max_fps={})",
            caps.encode.len(),
            caps.rfi,
            caps.max_fps
        );
    }
    caps
}

pub fn platform() -> Arc<dyn Platform> {
    Arc::new(crate::real::RealPlatform::new(use_virtual_monitor()))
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
