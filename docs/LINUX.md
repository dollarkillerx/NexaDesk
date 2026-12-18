# Linux Desktop Host (`nexa-agent`)

`nexa-agent` supports modern Linux Wayland desktops (interactive GNOME Wayland, KDE Plasma 6
Wayland, Flatpak/Snap sandboxes, headless GNOME, and tiling Wayland compositors implementing
`ext-image-copy-capture-v1` such as Sway 1.11+/wlroots 0.19+, Hyprland, Niri, COSMIC, and LabWC)
alongside macOS and Windows, implementing the same [`Platform`](../crates/nexa-agent/src/lib.rs)
boundary with strict feature decoupling so `nexa-term-host` builds and runs on minimal CLI-only
servers with **zero `libpipewire` or `libwayland-client` dependency**.

## Modern-Only Support Cutline

| Environment | Broker / Binary | Notes |
|---|---|---|
| Interactive GNOME Wayland & KDE Plasma 6 Wayland | `PortalBroker` (`org.freedesktop.portal.RemoteDesktop` v2 + `ScreenCast` + `Clipboard` + `PersistMode=2`) | Registers fixed `app_id`, rotates & stores single-use `restore_token` (`0600`) on every `Start`, bounded dialog timeout. |
| Headless / `--consent unattended` GNOME | `MutterDirectBroker` (`org.gnome.Mutter.RemoteDesktop` + `ScreenCast` + `DisplayConfig`) | Zero dialogs; `--consent unattended` explicitly rejects `PortalBroker` so headless hosts never hang. |
| Flatpak / Snap Sandbox | `PortalBroker` only | Auto-detected; never accesses private compositor D-Bus. |
| Sway 1.11+ / LabWC 0.9+ (`wlroots 0.19+`) & compositors implementing `ext-image-copy-capture-v1` | `ExtWaylandBroker` (`ext-image-copy-capture-v1` + `ext-data-control-v1` + `LIBEI_SOCKET`) | Pure-Rust Wayland wire client (zero `libwayland-client.so` linkage, zero legacy `wlr-*`, zero `/dev/uinput`); honest view-only mode if `LIBEI_SOCKET` is absent. Compositors without `ext-image-copy-capture-v1` yet (e.g. Niri 26.04, which advertises `ext-data-control-v1` + `xdg-output` and uses `xdg-desktop-portal-gnome` for capture) route through `PortalBroker` when RemoteDesktop v2 is available. |
| CLI-Only Headless Server | `nexa-term-host` | Zero PipeWire/Wayland runtime deps; `nexa-term-host doctor` runs PipeWire-free host checks. |
| X11 (Xorg) | Unsupported | Fails fast with Wayland switch guidance. |

## Architecture

