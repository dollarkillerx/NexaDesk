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
        Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
        },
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

/// Desired non-persistent geometry update for one Windows display, matched strictly by
/// stable CCD monitor identity (`monitor_path` or verified `(adapter_luid, target_id)`).
#[derive(Clone, Debug)]
pub struct DisplayUpdate {
    pub display_uid: u64,
    pub device_name: String,
    pub monitor_path: String,
    pub adapter_path: String,
    pub adapter_luid: (i32, u32),
    pub target_id: u32,
    pub has_target_id: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    /// When true, verifies virtual-display allowlist or explicit `extra_resizable` opt-in
    /// on the live CCD path before mutating.
    pub require_resizable: bool,
}

fn matches_extra_resizable(
    gdi_name: &str,
    friendly_name: &str,
    monitor_path: &str,
    extra_resizable: &[String],
) -> bool {
    extra_resizable.iter().any(|entry| {
        let e = entry.trim();
        !e.is_empty()
            && (gdi_name.eq_ignore_ascii_case(e)
                || (!friendly_name.is_empty() && friendly_name.eq_ignore_ascii_case(e))
                || (!monitor_path.is_empty() && monitor_path.eq_ignore_ascii_case(e)))
    })
}

fn read_current_mode(gdi_name: &str) -> Option<(u32, u32, u32, i32, i32)> {
    let full = if gdi_name.starts_with(r"\\.\") {
        gdi_name.to_owned()
    } else {
        format!(r"\\.\{gdi_name}")
    };
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: NUL-terminated wide device name and sized DEVMODEW.
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: Anonymous2.dmPosition is populated by EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS).
    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Some((
        dm.dmPelsWidth,
        dm.dmPelsHeight,
        dm.dmDisplayFrequency.max(1),
        pos.x,
        pos.y,
    ))
}

fn path_matches_update(
    path: &DISPLAYCONFIG_PATH_INFO,
    adapter_path: &str,
    monitor_path: &str,
    upd: &DisplayUpdate,
) -> bool {
    if !upd.monitor_path.is_empty() {
        if !monitor_path.eq_ignore_ascii_case(&upd.monitor_path) {
            return false;
        }
        if !upd.adapter_path.is_empty() && !adapter_path.eq_ignore_ascii_case(&upd.adapter_path) {
            return false;
        }
        return true;
    }
    if (upd.has_target_id || upd.target_id != 0)
        && (upd.adapter_luid.0 != 0 || upd.adapter_luid.1 != 0)
    {
        return path.targetInfo.adapterId.HighPart == upd.adapter_luid.0
            && path.targetInfo.adapterId.LowPart == upd.adapter_luid.1
            && path.targetInfo.id == upd.target_id;
    }
    // Never fall back to mutable GDI `\\.\DISPLAYn` names alone: after topology changes a
    // different monitor can reuse the same DISPLAY number. Unverifiable entries stay safely
    // in the journal instead of mutating the wrong monitor.
    false
}

/// Atomically applies mode and adjacency position updates across one or more Windows
/// displays via `SetDisplayConfig(SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES)`
/// **without** `SDC_SAVE_TO_DATABASE` (strictly non-persistent).
///
/// When `require_all` is true (live resize), every update must match a unique active CCD
/// path or nothing is mutated. When `require_all` is false (crash-recovery restore), only
/// currently connected and eligible targets are applied, and each entry's post-apply
/// read-back mode and desktop position are verified against the requested values before
/// reporting it as restored (`exact_match`).
/// Post-apply read-back outcome for one matched Windows display update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppliedDisplayUpdate {
    pub index: usize,
    pub display_uid: u64,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub exact_match: bool,
}

