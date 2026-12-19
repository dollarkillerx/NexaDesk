//! Screen capture with DXGI desktop duplication: the display's latest frame as a
//! D3D11 texture. With a hardware encoder it stays on the GPU and becomes NV12 there
//! ([`GpuConverter`]); otherwise it is copied to memory and converted to NV12 at the
//! stream's size on the CPU.
//!
//! DXGI allows one duplication of a display per process: a second `DuplicateOutput`
//! fails with E_INVALIDARG. So every stream of a display (one per viewer, app or
//! browser) reads the same [`Duplication`], pumped by a [`Fanout`] that copies each new
//! desktop into a texture; each [`DxgiCapturer`] scales and converts that on its own, at
//! its own size, frame rate and cursor.
//!
//! Duplication leaves the cursor out; when the stream must carry it (`show_cursor`),
//! it is drawn in from [`WinCursorSource`].

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
            },
            Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
            Dxgi::{
                CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
                IDXGIOutputDuplication, IDXGIResource,
            },
        },
    },
    core::Interface,
};

use super::{
    Display, WinCursorSource,
    gpu::{GpuConverter, Kind, texture},
    power::DisplayAwake,
};
use crate::{
    CaptureConfig, CaptureEvent, CapturedFrame, Capturer, CpuFrame, CursorSample, CursorSource,
    DisplayMode, MediaError, NativeImage, Rect, Result, advance_capture_grid,
    convert::bgra_to_nv12_into,
    fanout::{Fanout, Feed, Source, Update},
};

fn os(what: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |e| MediaError::Os {
        what,
        status: e.code().0,
    }
}

/// Set once the GPU path failed in this process: later captures use the CPU path.
static GPU_FAILED: AtomicBool = AtomicBool::new(false);

/// The one duplication of each display that someone is watching.
static DUPLICATIONS: Fanout<Duplication> = Fanout::new();

/// How often the pump looks for a new desktop. It never waits inside `AcquireNextFrame`:
/// on a device the streams' hardware encoders share, a frame wait of a few milliseconds,
/// over and over, starves the encoder ("stopped asking for frames", seen on an NVIDIA
/// GPU). A look with no wait, then a short sleep, leaves it the device.
const POLL: Duration = Duration::from_millis(2);

/// A display's desktop duplication, run on its fanout's thread.
struct Duplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    /// The display's size, as duplicated.
    mode: (u32, u32),
    /// Whether this host uses a hardware H.264 encoder (keeps frames on GPU and uses
    /// non-blocking `AcquireNextFrame(0)` so shared-device encoders are never starved).
    hw_encoder: bool,
    /// Whether at least one desktop image has been captured yet.
    has_picture: bool,
    /// The last desktop in video memory, used when `hw_encoder` is true.
    latest: Option<Desktop>,
    /// Reusable CPU-readable staging textures for the software-encoder path: the pump
    /// copies directly from DXGI into an unshared slot (`Arc::strong_count == 1`),
    /// avoiding a second `CopyResource` in every stream.
    staging_ring: [Option<Arc<StagingSlot>>; 3],
    /// Taken on the pump's thread, which Windows ties it to.
    awake: Option<DisplayAwake>,
}

// SAFETY: made on one thread, then moved to the pump's and used only there; D3D11
// devices are free-threaded.
unsafe impl Send for Duplication {}

struct StagingSlot {
    texture: ID3D11Texture2D,
    size: (u32, u32),
    format: DXGI_FORMAT,
    /// Serializes `Map`/`Unmap` when multiple streams read the same published snapshot.
    map_lock: Mutex<()>,
}

// SAFETY: D3D11 textures are free-threaded; `map_lock` serializes concurrent `Map` calls
// across viewers, and the pump only writes when `Arc::strong_count == 1`.
unsafe impl Send for StagingSlot {}
unsafe impl Sync for StagingSlot {}

#[derive(Clone)]
enum DesktopTex {
    Target(ID3D11Texture2D),
    Staging(Arc<StagingSlot>),
}