| Subsystem | Implementation | Location |
|---|---|---|
| Session brokers | Unified `SessionBroker` trait (`PortalBroker` + `MutterDirectBroker` + `ExtWaylandBroker`), deterministic `select_broker_kind`, rotating `restore_token` (`FileKeyStore` `0600`) | `crates/nexa-media/src/linux/broker/{mod.rs,mutter.rs,portal.rs,ext_wayland.rs}` |
| Screen capture | PipeWire (`pipewire` 0.10) and pure-Rust Wayland `ext-image-copy-capture-v1` (`wl_shm` + damage rects) unified behind `Fanout`, bounded `FramePool`, monotonic `seq` 3-way damage rule, per-Feed cursor dirty rects, and safe in-callback `SPA_META_SyncTimeline` + `EGL_PLATFORM_DEVICE_EXT`/`cuGraphicsEGLRegisterImage` DMA-BUF zero-copy into owned `GpuSurfaceOps` (with Optimus hybrid-GPU mismatch lock to MemFd) | `crates/nexa-media/src/linux/{pipewire.rs,ext_capture.rs,dmabuf.rs,dmabuf_shim.c}`, `crates/nexa-media/src/frame.rs` |
| Video encode registry | `EncoderRegistry` 1-frame real probe + Linux `caps.json` cache (`render_node_pci`, `selected_cuda_pci`, driver/VA vendor, `PROBE_VERSION=3`): (1) `dlopen` NVIDIA NVENC (`HEVC 4:4:4/4:2:0`, `H.264`, RFI, PCI selection, zero-copy `CUdeviceptr` encode); (2) `dlopen` VA-API (`libva.so.2` + `libva-drm.so.2`: Intel `iHD` / AMD `radeonsi` H.264 + HEVC Main + Intel HEVC 4:4:4, 4-slot self-managed DPB RFI, VPP BGRA→NV12/AYUV, `DRM_PRIME_2` DMA-BUF import); (3) BSD-2-Clause `OpenH264Encoder` CPU fallback (`H.264 4:2:0` @ 1080p30 + LTR); plus zero-link `dlopen("libvulkan.so.1")` Vulkan Video encode readiness probe in `doctor` | `crates/nexa-media/src/linux/encode/{mod.rs,nvenc.rs,vaapi.rs,vaapi_headers.rs,openh264.rs,vulkan_probe.rs}`, `nvenc_shim.c`, `vaapi_shim.c` |
| Input injection | Pure-Rust `reis` 0.7 EIS client (from Portal/Mutter `ConnectToEIS` or `LIBEI_SOCKET`) with `ei_device` v2 region geometry refinement, `libxkbcommon` reverse keymap lookup (`keysym -> (keycode, level)`), `ei_text` when available, dedicated synthetic clipboard slot for unmappable Unicode/CJK (no auto-`Ctrl+V` clobbering), and honest `input_available()` | `crates/nexa-input/src/platform/linux/mod.rs` |
| Clipboard | Shared-peer D-Bus Selection bridge (Mutter `RemoteDesktop.Session` + `org.freedesktop.portal.Clipboard`) and pure-Rust Wayland `ext-data-control-v1`, non-blocking pipe handling, sensitive MIME suppression (`x-kde-passwordManagerHint` etc.) before read, and isolated synthetic text slot | `crates/nexa-clip/src/platform/{linux.rs,ext_data_control.rs}` |
| System audio | PipeWire audio monitor capture (48 kHz stereo `f32`) + `nexa-opus` (10 ms frames); degrades gracefully to `AudioUnavailable` without blocking video | `crates/nexa-media/src/linux/audio.rs` |
| Diagnostics (`doctor`) | PipeWire-free `nexa_media::preflight` (`/etc/os-release` distro-aware hints, `/dev/dri/renderD*` permissions, `0700`/`0600` storage hygiene with strict zero-secret-read redaction) exposed in `nexa-term-host doctor` and extended with live broker/GPU/audio probes in `nexa-agent doctor` | `crates/nexa-media/src/preflight.rs`, `crates/nexa-agent/src/os_linux.rs` |
| Browser WebRTC | `str0m` 0.25 with automatic HEVC (H.265) / H.264 video negotiation, Opus desktop audio track, epoch-synchronized progressive 4:4:4 lossless PNG tile refinement, and bounded `--web-udp-range` | `crates/nexa-web/src/{rtc.rs,media.rs,refine.rs,session.rs}`, `crates/nexa-web-page/web/refine.js` |

## Diagnostics (`doctor`)

```bash
# PipeWire-free host preflight (works on minimal CLI servers):
nexa-term-host doctor [--data-dir <dir>]

# Full desktop, Wayland broker, GPU encoder, and PipeWire audio diagnostics:
nexa-agent doctor [--data-dir <dir>] [--unattended] [--virtual-monitor]
```

## Headless & Unattended Mode

Headless Linux servers without an interactive tray can run with `--consent unattended`:

```bash
nexa-agent set-password [--data-dir <dir>]   # reads fixed password from stdin (Argon2id verifier stored 0600 in 0700 dir)
nexa-agent \
  --listen <overlay-ip>:47800 \
  --web <overlay-ip>:47801 \
  --web-udp-range 47802-47809 \
  --consent unattended
```

Security invariants in `--consent unattended`:
- Requires a fixed host password (`set-password`); startup fails closed if unset.
- Refuses one-time codes (`code_asks = true`) and unverified device-ID requests.
- Enforces `allow_terminal = false` in `AccessPolicy` across **both** native QUIC (`by_secret`) and browser WebRTC password logins.
- Rejects `PortalBroker` (requires `MutterDirectBroker` on headless GNOME so startup never blocks on an invisible GUI dialog).
- Refuses wildcard (`0.0.0.0` / `[::]`) or public IP binds unless `--allow-public-bind` is explicitly passed.

By default, Linux attaches to the active Mutter monitor via `RecordMonitor` (avoiding any
conflict with existing headless virtual monitors such as `gnome-remote-desktop`). Pass
`--virtual-monitor` only when `nexa-agent` should create its own Mutter `RecordVirtual`
display.

## Environment Overrides (Testing & Multi-GPU)