pub fn apply_display_updates_atomic(
    updates: &[DisplayUpdate],
    require_all: bool,
    extra_resizable: &[String],
) -> Result<Vec<AppliedDisplayUpdate>, String> {
    if updates.is_empty() {
        return Ok(Vec::new());
    }
    let (mut paths, mut modes) = query_active_config()?;
    let mut matched_updates: Vec<(usize, String)> = Vec::new();
    let mut matched_indices = vec![false; updates.len()];

    for path in &mut paths {
        let Some(gdi_name) = get_source_gdi_name(path.sourceInfo.adapterId, path.sourceInfo.id)
        else {
            continue;
        };
        let adapter_path = get_adapter_path(path.targetInfo.adapterId);
        let (monitor_path, friendly_name) =
            get_target_names(path.targetInfo.adapterId, path.targetInfo.id);

        let mut matching_idx = None;
        for (idx, upd) in updates.iter().enumerate() {
            if matched_indices[idx] {
                continue;
            }
            if path_matches_update(path, &adapter_path, &monitor_path, upd) {
                if matching_idx.is_some() {
                    return Err(format!("ambiguous CCD target match for {gdi_name}"));
                }
                matching_idx = Some(idx);
            }
        }
        let Some(idx) = matching_idx else {
            continue;
        };
        let upd = &updates[idx];
        let allowed = !upd.require_resizable
            || is_known_virtual_display(&adapter_path, &monitor_path, &friendly_name)
            || matches_extra_resizable(&gdi_name, &friendly_name, &monitor_path, extra_resizable);
        if !allowed {
            if require_all {
                return Err(format!(
                    "target {gdi_name} is not an allowlisted virtual display"
                ));
            }
            continue;
        }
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
        if size_changed || upd.refresh_hz > 0 {
            // Let CCD select the matching target signal timing for the new source size,
            // and hint the desired refresh rate when specified.
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            if upd.refresh_hz > 0 {
                path.targetInfo.refreshRate.Numerator = upd.refresh_hz;
                path.targetInfo.refreshRate.Denominator = 1;
            }
        }
        matched_indices[idx] = true;
        matched_updates.push((idx, gdi_name));
    }

    if require_all && matched_updates.len() != updates.len() {
        return Err(format!(
            "matched only {} of {} requested active CCD paths",
            matched_updates.len(),
            updates.len()
        ));
    }
    if matched_updates.is_empty() {
        return Err("no matching active CCD path found for display update".into());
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

    let mut applied = Vec::with_capacity(matched_updates.len());
    for (idx, gdi_name) in matched_updates {
        let upd = &updates[idx];
        match read_current_mode(&gdi_name) {
            Some((aw, ah, ahz, ax, ay)) => {
                let exact_match = aw == upd.width
                    && ah == upd.height
                    && ax == upd.pos_x
                    && ay == upd.pos_y;
                applied.push(AppliedDisplayUpdate {
                    index: idx,
                    display_uid: upd.display_uid,
                    width: aw,
                    height: ah,
                    refresh_hz: ahz,
                    exact_match,
                });
            }
            None => {
                applied.push(AppliedDisplayUpdate {
                    index: idx,
                    display_uid: upd.display_uid,
                    width: 0,
                    height: 0,
                    refresh_hz: 0,
                    exact_match: false,
                });
            }
        }
    }
    Ok(applied)
}

/// Replays saved `DisplayRestoreEntry` snapshots atomically for currently connected and
/// eligible monitors, returning indices into `entries` whose post-apply read-back mode
/// and desktop position matched the saved pre-session snapshot.
pub fn replay_restore_entries(
    entries: &[DisplayRestoreEntry],
    require_resizable: bool,
    extra_resizable: &[String],
) -> Result<Vec<usize>, String> {
    let updates: Vec<DisplayUpdate> = entries
        .iter()
        .map(|e| DisplayUpdate {
            display_uid: e.display_uid,
            device_name: e.device_name.clone(),
            monitor_path: e.monitor_path.clone(),
            adapter_path: e.adapter_path.clone(),
            adapter_luid: (e.adapter_luid_hi, e.adapter_luid_lo),
            target_id: e.target_id,
            has_target_id: e.has_target_id,
            width: e.width,
            height: e.height,
            refresh_hz: e.refresh_hz,
            pos_x: e.pos_x,
            pos_y: e.pos_y,
            require_resizable,
        })
        .collect();
    let applied = apply_display_updates_atomic(&updates, false, extra_resizable)?;
    Ok(applied
        .into_iter()
        .filter_map(|a| a.exact_match.then_some(a.index))
        .collect())
}
