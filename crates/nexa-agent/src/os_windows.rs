//! What the agent's entry point needs from Windows (docs/WINDOWS.md): secrets in
//! DPAPI-protected files, %APPDATA% for data, physical pixels everywhere, the media
//! capabilities, and a main thread that only waits.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use nexa_agent::{Agent, Platform};
use nexa_auth::{FileKeyStore, KeyStore};
use nexa_wire::control::{Caps, Os};

pub const OS: Os = Os::Windows;

/// The fixed password's Argon2id verifier, encrypted for this Windows user (DPAPI).
pub fn password_store(data_dir: &Path) -> Box<dyn KeyStore> {
    Box::new(FileKeyStore::new(data_dir.join("host-password")))
}

/// This device's key, encrypted for this Windows user (DPAPI).
pub fn device_key_store(data_dir: &Path) -> Box<dyn KeyStore> {
    Box::new(FileKeyStore::new(data_dir.join("device-key")))
}

/// The user's folder: from the environment, or, on a host running as SYSTEM (whose
/// environment is SYSTEM's), the session user's (`nexa_user`).
fn user_folder(folder: nexa_user::Folder, var: &str) -> Result<PathBuf, String> {
    if nexa_user::is_system() {
        return nexa_user::user_folder(folder).map_err(|e| format!("the user's {folder:?}: {e}"));
    }
    std::env::var_os(var)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{var} is not set"))
}

pub fn default_data_dir() -> Result<PathBuf, String> {
    Ok(user_folder(nexa_user::Folder::RoamingAppData, "APPDATA")?.join("NexaDesk"))
}

pub fn default_downloads() -> Result<PathBuf, String> {
    let profile = user_folder(nexa_user::Folder::Profile, "USERPROFILE")?;
    Ok(profile.join("Downloads").join("NexaDesk"))
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "Windows PC".to_owned())
}

/// Names for the browser certificate beyond the addresses: none needed.
pub fn local_names() -> Vec<String> {
    Vec::new()
}

/// Physical pixels everywhere: desktop duplication, the cursor and SendInput agree only
/// when the process is per-monitor DPI aware. And no slowing down (`run_promptly`).
pub fn prepare() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: called once, before any window or display call.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    run_promptly();
}

/// The host has no window and runs in the background, which Windows 11 slows down: it
/// puts such a process in efficiency mode (lower clocks) and ignores its timer requests,
/// so short waits round up to the 15.6 ms tick. Streaming hosts opt out, as this does:
/// no power throttling, 1 ms timers, and above-normal priority, so typing and the
/// picture do not wait behind other programs. The media threads also register with
/// MMCSS (`nexa_media::media_thread`).
fn run_promptly() {
    use windows_sys::Win32::{
        Media::timeBeginPeriod,
        System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess,
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
            ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
        },
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // These two are controlled here, and both off.
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: this process's pseudo handle and a structure of the size given; failures
    // (an older Windows) leave things as they were.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        timeBeginPeriod(1);
        SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
    }
}

/// Nothing to grant on Windows: capture and input need no permission. A process can
/// still not reach the secure desktop (UAC, the lock screen): docs/WINDOWS.md stage 6.
pub fn check_permissions() -> Result<(), String> {
    Ok(())
}

pub fn caps() -> Caps {
    nexa_media::windows::start_sw_probe_async();
    let caps = nexa_media::windows::caps();
    // Which encoder this PC got, for picture problems (docs/WINDOWS.md stage 2).
    if nexa_media::windows::hardware_h264() {
        eprintln!("nexa-agent: video encoder: GPU H.264, up to 4096x2304 at 120 fps");
    } else {
        let p = nexa_media::windows::sw_profile();
        eprintln!(
            "nexa-agent: video encoder: software H.264 (no working GPU encoder), {}",
            p.summary()
        );
    }
    caps
}

pub fn platform() -> Result<Arc<dyn Platform>, String> {
    Ok(Arc::new(crate::real::RealPlatform))
}

/// Resolves on Ctrl+C (or the console closing).
pub async fn stop_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Nothing runs on the main thread: it waits for `quit`.
pub fn main_loop(_agent: &Arc<Agent>, quit: &AtomicBool) {
    while !quit.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
}
