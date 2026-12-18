//! Windows virtual-display detection, mode enumeration, and atomic non-persistent
//! `SetDisplayConfig` resize/restore (Plan H5, M6, R2 #4/#5).
//!
//! Safety invariants:
//! - Never uses `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED` alone. Queries
//!   adapter & target PnP device paths via `DisplayConfigGetDeviceInfo` and checks
//!   `crate::display_mode::is_known_virtual_display`.
//! - Never passes `SDC_SAVE_TO_DATABASE` (or `CDS_UPDATEREGISTRY`), so OS display
//!   mutations are strictly non-persistent across reboots and crash-recoverable via
//!   `DisplayRestoreJournal`.

use std::collections::HashMap;

use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
            SetDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
        Graphics::Gdi::{DEVMODEW, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW},
    },
    core::PCWSTR,
};

use crate::display_mode::{DisplayModeSpec, DisplayRestoreEntry, is_known_virtual_display};

const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = 0xffff_ffff;

/// Enriched CCD metadata per Windows GDI device name (e.g. `DISPLAY1`).
#[derive(Clone, Debug, Default)]
pub struct DisplayCcdMeta {
    pub target_id: u32,
    pub source_id: u32,
    pub resizable: bool,
    pub adapter_path: String,
    pub monitor_path: String,
    pub friendly_name: String,
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Queries active Windows CCD paths and modes.
fn query_active_config() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    for _ in 0..3 {
        // SAFETY: plain output pointers.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if err != ERROR_SUCCESS {
            return Err(format!("GetDisplayConfigBufferSizes: {err:?}"));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: buffers sized by GetDisplayConfigBufferSizes.
        let err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if err == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if err != ERROR_SUCCESS {
            return Err(format!("QueryDisplayConfig: {err:?}"));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
    Err("QueryDisplayConfig: display topology kept changing".into())
}

fn get_source_gdi_name(adapter_id: LUID, source_id: u32) -> Option<String> {
    let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        ..Default::default()
    };
    // SAFETY: properly sized header for DISPLAYCONFIG_SOURCE_DEVICE_NAME.
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if rc != 0 {
        return None;
    }
    let raw = wide_to_string(&req.viewGdiDeviceName);
    Some(raw.trim_start_matches(r"\\.\").to_owned())
}

fn get_adapter_path(adapter_id: LUID) -> String {
    let mut req = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: adapter_id,
            id: 0,
        },
        ..Default::default()
    };
    // SAFETY: properly sized header for DISPLAYCONFIG_ADAPTER_NAME.
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } == 0 {
        wide_to_string(&req.adapterDevicePath)
    } else {
        String::new()
    }
}

fn get_target_names(adapter_id: LUID, target_id: u32) -> (String, String) {
    let mut req = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: adapter_id,
            id: target_id,
        },
        ..Default::default()
    };
    // SAFETY: properly sized header for DISPLAYCONFIG_TARGET_DEVICE_NAME.
    if unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } == 0 {
        (
            wide_to_string(&req.monitorDevicePath),
            wide_to_string(&req.monitorFriendlyDeviceName),
        )
    } else {
        (String::new(), String::new())
    }
}

/// Queries active CCD paths and returns virtual-display allowlist classification keyed
/// by GDI display name (e.g. `DISPLAY1`, `DISPLAY2`).
pub fn query_ccd_metadata() -> HashMap<String, DisplayCcdMeta> {
    let mut out = HashMap::new();
    let Ok((paths, _modes)) = query_active_config() else {
        return out;
    };
    for p in paths {
        let Some(gdi_name) = get_source_gdi_name(p.sourceInfo.adapterId, p.sourceInfo.id) else {
            continue;
        };
        let adapter_path = get_adapter_path(p.targetInfo.adapterId);
        let (monitor_path, friendly_name) =
            get_target_names(p.targetInfo.adapterId, p.targetInfo.id);
        let resizable = is_known_virtual_display(&adapter_path, &monitor_path, &friendly_name);
        out.insert(
            gdi_name,
            DisplayCcdMeta {
                target_id: p.targetInfo.id,
                source_id: p.sourceInfo.id,
                resizable,
                adapter_path,
                monitor_path,
                friendly_name,
            },
        );
    }
    out
}

