//! Standards-based Wayland session broker (`ExtWaylandBroker`) for modern tiling
//! and standalone Wayland compositors (Hyprland, Sway, Niri, COSMIC, LabWC / wlroots 0.19+).
//!
//! Uses only standardized, non-fragmented protocols — zero legacy `wlr-*` bindings
//! and zero `/dev/uinput`:
//! - **Screen capture**: `ext-image-copy-capture-v1` + `ext-image-capture-source-v1`
//! - **Clipboard**: `ext-data-control-v1` (optional; degrades cleanly to `ClipboardChannel::None`)
//! - **Input**: standard `libei` / EIS via `LIBEI_SOCKET` (optional; if unset, honest view-only)
//! - **Output geometry**: `wl_output` + `zxdg_output_manager_v1`

use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use super::{
    BrokerKind, ClipboardChannel, LinuxDisplay, SessionBroker, StreamBackend, StreamTarget,
};
use crate::{MediaError, Result};

/// Snapshot of standardized `ext-*` Wayland globals advertised by the active compositor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtWaylandProbe {
    pub connected: bool,
    pub has_image_copy_capture: bool,
    pub has_output_capture_source: bool,
    pub has_data_control: bool,
    pub has_xdg_output: bool,
    pub output_count: usize,
    pub libei_socket: Option<PathBuf>,
}

impl ExtWaylandProbe {
    pub fn capture_available(&self) -> bool {
        self.connected && self.has_image_copy_capture && self.has_output_capture_source
    }
}

/// Connects to a Wayland display socket using either an explicit display name/path
/// or the standard `WAYLAND_DISPLAY` + `XDG_RUNTIME_DIR` environment variables.
pub fn connect_wayland(display_override: Option<&str>) -> Result<Connection> {
    if let Some(name) = display_override.filter(|s| !s.trim().is_empty()) {
        let path = resolve_runtime_socket(name)?;
        let stream = UnixStream::connect(&path).map_err(|e| {
            MediaError::Other(format!(
                "connect Wayland display socket `{}`: {e}",
                path.display()
            ))
        })?;
        return Connection::from_socket(stream)
            .map_err(|e| MediaError::Other(format!("Wayland handshake failed: {e}")));
    }
    Connection::connect_to_env()
        .map_err(|e| MediaError::Other(format!("connect Wayland display from env: {e}")))
}

fn resolve_runtime_socket(name_or_path: &str) -> Result<PathBuf> {
    let p = Path::new(name_or_path);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            MediaError::Other(format!(
                "cannot resolve relative socket `{name_or_path}`: XDG_RUNTIME_DIR is unset"
            ))
        })?;
    Ok(PathBuf::from(runtime).join(p))
}

/// Resolves the official `LIBEI_SOCKET` convention (`$LIBEI_SOCKET` absolute, or
/// `$XDG_RUNTIME_DIR/$LIBEI_SOCKET`) and verifies that the target exists as a Unix socket.
pub fn resolve_libei_socket() -> Option<PathBuf> {
    let raw = std::env::var("LIBEI_SOCKET").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = resolve_runtime_socket(trimmed).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    if meta.file_type().is_socket() {
        Some(path)
    } else {
        None
    }
}

#[derive(Default)]
struct GlobalProbeState {
    has_image_copy_capture: bool,
    has_output_capture_source: bool,
    has_data_control: bool,
    has_xdg_output: bool,
    output_count: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for GlobalProbeState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            match interface.as_str() {
                "ext_image_copy_capture_manager_v1" => state.has_image_copy_capture = true,
                "ext_output_image_capture_source_manager_v1" => {
                    state.has_output_capture_source = true;
                }
                "ext_data_control_manager_v1" => state.has_data_control = true,
                "zxdg_output_manager_v1" => state.has_xdg_output = true,
                "wl_output" => state.output_count += 1,
                _ => {}
            }
        }
    }
}