/// A display's last desktop, either in video memory (`Target`) or directly in a
/// CPU-readable staging texture (`Staging`) when no hardware encoder is active.
#[derive(Clone)]
struct Desktop {
    tex: DesktopTex,
    size: (u32, u32),
    acquired_at: Instant,
}

// SAFETY: D3D11 resources are free-threaded. Streams either copy from `Target` through
// the multithread-protected immediate context or map `Staging` under its `map_lock`.
unsafe impl Send for Desktop {}

/// What the streams of a display share: the device its desktops are on, and its size.
struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    mode: (u32, u32),
}

// SAFETY: as for `Desktop`: the device is free-threaded and the context protected.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Duplication {
    /// Duplicates display `index` (`Display::id - 1`).
    fn open(index: u32) -> Result<Self> {
        // The duplication is of the desktop this thread is on: the one receiving input now
        // (a UAC prompt's, when this host runs as SYSTEM; docs/WINDOWS_SERVICE.md §4).
        super::desktop::follow_input_desktop(true);
        // SAFETY: DXGI and D3D11 constructors with valid arguments; every out pointer
        // is a local that lives through the call.
        let (device, context, dup) = unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(os("CreateDXGIFactory1"))?;
            let adapter = factory
                .EnumAdapters1(index >> 8)
                .map_err(os("EnumAdapters1"))?;
            let output = adapter
                .EnumOutputs(index & 0xff)
                .map_err(os("EnumOutputs"))?;
            let output: IDXGIOutput1 = output.cast().map_err(os("IDXGIOutput1"))?;
            let (mut device, mut context) = (None, None);
            // Video support for the GPU path; a device without it still duplicates.
            let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            for attempt in 0..2 {
                let made = D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                );
                match made {
                    Ok(()) => break,
                    Err(_) if attempt == 0 => flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Err(e) => return Err(os("D3D11CreateDevice")(e)),
                }
            }
            let device: ID3D11Device = device.ok_or(MediaError::Other("no D3D11 device".into()))?;
            let context = context.ok_or(MediaError::Other("no D3D11 context".into()))?;
            // The pump, every stream of the display and their hardware encoders' own
            // threads all use this device.
            if let Ok(m) = device.cast::<ID3D11Multithread>() {
                let _ = m.SetMultithreadProtected(true);
            }
            // Duplication and encoding go ahead of other programs' GPU work (a playing
            // video, a busy app), as streaming hosts set it: otherwise frames come late
            // and unevenly. Positive values need SYSTEM's or an administrator's rights;
            // without them it stays as it was.
            if let Ok(d) = device.cast::<IDXGIDevice>() {
                let _ = d.SetGPUThreadPriority(7);
            }
            // E_ACCESSDENIED: a secure desktop (UAC, the lock screen) is up, which only
            // SYSTEM may duplicate. It goes away when the desktop comes back.
            let dup = output.DuplicateOutput(&device).map_err(|e| {
                if e.code() == E_ACCESSDENIED {
                    MediaError::Unavailable(format!(
                        "DuplicateOutput: OS status {} (a secure desktop: UAC or the lock screen)",
                        e.code().0
                    ))
                } else {
                    os("DuplicateOutput")(e)
                }
            })?;
            (device, context, dup)
        };
        // SAFETY: a valid duplication.
        let desc = unsafe { dup.GetDesc() };
        Ok(Self {
            device,
            context,
            dup,
            mode: (desc.ModeDesc.Width, desc.ModeDesc.Height),
            hw_encoder: super::hardware_h264(),
            has_picture: false,
            latest: None,
            staging_ring: [None, None, None],
            awake: None,
        })
    }

    /// Copies a new desktop out of the duplication, for the streams to read.
    fn keep(&mut self, resource: IDXGIResource, acquired_at: Instant) -> Result<Desktop> {
        let frame: ID3D11Texture2D = resource.cast().map_err(os("ID3D11Texture2D"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture.
        unsafe { frame.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        if !self.hw_encoder {
            let slot = self.staging_slot(size, desc.Format)?;
            // SAFETY: a copy between two textures of one size and format; neither
            // `Fanout` nor any stream holds `slot` yet.
            unsafe { self.context.CopyResource(&slot.texture, &frame) };
            self.has_picture = true;
            return Ok(Desktop {
                tex: DesktopTex::Staging(slot),
                size,
                acquired_at,
            });
        }
        let mut latest = match self.latest.take() {
            Some(d) if d.size == size => d,
            // The first desktop, or one of a new size: the streams see a mode change in it.
            _ => Desktop {
                tex: DesktopTex::Target(texture(
                    &self.device,
                    size.0,
                    size.1,
                    desc.Format,
                    Kind::Target,
                )?),
                size,
                acquired_at,
            },
        };
        latest.acquired_at = acquired_at;
        let DesktopTex::Target(ref dst) = latest.tex else {
            unreachable!("hw_encoder duplication only stores Target textures");
        };
        // SAFETY: a copy between two textures of one size and format.
        unsafe { self.context.CopyResource(dst, &frame) };
        self.latest = Some(latest.clone());
        self.has_picture = true;
        Ok(latest)
    }

    /// Picks an unshared staging texture from the ring, or creates a new one if none is
    /// free or the display size/format changed.
    fn staging_slot(&mut self, size: (u32, u32), format: DXGI_FORMAT) -> Result<Arc<StagingSlot>> {
        // Drop stale-sized entries once no reader holds them.
        for slot in &mut self.staging_ring {
            if let Some(s) = slot
                && Arc::strong_count(s) == 1
            {
                if s.size == size && s.format == format {
                    return Ok(Arc::clone(s));
                }
                *slot = None;
            }
        }
        let fresh = Arc::new(StagingSlot {
            texture: texture(&self.device, size.0, size.1, format, Kind::Staging)?,
            size,
            format,
            map_lock: Mutex::new(()),
        });
        for slot in &mut self.staging_ring {
            if slot.is_none() {
                *slot = Some(Arc::clone(&fresh));
                return Ok(fresh);
            }
        }
        Ok(fresh)
    }
}

impl Source for Duplication {
    type Picture = Desktop;
    type Info = Device;
    const DEMAND_DRIVEN: bool = true;

    fn info(&self) -> Device {
        Device {
            device: self.device.clone(),
            context: self.context.clone(),
            mode: self.mode,
        }
    }

    fn acquire(&mut self, timeout: Duration) -> Update<Desktop> {
        // The pump's thread, scheduled as media work (`priority`).
        super::priority::media_thread();
        // The display stays on for as long as anyone watches it.
        self.awake.get_or_insert_with(DisplayAwake::hold);
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // Always poll with 0 ms and sleep outside DXGI (see `POLL`): a non-zero wait in
        // `AcquireNextFrame` holds the multithread-protected D3D11 device lock across the
        // wait and starves streams sharing the device (both hardware encoders and `Map`).
        // SAFETY: valid out pointers; the frame is released below on every path.
        match unsafe { self.dup.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                thread::sleep(timeout.min(POLL));
                return Update::Idle;
            }
            // A mode change, a secure desktop (UAC, lock screen), a full-screen switch.
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Update::Lost,
            Err(e) => return Update::Failed(os("AcquireNextFrame")(e)),
        }
        let acquired_at = Instant::now();
        let update = match resource {
            Some(r) if info.LastPresentTime != 0 || !self.has_picture => self
                .keep(r, acquired_at)
                .map_or_else(Update::Failed, Update::Picture),
            // Only the pointer moved or changed shape: the picture is the last one.
            _ if info.LastMouseUpdateTime != 0 => Update::Pointer,
            // Neither desktop pixels nor mouse updated.
            _ => Update::Idle,
        };
        // SAFETY: the frame acquired above.
        let _ = unsafe { self.dup.ReleaseFrame() };
        update
    }
}

/// One stream of a display: its share of the display's duplication, made into frames
/// at the stream's own size and rate.
pub struct DxgiCapturer {
    feed: Feed<Duplication>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// The display's size and place on the desktop.
    source: (u32, u32),
    origin: (i32, i32),
    /// The stream's size.
    out: (u32, u32),
    interval: Duration,
    next_at: Instant,
    show_cursor: bool,
    cursor: WinCursorSource,
    /// The GPU path, when a hardware encoder will take its frames.
    gpu: Option<GpuConverter>,
    /// Whether a desktop has been received since the capture began.
    got_desktop: bool,
    /// The last frame's pixels, tight BGRA rows: re-sent with the cursor when only it moved.
    pixels: Vec<u8>,
    /// Reusable backup of the clean desktop pixels under the cursor rect (<= 256×256×4)
    /// so cursor blending runs in-place without cloning the full desktop buffer per frame.
    cursor_backup: Vec<u8>,
    /// Last blended cursor identity `(clipped_rect, image_arc_ptr, visible)` for deduping
    /// pointer-only updates when the cursor moved on another monitor or did not change.
    last_cursor: Option<(Option<Rect>, usize, bool)>,
    /// Reusable NV12 buffers so steady-state frames avoid per-frame 3 MB heap allocations
    /// and OS page-fault zeroing.
    cpu_pool: [Option<Arc<CpuFrame>>; 3],
    cpu_slot: usize,
    /// Direct NV12 frame produced in `read` when the stream does not composite a cursor.
    direct_cpu: Option<Arc<CpuFrame>>,
    have_frame: bool,
}

// SAFETY: the D3D11 device and context are free-threaded and multithread-protected; the
// display's other streams and its pump share them, and this stream's own textures are
// used from one thread at a time (`next` takes `&mut self`).
unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    /// `config.display` is a [`Display::id`], 0 meaning the primary display;
    /// `width`/`height` of 0 capture at the display's own size.
    pub fn new(config: CaptureConfig) -> Result<Self> {
        if config.fps == 0 {
            return Err(MediaError::Other("fps must be non-zero".into()));
        }
        let displays = super::displays().map_err(MediaError::Other)?;
        let display: &Display = match config.display {
            0 => displays.first(),
            id => displays.iter().find(|d| d.id == id),
        }
        .ok_or_else(|| MediaError::Other(format!("display {} not found", config.display)))?;
        // The duplication another stream of this display runs, or a new one.
        let feed = DUPLICATIONS.subscribe(display.id, || Duplication::open(display.id - 1))?;
        let (device, context, mode) = {
            let shared = feed.info();
            (shared.device.clone(), shared.context.clone(), shared.mode)
        };
        // Its size now: its latest desktop's, when another stream already watches it.
        let source = feed.latest().map_or(mode, |d| d.size);
        let out = if config.width == 0 || config.height == 0 {
            source
        } else {
            (config.width, config.height)
        };
        let gpu = (super::hardware_h264() && !GPU_FAILED.load(Relaxed))
            .then(|| GpuConverter::new(&device, &context, source, out, config.fps).ok())
            .flatten();
        Ok(Self {
            feed,
            device,
            context,
            staging: None,
            source,
            origin: (display.rect.0, display.rect.1),
            out,
            interval: Duration::from_secs_f64(1.0 / f64::from(config.fps)),
            next_at: Instant::now(),
            show_cursor: config.show_cursor,
            cursor: WinCursorSource::new(),
            gpu,
            got_desktop: false,
            pixels: Vec::new(),
            cursor_backup: Vec::new(),
            last_cursor: None,
            cpu_pool: [None, None, None],
            cpu_slot: 0,
            direct_cpu: None,
            have_frame: false,
        })
    }

    fn staging(
        &mut self,
        w: u32,
        h: u32,
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D> {
        if let Some((t, sw, sh)) = &self.staging
            && (*sw, *sh) == (w, h)
        {
            return Ok(t.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: a valid description; the texture is written on success.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(os("CreateTexture2D"))?;
        let texture = texture.ok_or(MediaError::Other("no staging texture".into()))?;
        self.staging = Some((texture.clone(), w, h));
        Ok(texture)
    }

    /// Keeps a new desktop on the GPU, or notes a new size.
    fn take(&mut self, desktop: &Desktop) -> Result<()> {
        if let (Some(gpu), DesktopTex::Target(tex)) = (self.gpu.as_mut(), &desktop.tex) {
            if desktop.size == gpu.source() {
                gpu.take(tex);
                self.got_desktop = true;
            }
            // A different size is a mode change: `next` reports it.
            self.source = desktop.size;
            return Ok(());
        }
        self.read(desktop)
    }

    /// Converts BGRA pixels into a pooled `Arc<CpuFrame>` to avoid per-frame allocations.
    fn convert_into_pool(&mut self, src: &[u8], w: u32, h: u32, stride: usize) -> Arc<CpuFrame> {
        let mut buf = self
            .cpu_pool
            .iter_mut()
            .find_map(|slot| {
                if slot.as_ref().is_some_and(|a| Arc::strong_count(a) == 1) {
                    slot.take()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                Arc::new(CpuFrame {
                    width: 0,
                    height: 0,
                    y: Vec::new(),
                    uv: Vec::new(),
                })
            });
        let frame = Arc::get_mut(&mut buf).expect("fresh or unshared pool entry");
        bgra_to_nv12_into(src, w, h, stride, self.out.0, self.out.1, frame);
        if let Some(empty) = self.cpu_pool.iter_mut().find(|slot| slot.is_none()) {
            *empty = Some(Arc::clone(&buf));
        } else {
            self.cpu_pool[self.cpu_slot] = Some(Arc::clone(&buf));
            self.cpu_slot = (self.cpu_slot + 1) % self.cpu_pool.len();
        }
        buf
    }

    /// Copies a new desktop's pixels into `self.pixels`, or converts directly to NV12
    /// when this stream does not draw the cursor onto the frame.
    fn read(&mut self, desktop: &Desktop) -> Result<()> {
        match &desktop.tex {
            DesktopTex::Staging(slot) => {
                let _guard = slot.map_lock.lock().unwrap_or_else(|e| e.into_inner());
                self.map_and_read(&slot.texture, slot.size.0, slot.size.1)?;
                self.source = slot.size;
            }
            DesktopTex::Target(tex) => {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: a valid texture.
                unsafe { tex.GetDesc(&mut desc) };
                let staging = self.staging(desc.Width, desc.Height, desc.Format)?;
                // SAFETY: a copy between textures of one size and format.
                unsafe { self.context.CopyResource(&staging, tex) };
                self.map_and_read(&staging, desc.Width, desc.Height)?;
                self.source = (desc.Width, desc.Height);
            }
        }
        self.got_desktop = true;
        Ok(())
    }

    fn map_and_read(&mut self, staging: &ID3D11Texture2D, width: u32, height: u32) -> Result<()> {
        let (w, h) = (width as usize, height as usize);
        // SAFETY: `staging` is a CPU-readable staging texture; mapped read-only and
        // unmapped before returning, with rows read strictly within `RowPitch`.
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(os("Map"))?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            if !self.show_cursor && pitch >= w * 4 && h > 0 {
                let total = (h - 1) * pitch + w * 4;
                let src = std::slice::from_raw_parts(base, total);
                let frame = self.convert_into_pool(src, width, height, pitch);
                self.direct_cpu = Some(frame);
            } else {
                self.direct_cpu = None;
                self.pixels.resize(w * h * 4, 0);
                for y in 0..h {
                    let row = std::slice::from_raw_parts(base.add(y * pitch), w * 4);
                    self.pixels[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
                }
            }
            self.context.Unmap(staging, 0);
        }
        Ok(())
    }

    /// The last pixels, with the cursor if asked, as the stream's frame.
    fn frame(
        &mut self,
        captured_at: Instant,
        cursor_sample: Option<&CursorSample>,
    ) -> Result<CaptureEvent> {
        if let Some(gpu) = self.gpu.as_mut() {
            return Ok(match gpu.convert(cursor_sample, self.origin) {
                Ok(f) => CaptureEvent::Frame(CapturedFrame {
                    image: NativeImage::Texture(f),
                    captured_at,
                    dirty: Vec::new(),
                }),
                // The capture is rebuilt, on the CPU path from then on.
                Err(_) => {
                    GPU_FAILED.store(true, Relaxed);
                    CaptureEvent::AccessLost
                }
            });
        }
        if !self.show_cursor {
            let frame = self.direct_cpu.take().ok_or_else(|| {
                MediaError::Other("missing direct CPU frame on !show_cursor path".into())
            })?;
            return Ok(CaptureEvent::Frame(CapturedFrame {
                image: NativeImage::Cpu(frame),
                captured_at,
                dirty: Vec::new(),
            }));
        }
        let (w, h) = self.source;
        let sample = cursor_sample;
        let patch = sample.and_then(|s| win_cursor_rect(w, h, self.origin, s));
        let mut pixels = std::mem::take(&mut self.pixels);
        if let (Some(rect), Some(s)) = (patch, sample) {
            save_rect(&pixels, w, rect, &mut self.cursor_backup);
            draw_cursor(&mut pixels, w, h, self.origin, s);
        }
        let frame = self.convert_into_pool(&pixels, w, h, w as usize * 4);
        if let Some(rect) = patch {
            restore_rect(&mut pixels, w, rect, &self.cursor_backup);
        }
        self.pixels = pixels;
        Ok(CaptureEvent::Frame(CapturedFrame {
            image: NativeImage::Cpu(frame),
            captured_at,
            dirty: Vec::new(),
        }))
    }
}

fn win_cursor_rect(w: u32, h: u32, origin: (i32, i32), sample: &CursorSample) -> Option<Rect> {
    let (Some(image), Some((x, y)), true) = (&sample.image, sample.position, sample.visible) else {
        return None;
    };
    let left = x as i32 - origin.0 - image.hot_x as i32;
    let top = y as i32 - origin.1 - image.hot_y as i32;
    let x0 = left.clamp(0, w as i32) as u32;
    let y0 = top.clamp(0, h as i32) as u32;
    let x1 = left.saturating_add(image.width as i32).clamp(0, w as i32) as u32;
    let y1 = top.saturating_add(image.height as i32).clamp(0, h as i32) as u32;
    if x1 > x0 && y1 > y0 {
        Some(Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    } else {
        None
    }
}

fn cursor_state_key(
    w: u32,
    h: u32,
    origin: (i32, i32),
    sample: &CursorSample,
) -> (Option<Rect>, usize, bool) {
    let rect = win_cursor_rect(w, h, origin, sample);
    let ptr = sample
        .image
        .as_ref()
        .map_or(0, |img| Arc::as_ptr(img) as usize);
    (rect, ptr, sample.visible)
}

fn save_rect(pixels: &[u8], w: u32, rect: Rect, backup: &mut Vec<u8>) {
    let row_bytes = rect.w as usize * 4;
    backup.resize(row_bytes * rect.h as usize, 0);
    let stride = w as usize * 4;
    for r in 0..rect.h as usize {
        let src_off = (rect.y as usize + r) * stride + rect.x as usize * 4;
        let dst_off = r * row_bytes;
        backup[dst_off..dst_off + row_bytes]
            .copy_from_slice(&pixels[src_off..src_off + row_bytes]);
    }
}

fn restore_rect(pixels: &mut [u8], w: u32, rect: Rect, backup: &[u8]) {
    let row_bytes = rect.w as usize * 4;
    let stride = w as usize * 4;
    for r in 0..rect.h as usize {
        let dst_off = (rect.y as usize + r) * stride + rect.x as usize * 4;
        let src_off = r * row_bytes;
        pixels[dst_off..dst_off + row_bytes]
            .copy_from_slice(&backup[src_off..src_off + row_bytes]);
    }
}

/// Blends the cursor over BGRA pixels of a display whose top-left is `origin`.
fn draw_cursor(
    pixels: &mut [u8],
    w: u32,
    h: u32,
    origin: (i32, i32),
    sample: &crate::CursorSample,
) {
    let (Some(image), Some((x, y)), true) = (&sample.image, sample.position, sample.visible) else {
        return;
    };
    let left = x as i32 - origin.0 - image.hot_x as i32;
    let top = y as i32 - origin.1 - image.hot_y as i32;
    for cy in 0..image.height as i32 {
        let py = top + cy;
        if py < 0 || py >= h as i32 {
            continue;
        }
        for cx in 0..image.width as i32 {
            let px = left + cx;
            if px < 0 || px >= w as i32 {
                continue;
            }
            let s = ((cy as u32 * image.width + cx as u32) * 4) as usize;
            let a = u32::from(image.rgba[s + 3]);
            if a == 0 {
                continue;
            }
            let d = ((py as u32 * w + px as u32) * 4) as usize;
            for (c, from) in [(0, 2), (1, 1), (2, 0)] {
                let under = u32::from(pixels[d + c]);
                let over = u32::from(image.rgba[s + from]);
                pixels[d + c] = ((over * a + under * (255 - a)) / 255) as u8;
            }
        }
    }
}

impl Capturer for DxgiCapturer {
    fn next(&mut self, timeout: Duration) -> Result<CaptureEvent> {
        // No faster than the stream's frame rate. Subtract a 1 ms lead when sleeping so
        // Windows timer granularity (~1 ms overshoot) does not push wakeups past a 60 Hz
        // display's VSync; the fixed-grid `next_at` step below keeps the exact long-run
        // cap on higher-refresh displays.
        let now = Instant::now();
        if let Some(wait) = self
            .next_at
            .checked_duration_since(now)
            .and_then(|d| d.checked_sub(Duration::from_millis(1)))
            && !wait.is_zero()
        {
            thread::sleep(wait.min(timeout));
        }
        let desktop = match self.feed.next(timeout, self.show_cursor) {
            Update::Picture(d) => d,
            // Nothing new on screen: always return Idle so host idle-refresh schedules
            // run normally instead of spinning full frames on a static screen.
            Update::Idle => return Ok(CaptureEvent::Idle),
            // Only the pointer moved or changed shape: re-send the last desktop with the
            // new cursor only when this display's visible cursor actually changed.
            Update::Pointer => {
                if !self.show_cursor || !self.have_frame {
                    return Ok(CaptureEvent::Idle);
                }
                let sample = self.cursor.sample();
                let key = cursor_state_key(self.source.0, self.source.1, self.origin, &sample);
                if Some(key) == self.last_cursor {
                    return Ok(CaptureEvent::Idle);
                }
                self.last_cursor = Some(key);
                let wake = Instant::now();
                self.next_at = advance_capture_grid(self.next_at, wake, self.interval);
                return self.frame(wake, Some(&sample));
            }
            Update::Lost => return Ok(CaptureEvent::AccessLost),
            Update::Failed(e) => return Err(e),
        };
        let wake = Instant::now();
        let captured_at = desktop.acquired_at;
        let before = self.source;
        self.take(&desktop)?;
        if !self.have_frame && !self.got_desktop {
            return Ok(CaptureEvent::Idle);
        }
        self.have_frame = true;
        if self.source != before {
            self.last_cursor = None;
            return Ok(CaptureEvent::ModeChanged(DisplayMode {
                width: self.source.0,
                height: self.source.1,
                refresh_hz: 0,
            }));
        }
        let sample = self.show_cursor.then(|| self.cursor.sample());
        self.last_cursor = sample
            .as_ref()
            .map(|s| cursor_state_key(self.source.0, self.source.1, self.origin, s));
        // Advance on a fixed `interval` grid with 1-frame idle burst credit so a click's
        // hover/focus update and its immediate content repaint both pass without sleeping.
        self.next_at = advance_capture_grid(self.next_at, wake, self.interval);
        self.frame(captured_at, sample.as_ref())
    }

    fn set_fps(&mut self, fps: u32) {
        self.interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    }
}