/// Enumerates all 32-bit display modes supported by `device_name` (e.g. `DISPLAY2` or `\\.\DISPLAY2`).
pub fn enumerate_modes(device_name: &str) -> Vec<DisplayModeSpec> {
    let full = if device_name.starts_with(r"\\.\") {
        device_name.to_owned()
    } else {
        format!(r"\\.\{device_name}")
    };
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut out = Vec::new();
    for idx in 0..1024u32 {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: NUL-terminated wide device name and initialized DEVMODEW.
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(wide.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut dm,
            )
        };
        if !ok.as_bool() {
            break;
        }
        if dm.dmBitsPerPel >= 32 && dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
            let spec = DisplayModeSpec {
                width: dm.dmPelsWidth,
                height: dm.dmPelsHeight,
                refresh_hz: dm.dmDisplayFrequency.max(1),
            };
            if !out.contains(&spec) {
                out.push(spec);
            }
        }
    }
    out
}

/// Desired non-persistent geometry update for one Windows display (matched by GDI name,
/// e.g. `DISPLAY2`).
#[derive(Clone, Debug)]
pub struct DisplayUpdate {
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub pos_x: i32,
    pub pos_y: i32,
}

/// Atomically applies mode and adjacency position updates across one or more Windows
/// displays via `SetDisplayConfig(SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES)`
/// **without** `SDC_SAVE_TO_DATABASE` (strictly non-persistent).
pub fn apply_display_updates_atomic(updates: &[DisplayUpdate]) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    let (mut paths, mut modes) = query_active_config()?;
    let by_name: HashMap<&str, &DisplayUpdate> = updates
        .iter()
        .map(|u| (u.device_name.trim_start_matches(r"\\.\"), u))
        .collect();

    let mut matched = 0usize;
    for path in &mut paths {
        let Some(gdi_name) = get_source_gdi_name(path.sourceInfo.adapterId, path.sourceInfo.id)
        else {
            continue;
        };
        let Some(upd) = by_name.get(gdi_name.as_str()) else {
            continue;
        };
        // SAFETY: union field `modeInfoIdx` is valid when `DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE` is not inspected as split indices.
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        if src_idx >= modes.len()
            || modes[src_idx].infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
        {
            return Err(format!("missing source mode info for {gdi_name}"));
        }
        // SAFETY: verified infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE above.
        let src_mode = unsafe { &mut modes[src_idx].Anonymous.sourceMode };
        let size_changed = src_mode.width != upd.width || src_mode.height != upd.height;
        src_mode.width = upd.width;
        src_mode.height = upd.height;
        src_mode.position.x = upd.pos_x;
        src_mode.position.y = upd.pos_y;
        if size_changed {
            // Let CCD select the matching target signal timing for the new source size.
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        matched += 1;
    }
    if matched == 0 {
        return Err("no matching active CCD path found for display resize".into());
    }

    // SAFETY: valid path and mode arrays returned by QueryDisplayConfig; explicitly omits
    // SDC_SAVE_TO_DATABASE so changes are non-persistent.
    let rc = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    if rc != ERROR_SUCCESS.0 as i32 {
        return Err(format!("SetDisplayConfig failed with Win32 error {rc}"));
    }
    Ok(())
}

/// Replays saved `DisplayRestoreEntry` snapshots atomically to restore pre-session
/// resolution and positions.
pub fn replay_restore_entries(entries: &[DisplayRestoreEntry]) -> Result<(), String> {
    let updates: Vec<DisplayUpdate> = entries
        .iter()
        .map(|e| DisplayUpdate {
            device_name: e.device_name.clone(),
            width: e.width,
            height: e.height,
            pos_x: e.pos_x,
            pos_y: e.pos_y,
        })
        .collect();
    apply_display_updates_atomic(&updates)
}