/// Probes the live Wayland display for standardized `ext-*` capture & clipboard globals
/// without triggering any permission dialog or opening any capture stream.
pub fn probe_ext_wayland(display_override: Option<&str>) -> ExtWaylandProbe {
    let libei_socket = resolve_libei_socket();
    let Ok(conn) = connect_wayland(display_override) else {
        return ExtWaylandProbe {
            libei_socket,
            ..Default::default()
        };
    };

    let mut queue = conn.new_event_queue::<GlobalProbeState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = GlobalProbeState::default();
    if queue.roundtrip(&mut state).is_err() {
        return ExtWaylandProbe {
            libei_socket,
            ..Default::default()
        };
    }

    ExtWaylandProbe {
        connected: true,
        has_image_copy_capture: state.has_image_copy_capture,
        has_output_capture_source: state.has_output_capture_source,
        has_data_control: state.has_data_control,
        has_xdg_output: state.has_xdg_output,
        output_count: state.output_count,
        libei_socket,
    }
}

struct RawOutputInfo {
    global_name: u32,
    wl_output: Option<wl_output::WlOutput>,
    name: String,
    description: String,
    mode_w: u32,
    mode_h: u32,
    refresh_mhz: i32,
    scale: i32,
    transform: wl_output::Transform,
    wl_x: i32,
    wl_y: i32,
    xdg_pos: Option<(i32, i32)>,
    xdg_size: Option<(i32, i32)>,
}

impl Default for RawOutputInfo {
    fn default() -> Self {
        Self {
            global_name: 0,
            wl_output: None,
            name: String::new(),
            description: String::new(),
            mode_w: 0,
            mode_h: 0,
            refresh_mhz: 0,
            scale: 1,
            transform: wl_output::Transform::Normal,
            wl_x: 0,
            wl_y: 0,
            xdg_pos: None,
            xdg_size: None,
        }
    }
}

#[derive(Default)]
struct OutputEnumState {
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<RawOutputInfo>,
    xdg_outputs: Vec<zxdg_output_v1::ZxdgOutputV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for OutputEnumState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => {
                    let idx = state.outputs.len();
                    let bound = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(4),
                        qh,
                        idx,
                    );
                    state.outputs.push(RawOutputInfo {
                        global_name: name,
                        wl_output: Some(bound),
                        scale: 1,
                        transform: wl_output::Transform::Normal,
                        ..Default::default()
                    });
                }
                "zxdg_output_manager_v1" => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.xdg_mgr = Some(mgr);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for OutputEnumState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                out.wl_x = x;
                out.wl_y = y;
                if let WEnum::Value(t) = transform {
                    out.transform = t;
                }
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let is_current = match flags {
                    WEnum::Value(f) => f.contains(wl_output::Mode::Current),
                    WEnum::Unknown(bits) => (bits & 1) != 0,
                };
                if is_current || (out.mode_w == 0 && width > 0 && height > 0) {
                    out.mode_w = width.max(0) as u32;
                    out.mode_h = height.max(0) as u32;
                    out.refresh_mhz = refresh;
                }
            }
            wl_output::Event::Scale { factor } => {
                out.scale = factor.max(1);
            }
            wl_output::Event::Name { name } if !name.is_empty() => {
                out.name = name;
            }
            wl_output::Event::Description { description } if !description.is_empty() => {
                out.description = description;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for OutputEnumState {
    fn event(
        _state: &mut Self,
        _proxy: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _event: zxdg_output_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for OutputEnumState {
    fn event(
        state: &mut Self,
        _proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                out.xdg_pos = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                out.xdg_size = Some((width, height));
            }
            zxdg_output_v1::Event::Name { name } if out.name.is_empty() && !name.is_empty() => {
                out.name = name;
            }
            zxdg_output_v1::Event::Description { description }
                if out.description.is_empty() && !description.is_empty() =>
            {
                out.description = description;
            }
            _ => {}
        }
    }
}

fn is_quarter_turn(t: wl_output::Transform) -> bool {
    matches!(
        t,
        wl_output::Transform::_90
            | wl_output::Transform::_270
            | wl_output::Transform::Flipped90
            | wl_output::Transform::Flipped270
    )
}

fn build_linux_displays(outputs: &[RawOutputInfo]) -> Vec<LinuxDisplay> {
    outputs
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let (raw_w, raw_h) = if o.mode_w > 0 && o.mode_h > 0 {
                (o.mode_w, o.mode_h)
            } else {
                (1920, 1080)
            };
            let (pix_w, pix_h) = if is_quarter_turn(o.transform) {
                (raw_h, raw_w)
            } else {
                (raw_w, raw_h)
            };
            let (ox, oy) = o.xdg_pos.unwrap_or((o.wl_x, o.wl_y));
            let scale = if let Some((lw, _)) = o.xdg_size {
                if lw > 0 {
                    f64::from(pix_w) / f64::from(lw)
                } else {
                    f64::from(o.scale.max(1))
                }
            } else {
                f64::from(o.scale.max(1))
            };
            let (lw, lh) = o
                .xdg_size
                .map(|(w, h)| (f64::from(w), f64::from(h)))
                .unwrap_or_else(|| (f64::from(pix_w) / scale, f64::from(pix_h) / scale));
            let refresh_hz = if o.refresh_mhz > 0 {
                ((o.refresh_mhz + 500) / 1000).clamp(1, 360) as u32
            } else {
                60
            };
            let connector = if !o.name.is_empty() {
                o.name.clone()
            } else {
                format!("wl-output-{}", o.global_name)
            };
            let name = if !o.description.is_empty() {
                format!("{connector} ({})", o.description)
            } else {
                connector.clone()
            };
            LinuxDisplay {
                display_id: (i as u32) + 1,
                connector: connector.clone(),
                name,
                origin_points: (f64::from(ox), f64::from(oy)),
                size_points: (lw, lh),
                size_pixels: (pix_w, pix_h),
                scale,
                refresh_hz,
                primary: i == 0,
                resizable: false,
                mapping_id: connector,
            }
        })
        .collect()
}