- `NEXA_LINUX_BROKER=mutter|portal|ext-wayland` — force a specific session broker (`portal` still refused under `--consent unattended`).
- `LIBEI_SOCKET` — Unix socket path (absolute or relative to `$XDG_RUNTIME_DIR`) used by `ExtWaylandBroker` for EIS keyboard/pointer input; if unset, `ExtWaylandBroker` runs in honest view-only mode.
- `NEXA_LINUX_ENCODER=nvenc|vaapi|openh264` — force hardware NVENC, hardware VA-API (Intel/AMD), or CPU OpenH264 software fallback.
- `NEXA_NVENC_PCI=0000:01:00.0` — pin NVENC CUDA device selection to a specific PCI bus ID.
- `NEXA_VAAPI_DEVICE=/dev/dri/renderD128` — pin VA-API to a specific DRM render node.
- `NEXA_LINUX_ZEROCOPY=0` — disable DMA-BUF GPU zero-copy and force `FramePool` MemFd.

## Measured Benchmarks (Hawk: NixOS, GNOME Shell 50.5, RTX 5060 Ti, PipeWire 1.6.6)

### NVENC Hardware Encode (2560x1440, P2 ultra-low-latency, driver 595.71.05)

| Profile | Format | Avg Encode Time | RFI Capable | RFI / P-Frame Ratio |
|---|---|---:|---:|---:|
| H.264 4:2:0 | `NV_ENC_BUFFER_FORMAT_NV12` | 4.32 ms | Yes | 2.68x |
| HEVC 4:2:0 | `NV_ENC_BUFFER_FORMAT_NV12` | 4.34 ms | Yes | 3.00x |
| HEVC 4:4:4 | `NV_ENC_BUFFER_FORMAT_ARGB` | 4.47 ms | Yes | 2.39x |

### Live End-to-End WebRTC (`nexa-agent --web` + `webrtc_live_probe`, 1280x688@60)

- **H.265 (HEVC) + Opus + 4:4:4 Refine**: negotiated `H265/90000` + `opus/48000`, `encode 3.8 ms`, `0 failures`, `0.0 skipped/s`, 597 Opus audio packets and 14 lossless RGB24 `NXRF` refine tiles (431 KB, `refine_epochs=1`, preserved across `IDLE_REFRESH_AFTER` repeats) in ~6 s.
- **H.264 + Opus + 4:4:4 Refine**: negotiated `H264/90000` + `opus/48000`, `encode 3.1 ms`, `0 failures`, `0.0 skipped/s`, 598 Opus audio packets and 15 lossless RGB24 `NXRF` refine tiles (480 KB, `refine_epochs=1`) in ~6 s.

### NVIDIA RTX 5060 Ti Single-GPU EGL-CUDA DMA-BUF Zero-Copy (`1280x720`, `/dev/dri/renderD129`)

- Real NVIDIA GBM `XR24` DMA-BUF → `EGL_PLATFORM_DEVICE_EXT` (`EGL_CUDA_DEVICE_NV`) → `cuGraphicsEGLRegisterImage` (`XR24`/`AR24`) → GPU-to-GPU `cuMemcpy2D` into `OwnedCudaSurface`: **0.38 ms**, with bit-exact 1-shot D→H `readback_bgra()`.
- Zero-copy `NativeImage::Gpu` NVENC encode + `ffmpeg -v error` decode verification:
  - **HEVC 4:4:4**: 2 frames in **4.66 ms**, **0 ffmpeg errors**.
  - **H.264 4:2:0**: 2 frames in **1.84 ms**, **0 ffmpeg errors**.

### Multi-Compositor Live Matrix

- **GNOME Shell 50.5 (`MutterDirectBroker`)**: live verified on Hawk (RTX 5060 Ti NVENC + Intel `iHD 26.1.6` VA-API HEVC 4:4:4/4:2:0/H.264 RFI + WebRTC + bidirectional clipboard) and Falcon (GT 710 `nouveau` automatic `OpenH264` fallback + `nexa-term-host` zero-PipeWire).
- **GNOME `xdg-desktop-portal` 1.20.4 + `xdg-desktop-portal-gnome` 50.0 (`PortalBroker`)**: live verified `Registry.Register` → `CreateSession` → `SelectDevices (PersistMode=2)` → `SelectSources` → `RequestClipboard` → bounded `Start` timeout, plus full isolated `dbus-daemon` E2E with single-use `restore_token` rotation, `OpenPipeWireRemote`, `ConnectToEIS`, and `ClipboardChannel::Portal`.
- **Sway 1.12 & LabWC 0.9.7 (`ExtWaylandBroker`)**: live verified `ext-image-copy-capture-v1` capture → NVENC IDR encode + bidirectional `ext-data-control-v1` clipboard + `x-kde-passwordManagerHint` suppression; EIS `ei_device` v2 fractional-scale regions + `release_all` (keys + buttons) verified over real Unix sockets via `reis::eis`.
