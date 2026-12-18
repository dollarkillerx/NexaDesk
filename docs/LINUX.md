# Linux Desktop Host (`nexa-agent`)

`nexa-agent` supports Linux Wayland desktops (GNOME Shell / Mutter) alongside macOS and
Windows, implementing the same [`Platform`](../crates/nexa-agent/src/lib.rs) boundary with
no cross-crate coupling between `nexa-media`, `nexa-input`, and `nexa-clip`.

## Architecture

| Subsystem | Implementation | Location |
|---|---|---|
| Session lifecycle & monitors | Process-level `LinuxDesktopSession` (`org.gnome.Mutter.RemoteDesktop`, `ScreenCast`, `DisplayConfig`) on a dedicated non-Tokio `mutter-dbus` thread | `crates/nexa-media/src/linux/mutter.rs` |
| Screen capture | PipeWire (`pipewire` 0.10) shared via `nexa_media::fanout::Fanout`, `cursor-mode = 2` (Metadata) with per-stream damage tracking & software cursor compositing | `crates/nexa-media/src/linux/pipewire.rs` |
| Hardware video encode | Runtime `dlopen` NVIDIA NVENC (`libcuda.so.1` + `libnvidia-encode.so.1`) supporting H.264 4:2:0, HEVC 4:2:0, HEVC 4:4:4 (`NV_ENC_BUFFER_FORMAT_ARGB`), dirty-row upload, dynamic bitrate reconfigure, and `NvEncInvalidateRefFrames` (RFI) | `crates/nexa-media/src/linux/nvenc.rs`, `nvenc_shim.c` |
| Input injection | Pure-Rust `reis` 0.7 EIS client (`RemoteDesktop.Session.ConnectToEIS`) with `ei_keyboard`, `ei_pointer_absolute`, `ei_pointer`, `ei_button`, `ei_scroll`, `ei_text`, and held-key watchdog | `crates/nexa-input/src/platform/linux/mod.rs` |
| Keymaps | Complete HID <-> Linux evdev table (`keytable.rs`) and `macos->linux` (terminal-aware), `windows->linux`, `linux->*` rules | `crates/nexa-input/src/keytable.rs`, `default_keymap.toml` |
| Clipboard | Mutter `RemoteDesktop.Session` Selection D-Bus bridge (`SelectionOwnerChanged`, `SelectionTransfer`, `SelectionRead`/`Write`) | `crates/nexa-clip/src/platform/linux.rs` |
| System audio | PipeWire audio monitor capture (48 kHz stereo `f32`) + `nexa-opus` (10 ms frames) | `crates/nexa-media/src/linux/audio.rs` |
| Browser WebRTC | `str0m` 0.25 with automatic HEVC (H.265) / H.264 video negotiation, Opus desktop audio track, epoch-synchronized progressive 4:4:4 lossless PNG tile refinement (`refine` DataChannel + `<canvas>` overlay), app-limited BWE decay freeze, `ModeChanged` geometry resync, and bounded `--web-udp-range` | `crates/nexa-web/src/{rtc.rs,media.rs,refine.rs,session.rs}`, `crates/nexa-web-page/web/refine.js` |
| Apple 4:4:4 decode | Embedded 160x128 HEVC Main 4:4:4 Annex-B vertical-stripe fixture (`hevc444_fixture.bin`), hardware-required `444v` probe with chroma-contrast verification, iOS dynamic `444v`/`420v` output, and `PROBE_VERSION = 2` cache invalidation | `crates/nexa-media/src/macos/{mod.rs,bitstream.rs,decoder.rs,caps.rs,decode_caps.rs}` |

## Headless & Unattended Mode

Headless Linux servers without an interactive tray can run with `--consent unattended`:

```bash
nexa-agent set-password   # reads fixed password from stdin (Argon2id verifier stored 0600)
nexa-agent \
  --listen <ip>:47800 \
  --web <ip>:47801 \
  --web-udp-range 47802-47809 \
  --consent unattended
```

Security invariants in `--consent unattended`:
- Requires a fixed host password (`set-password`); startup fails closed if unset.
- Refuses one-time codes (`code_asks = true`) and unverified device-ID requests.
- Disables automatic browser shell (`terminal`) grants on password login.

By default, Linux attaches to the active Mutter monitor via `RecordMonitor` (avoiding any
conflict with existing headless virtual monitors such as `gnome-remote-desktop`). Pass
`--virtual-monitor` only when `nexa-agent` should create its own Mutter `RecordVirtual`
display.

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