/// Standards-based Wayland broker for Hyprland, Sway, Niri, COSMIC, and other
/// compositors implementing `ext-image-copy-capture-v1`.
pub struct ExtWaylandBroker {
    wayland_display: Option<String>,
    data_control_available: bool,
}

impl ExtWaylandBroker {
    pub fn new() -> Result<Arc<Self>> {
        let display = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self::with_display(display)
    }

    pub fn with_display(wayland_display: Option<String>) -> Result<Arc<Self>> {
        let probe = probe_ext_wayland(wayland_display.as_deref());
        if !probe.capture_available() {
            return Err(MediaError::Unsupported(
                "Wayland compositor does not advertise ext-image-copy-capture-v1 + ext-image-capture-source-v1",
            ));
        }
        Ok(Arc::new(Self {
            wayland_display,
            data_control_available: probe.has_data_control,
        }))
    }
}

impl SessionBroker for ExtWaylandBroker {
    fn kind(&self) -> BrokerKind {
        BrokerKind::ExtWayland
    }

    fn displays(&self) -> Result<Vec<LinuxDisplay>> {
        let conn = connect_wayland(self.wayland_display.as_deref())?;
        let mut queue = conn.new_event_queue::<OutputEnumState>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());

        let mut state = OutputEnumState::default();
        queue
            .roundtrip(&mut state)
            .map_err(|e| MediaError::Other(format!("Wayland output discovery roundtrip: {e}")))?;

        if let Some(mgr) = state.xdg_mgr.clone() {
            for (idx, out) in state.outputs.iter().enumerate() {
                if let Some(ref wl_out) = out.wl_output {
                    state.xdg_outputs.push(mgr.get_xdg_output(wl_out, &qh, idx));
                }
            }
        }
        queue
            .roundtrip(&mut state)
            .map_err(|e| MediaError::Other(format!("Wayland output property roundtrip: {e}")))?;

        Ok(build_linux_displays(&state.outputs))
    }

    fn ensure_stream(&self, display_id: u32) -> Result<StreamTarget> {
        let displays = self.displays()?;
        let disp = if display_id == 0 {
            displays
                .iter()
                .find(|d| d.primary)
                .or_else(|| displays.first())
        } else {
            displays
                .iter()
                .find(|d| d.display_id == display_id)
                .or_else(|| displays.first())
        }
        .ok_or_else(|| MediaError::Other("no Wayland wl_output available to capture".into()))?;

        Ok(StreamTarget {
            backend: StreamBackend::ExtWayland {
                wayland_display: self.wayland_display.clone(),
                output_name: disp.connector.clone(),
            },
            mapping_id: disp.mapping_id.clone(),
            connector: disp.connector.clone(),
            width: disp.size_pixels.0,
            height: disp.size_pixels.1,
        })
    }

    fn connect_eis(&self) -> Result<OwnedFd> {
        let Some(path) = resolve_libei_socket() else {
            return Err(MediaError::Unavailable(
                "LIBEI_SOCKET is not set or does not point to an EIS Unix socket (running view-only on ExtWaylandBroker)".into(),
            ));
        };
        let stream = UnixStream::connect(&path).map_err(|e| {
            MediaError::Unavailable(format!(
                "connect LIBEI_SOCKET `{}` failed: {e}",
                path.display()
            ))
        })?;
        Ok(OwnedFd::from(stream))
    }

    fn clipboard_channel(&self) -> Result<ClipboardChannel> {
        if self.data_control_available {
            Ok(ClipboardChannel::ExtDataControl {
                wayland_display: self.wayland_display.clone(),
            })
        } else {
            Ok(ClipboardChannel::None)
        }
    }

    fn shutdown(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_displays_respects_rotation_and_xdg_fractional_scale() {
        let raw = vec![
            RawOutputInfo {
                global_name: 10,
                wl_output: None,
                name: "DP-1".into(),
                description: "Dell U2723QE".into(),
                mode_w: 3840,
                mode_h: 2160,
                refresh_mhz: 59997,
                scale: 2,
                transform: wl_output::Transform::Normal,
                wl_x: 0,
                wl_y: 0,
                xdg_pos: Some((0, 0)),
                xdg_size: Some((2560, 1440)), // 150% fractional scale
            },
            RawOutputInfo {
                global_name: 11,
                wl_output: None,
                name: "HDMI-A-1".into(),
                description: String::new(),
                mode_w: 2560,
                mode_h: 1440,
                refresh_mhz: 120000,
                scale: 1,
                transform: wl_output::Transform::_90, // Portrait rotation swaps pixels
                wl_x: 2560,
                wl_y: 0,
                xdg_pos: Some((2560, 0)),
                xdg_size: Some((1440, 2560)),
            },
        ];

        let out = build_linux_displays(&raw);
        assert_eq!(out.len(), 2);

        assert_eq!(out[0].display_id, 1);
        assert_eq!(out[0].connector, "DP-1");
        assert_eq!(out[0].size_pixels, (3840, 2160));
        assert_eq!(out[0].size_points, (2560.0, 1440.0));
        assert!((out[0].scale - 1.5).abs() < 1e-6);
        assert_eq!(out[0].refresh_hz, 60);
        assert!(out[0].primary);

        assert_eq!(out[1].display_id, 2);
        assert_eq!(out[1].connector, "HDMI-A-1");
        assert_eq!(out[1].size_pixels, (1440, 2560));
        assert_eq!(out[1].origin_points, (2560.0, 0.0));
        assert_eq!(out[1].refresh_hz, 120);
        assert!(!out[1].primary);
    }

    #[test]
    fn resolve_runtime_socket_handles_absolute_path() {
        let p = resolve_runtime_socket("/run/user/1000/wayland-1").unwrap();
        assert_eq!(p, PathBuf::from("/run/user/1000/wayland-1"));
    }

    #[test]
    fn libei_socket_connects_to_real_unix_socket() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("eis-0");
        let _listener = UnixListener::bind(&sock).unwrap();
        let meta = std::fs::metadata(&sock).unwrap();
        assert!(meta.file_type().is_socket());
        let stream = UnixStream::connect(&sock).unwrap();
        let _fd = OwnedFd::from(stream);
    }
}
