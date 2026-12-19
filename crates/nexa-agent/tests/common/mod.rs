//! Fakes for both roles: nothing here touches the screen, the Keychain, the pasteboard
//! or the input system. Also included by nexa-client's tests.

#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

use nexa_agent::{
    Agent, AgentConfig, AgentEvent, AgentUi, Platform, ScreenInfo,
    agent_view::{
        Act, AgentView, Element, Frontmost, PointRect, Rgba, UiNode, UiOptions, UiTree, fingerprint,
    },
    start,
};
use nexa_auth::{DeviceIdentity, PairingStore};
use nexa_clip::{ClipKind, ClipboardBackend, FakeBackend, FormatInfo, Gen, LocalSnapshot};
use nexa_media::{
    CaptureConfig, CaptureEvent, CapturedFrame, Capturer, CpuFrame, DecodedFrame, Decoder,
    DisplayMode, EncodeOpts, EncodedMeta, Encoder, EncoderCaps, EncoderConfig, FrameId, FrameMeta,
    MediaError, NativeImage, PresentMode, PresentStat, Presenter, Recovery,
    fanout::{Fanout, Feed, Source, Update},
};
use nexa_session::{
    clip::ClipPlatform,
    handshake::{Consent, ConsentAnswer, ConsentRequest, Timeouts},
    input::InputSink,
};
use nexa_wire::control::{Caps, Chroma, Codec, CodecCap, Os, Permissions};

pub fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn perms(view: bool, input: bool, clipboard: bool) -> Permissions {
    Permissions {
        view,
        input,
        clipboard,
        file: false,
        audio: false,
        terminal: false,
    }
}

/// HEVC and H.264 at 4K, with both encode and decode.
pub fn caps() -> Caps {
    let list = |codec: Codec| CodecCap {
        codec: codec as i32,
        chroma: Chroma::Yuv420 as i32,
        max_w: 3840,
        max_h: 2160,
    };
    Caps {
        encode: vec![list(Codec::Hevc), list(Codec::H264)],
        decode: vec![list(Codec::Hevc), list(Codec::H264)],
        rfi: false,
        ltr: true,
        max_fps: 120,
        max_streams: nexa_wire::control::DEFAULT_MAX_STREAMS,
    }
}

pub fn image() -> NativeImage {
    NativeImage::Cpu(Arc::new(CpuFrame {
        width: 1,
        height: 1,
        y: vec![0],
        uv: vec![0],
    }))
}

/// One frame every 5 ms, forever, plus a display change when the test asks for one.
/// With `exclusive_capture`, only one may exist at a time, as with DXGI desktop
/// duplication on Windows.
struct FakeCapturer(Arc<FakePlatformState>);

impl Drop for FakeCapturer {
    fn drop(&mut self) {
        self.0.capturers_live.fetch_sub(1, SeqCst);
    }
}

impl Capturer for FakeCapturer {
    fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
        thread::sleep(Duration::from_millis(5));
        if self.0.fire_mode_change.swap(false, SeqCst) {
            let (width, height) = *lock(&self.0.pixels);
            return Ok(CaptureEvent::ModeChanged(DisplayMode {
                width,
                height,
                refresh_hz: 60,
            }));
        }
        Ok(CaptureEvent::Frame(CapturedFrame {
            image: image(),
            captured_at: Instant::now(),
            dirty: vec![],
        }))
    }
}

/// The display as DXGI desktop duplication has it, for `shared_capture`: with
/// `exclusive_capture`, one capture of it at a time in the process.
struct FakeDuplication(Arc<FakePlatformState>);

impl Drop for FakeDuplication {
    fn drop(&mut self) {
        self.0.capturers_live.fetch_sub(1, SeqCst);
    }
}

impl Source for FakeDuplication {
    type Picture = ();
    type Info = ();

    fn info(&self) {}

    /// A new picture every 5 ms.
    fn acquire(&mut self, timeout: Duration) -> Update<()> {
        thread::sleep(timeout.min(Duration::from_millis(5)));
        Update::Picture(())
    }
}

/// One stream's frames from the shared [`FakeDuplication`], as Windows streams read theirs.
struct SharedCapturer {
    feed: Feed<FakeDuplication>,
    pictures: Arc<AtomicU32>,
}

impl Capturer for SharedCapturer {
    fn next(&mut self, timeout: Duration) -> nexa_media::Result<CaptureEvent> {
        Ok(match self.feed.next(timeout, false) {
            Update::Picture(()) => {
                self.pictures.fetch_add(1, SeqCst);
                CaptureEvent::Frame(CapturedFrame {
                    image: image(),
                    captured_at: Instant::now(),
                    dirty: vec![],
                })
            }
            Update::Pointer | Update::Idle => CaptureEvent::Idle,
            Update::Lost => CaptureEvent::AccessLost,
            Update::Failed(e) => return Err(e),
        })
    }
}

struct FakeEncoder;

impl Encoder for FakeEncoder {
    fn caps(&self) -> EncoderCaps {
        EncoderCaps::default()
    }
    fn encode(
        &mut self,
        _: &CapturedFrame,
        id: FrameId,
        o: EncodeOpts,
        out: &mut Vec<u8>,
    ) -> nexa_media::Result<EncodedMeta> {
        out.extend_from_slice(&[9; 32]);
        Ok(EncodedMeta {
            frame_id: id,
            key: o.force_key || id == 0,
            recovery_point: false,
        })
    }
    fn set_bitrate(&mut self, _: u32) -> nexa_media::Result<()> {
        Ok(())
    }
    fn invalidate_from(&mut self, _: FrameId) -> nexa_media::Result<Recovery> {
        Ok(Recovery::Idr)
    }
    fn on_frame_acked(&mut self, _: FrameId) {}
    fn force_idr(&mut self) {}
}

#[derive(Clone, Debug, PartialEq)]
pub enum Injected {
    Key {
        hid: u32,
        down: bool,
        at: Instant,
    },
    Move(f64, f64),
    Button {
        button: u32,
        down: bool,
        at: Option<(f64, f64)>,
    },
    Wheel(i32, i32),
    Text(String),
    Sync(Vec<u32>),
    ReleaseAll,
    InputSource(String),
    /// A request of the host's system (`SystemAction`, by name).
    System(String),
}

#[derive(Clone, Default)]
pub struct InjectLog(pub Arc<Mutex<Vec<Injected>>>);

impl InjectLog {
    pub fn all(&self) -> Vec<Injected> {
        lock(&self.0).clone()
    }
    pub fn keys(&self) -> Vec<(u32, bool)> {
        lock(&self.0)
            .iter()
            .filter_map(|i| match i {
                Injected::Key { hid, down, .. } => Some((*hid, *down)),
                _ => None,
            })
            .collect()
    }
}

struct FakeSink(InjectLog);

impl InputSink for FakeSink {
    fn key(&mut self, hid: u32, down: bool, _: bool, at: Instant) {
        lock(&self.0.0).push(Injected::Key { hid, down, at });
    }
    fn move_absolute(&mut self, x: f64, y: f64) {
        lock(&self.0.0).push(Injected::Move(x, y));
    }
    fn move_relative(&mut self, _: i32, _: i32) {}
    fn button(&mut self, button: u32, down: bool, at: Option<(f64, f64)>, _: Instant) {
        lock(&self.0.0).push(Injected::Button { button, down, at });
    }
    fn wheel(&mut self, dx: i32, dy: i32) {
        lock(&self.0.0).push(Injected::Wheel(dx, dy));
    }
    fn text(&mut self, text: &str) {
        lock(&self.0.0).push(Injected::Text(text.to_owned()));
    }
    fn apply_key_state(&mut self, pressed: &[u32], _: Instant) {
        lock(&self.0.0).push(Injected::Sync(pressed.to_vec()));
    }
    fn poll_timeout(&mut self, _: Instant) {}
    fn release_all(&mut self, _: Instant) {
        lock(&self.0.0).push(Injected::ReleaseAll);
    }
    fn input_source(&mut self, change: &nexa_session::proto::InputSourceSelect) {
        let what = match change.action() {
            nexa_session::proto::InputSourceAction::Select => change.id.clone(),
            other => format!("{other:?}"),
        };
        lock(&self.0.0).push(Injected::InputSource(what));
    }
    fn system(&mut self, action: nexa_session::proto::SystemAction, _: Instant) {
        lock(&self.0.0).push(Injected::System(format!("{action:?}")));
    }
}

/// A [`FakeBackend`] that can be slow, and records when a write completed.
#[derive(Clone, Default)]
pub struct FakeClip {
    pub backend: Arc<Mutex<FakeBackend>>,
    last_seen: Arc<Mutex<u64>>,
    pub write_delay: Arc<Mutex<Duration>>,
    /// How long reading a copy takes once it is noticed (a large picture is converted).
    pub poll_delay: Arc<Mutex<Duration>>,
    pub written_at: Arc<Mutex<Option<Instant>>>,
    /// Formats that were still promises when written.
    pub promised_on_write: Arc<Mutex<Vec<ClipKind>>>,
}

impl FakeClip {
    pub fn user_copy(&self, items: &[(ClipKind, &[u8])]) {
        lock(&self.backend).user_copy(items);
    }
    /// A copy made before the session began: a real clipboard reports only what
    /// changes after it was first looked at.
    pub fn copied_before_session(&self, items: &[(ClipKind, &[u8])]) {
        let mut backend = lock(&self.backend);
        backend.user_copy(items);
        *lock(&self.last_seen) = backend.change_count();
    }
    pub fn content(&self, kind: ClipKind) -> Option<Vec<u8>> {
        lock(&self.backend).content(kind).map(|b| b.to_vec())
    }
}

impl ClipboardBackend for FakeClip {
    fn read_formats(&mut self) -> nexa_clip::Result<Vec<FormatInfo>> {
        lock(&self.backend).read_formats()
    }
    fn read(&mut self, kind: ClipKind) -> nexa_clip::Result<Vec<u8>> {
        lock(&self.backend).read(kind)
    }
    fn write_promise(
        &mut self,
        generation: Gen,
        formats: &[FormatInfo],
        inline: &[(ClipKind, bytes::Bytes)],
    ) -> nexa_clip::Result<()> {
        let delay = *lock(&self.write_delay);
        thread::sleep(delay);
        let mut backend = lock(&self.backend);
        let result = backend.write_promise(generation, formats, inline);
        *lock(&self.promised_on_write) = backend.promised_kinds();
        *lock(&self.written_at) = Some(Instant::now());
        result
    }
}

impl ClipPlatform for FakeClip {
    fn poll(&mut self) -> nexa_clip::Result<Option<LocalSnapshot>> {
        let delay = {
            let backend = lock(&self.backend);
            if backend.change_count() == *lock(&self.last_seen) {
                return Ok(None);
            }
            *lock(&self.poll_delay)
        };
        thread::sleep(delay);
        let backend = lock(&self.backend);
        *lock(&self.last_seen) = backend.change_count();
        Ok(Some(backend.snapshot()))
    }
    fn current(&mut self) -> nexa_clip::Result<Option<LocalSnapshot>> {
        Ok(Some(lock(&self.backend).snapshot()))
    }
}

pub struct FakePlatformState {
    pub inject_sinks_created: AtomicU32,
    pub clipboards_created: AtomicU32,
    pub encoders_created: AtomicU32,
    /// Captures of the display open now: with `shared_capture`, the one all streams read.
    pub capturers_live: AtomicU32,
    pub exclusive_capture: AtomicBool,
    /// Every stream of the display reads one capture of it, as on Windows
    /// (`nexa_media::fanout`), instead of opening its own.
    pub shared_capture: AtomicBool,
    /// With `shared_capture`: the pictures each stream ever made has read, in order.
    pub stream_pictures: Mutex<Vec<Arc<AtomicU32>>>,
    duplications: &'static Fanout<FakeDuplication>,
    pub input_unavailable: AtomicBool,
    pub fire_mode_change: AtomicBool,
    pub pixels: Mutex<(u32, u32)>,
    /// The main display's id, as the OS gives one; 0 leaves it to the agent to make one up.
    pub uid: AtomicU64,
    /// How many displays there are; each after the first has the next id.
    pub display_count: AtomicU32,
}

impl Default for FakePlatformState {
    fn default() -> Self {
        Self {
            inject_sinks_created: AtomicU32::new(0),
            clipboards_created: AtomicU32::new(0),
            encoders_created: AtomicU32::new(0),
            capturers_live: AtomicU32::new(0),
            exclusive_capture: AtomicBool::new(false),
            shared_capture: AtomicBool::new(false),
            stream_pictures: Mutex::new(Vec::new()),
            duplications: Box::leak(Box::new(Fanout::new())),
            input_unavailable: AtomicBool::new(false),
            fire_mode_change: AtomicBool::new(false),
            pixels: Mutex::new((1920, 1080)),
            uid: AtomicU64::new(0),
            display_count: AtomicU32::new(1),
        }
    }
}

impl FakePlatformState {
    /// Counts one more capture of the display, unless one is open and only one may be.
    fn open_capture(&self) -> nexa_media::Result<()> {
        if self.capturers_live.fetch_add(1, SeqCst) > 0 && self.exclusive_capture.load(SeqCst) {
            self.capturers_live.fetch_sub(1, SeqCst);
            return Err(MediaError::Other(
                "the display is already being captured".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct FakePlatform {
    pub state: Arc<FakePlatformState>,
    pub injected: InjectLog,
    pub clip: FakeClip,
    /// What an AI agent is shown.
    pub view: Arc<FakeView>,
}

/// A made-up window for an AI agent (docs/MCP.md §13), in points on the 960×540-point
/// screen: an "OK" button and a "Name" field. Its screenshots are one shade of grey,
/// which a test changes to make the screen change.
#[derive(Default)]
pub struct FakeView {
    pub shade: AtomicU32,
    pub screenshots: AtomicU32,
    pub uis: AtomicU32,
    /// `None`: the window's elements cannot be read (an app that shows none).
    pub unreadable: AtomicBool,
    /// A host that cannot show anything to an agent at all (Windows, for now).
    pub absent: AtomicBool,
    /// What the focused "Name" field holds (typing that does not show in the picture).
    pub typed: Mutex<String>,
    /// Screenshots fail (no Screen Recording permission, a display gone).
    pub blind: AtomicBool,
    /// Display-awake guards held now.
    pub awake: Arc<AtomicU32>,
    /// What was done to its elements without the pointer, as "OK press",
    /// "Name set hello".
    pub acted: Mutex<Vec<String>>,
}

/// Held while the fake's display is kept awake.
struct Awake(Arc<AtomicU32>);

impl Drop for Awake {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

pub const FAKE_OK: (f64, f64, f64, f64) = (100.0, 100.0, 100.0, 40.0);
pub const FAKE_NAME: (f64, f64, f64, f64) = (100.0, 200.0, 200.0, 30.0);

fn point_rect(r: (f64, f64, f64, f64)) -> PointRect {
    PointRect {
        x: r.0,
        y: r.1,
        w: r.2,
        h: r.3,
    }
}

impl AgentView for FakeView {
    fn screenshot(&self, _: &ScreenInfo, size: (u32, u32)) -> Result<Rgba, String> {
        self.screenshots.fetch_add(1, SeqCst);
        if self.blind.load(SeqCst) {
            return Err("screen recording is not allowed".into());
        }
        let shade = self.shade.load(SeqCst) as u8;
        let (w, h) = (size.0.max(1), size.1.max(1));
        Ok(Rgba {
            width: w,
            height: h,
            data: [shade, shade, shade, 255].repeat((w * h) as usize),
        })
    }
    fn frontmost(&self) -> Frontmost {
        Frontmost {
            app: "Fake app".into(),
            window: "Fake window".into(),
            focused: "textfield \"Name\"".into(),
            focused_state: fingerprint(&*self.typed.lock().unwrap()),
        }
    }
    fn ui(&self, _: &UiOptions) -> Result<UiTree, String> {
        self.uis.fetch_add(1, SeqCst);
        if self.unreadable.load(SeqCst) {
            return Err("this app shows no elements".into());
        }
        Ok(vec![
            UiNode {
                depth: 0,
                role: "window".into(),
                name: "Fake window".into(),
                bounds: Some(point_rect((0.0, 0.0, 960.0, 540.0))),
                ..UiNode::default()
            },
            UiNode {
                depth: 1,
                role: "button".into(),
                name: "OK".into(),
                bounds: Some(point_rect(FAKE_OK)),
                interactive: true,
                element: Some(Element(Arc::new("OK"))),
                ..UiNode::default()
            },
            UiNode {
                depth: 1,
                role: "textfield".into(),
                name: "Name".into(),
                value: Some(String::new()),
                bounds: Some(point_rect(FAKE_NAME)),
                interactive: true,
                element: Some(Element(Arc::new("Name"))),
                ..UiNode::default()
            },
        ]
        .into())
    }
    fn pointer(&self) -> Option<(f64, f64)> {
        Some((480.0, 270.0))
    }
    fn act(&self, element: &Element, act: &Act) -> Result<(), String> {
        let name = element.0.downcast_ref::<&str>().ok_or("not the fake's")?;
        let done = match act {
            Act::Press => format!("{name} press"),
            Act::Focus => format!("{name} focus"),
            Act::SetValue(t) if *name == "Name" => format!("{name} set {t}"),
            Act::SetValue(_) => return Err("a button has no value".into()),
        };
        self.acted.lock().unwrap().push(done);
        Ok(())
    }
}

impl Platform for FakePlatform {
    fn screen(&self) -> Result<ScreenInfo, String> {
        Ok(ScreenInfo {
            display_id: 1,
            uid: self.state.uid.load(SeqCst),
            origin_points: (0.0, 0.0),
            size_points: (960.0, 540.0),
            size_pixels: *lock(&self.state.pixels),
            refresh_hz: 60,
            name: "fake".into(),
            resizable: false,
            scale_x100: 200,
        })
    }
    fn displays(&self) -> Result<Vec<ScreenInfo>, String> {
        let main = self.screen()?;
        Ok((0..self.state.display_count.load(SeqCst))
            .map(|i| ScreenInfo {
                display_id: main.display_id + i,
                uid: if main.uid == 0 {
                    0
                } else {
                    main.uid + u64::from(i)
                },
                ..main.clone()
            })
            .collect())
    }
    fn capturer(&self, _: CaptureConfig) -> nexa_media::Result<Box<dyn Capturer>> {
        if self.state.shared_capture.load(SeqCst) {
            let state = self.state.clone();
            let feed = self.state.duplications.subscribe(1, || {
                state.open_capture()?;
                Ok(FakeDuplication(state))
            })?;
            let pictures = Arc::new(AtomicU32::new(0));
            lock(&self.state.stream_pictures).push(pictures.clone());
            return Ok(Box::new(SharedCapturer { feed, pictures }));
        }
        self.state.open_capture()?;
        Ok(Box::new(FakeCapturer(self.state.clone())))
    }
    fn encoder(&self, _: EncoderConfig) -> nexa_media::Result<Box<dyn Encoder>> {
        self.state.encoders_created.fetch_add(1, SeqCst);
        Ok(Box::new(FakeEncoder))
    }
    fn input_available(&self) -> bool {
        !self.state.input_unavailable.load(SeqCst)
    }
    fn input_sink(&self) -> Result<Box<dyn InputSink>, String> {
        self.state.inject_sinks_created.fetch_add(1, SeqCst);
        Ok(Box::new(FakeSink(self.injected.clone())))
    }
    fn clipboard(&self) -> Result<Box<dyn ClipPlatform>, String> {
        self.state.clipboards_created.fetch_add(1, SeqCst);
        Ok(Box::new(self.clip.clone()))
    }
    fn agent_view(&self) -> Option<Arc<dyn AgentView>> {
        (!self.view.absent.load(SeqCst)).then(|| self.view.clone() as Arc<dyn AgentView>)
    }
    fn keep_display_awake(&self) -> Option<Box<dyn Send>> {
        self.view.awake.fetch_add(1, SeqCst);
        Some(Box::new(Awake(self.view.awake.clone())))
    }
}

/// Answers consent prompts as instructed and records everything.
pub struct FakeUi {
    pub answer: Mutex<ConsentAnswer>,
    pub asked: Mutex<Vec<ConsentRequest>>,
    pub events: Mutex<Vec<AgentEvent>>,
    pub present: AtomicBool,
}

impl FakeUi {
    pub fn allowing(p: Permissions, save: bool) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(ConsentAnswer {
                allow: true,
                perms: p,
                save,
                skip_next_time: false,
            }),
            asked: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            present: AtomicBool::new(true),
        })
    }

    pub fn denying() -> Arc<Self> {
        let ui = Self::allowing(perms(false, false, false), false);
        *lock(&ui.answer) = ConsentAnswer::deny();
        ui
    }

    pub fn prompts(&self) -> usize {
        lock(&self.asked).len()
    }

    pub fn saw(&self, f: impl Fn(&AgentEvent) -> bool) -> bool {
        lock(&self.events).iter().any(f)
    }
}

impl Consent for FakeUi {
    fn can_present(&self) -> bool {
        self.present.load(SeqCst)
    }
    fn ask(&self, request: &ConsentRequest, _: Duration) -> ConsentAnswer {
        lock(&self.asked).push(request.clone());
        lock(&self.answer).clone()
    }
}

impl AgentUi for FakeUi {
    fn event(&self, event: AgentEvent) {
        lock(&self.events).push(event);
    }
}

/// An agent on loopback with fakes for every device.
pub struct Host {
    pub agent: Agent,
    pub platform: FakePlatform,
    pub ui: Arc<FakeUi>,
    pub addr: SocketAddr,
    /// Where files sent to this host land: inside the temporary directory.
    pub downloads: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

pub async fn host(ui: Arc<FakeUi>, timeouts: Timeouts) -> Host {
    host_with(ui, timeouts, None).await
}

/// An agent that is also reachable by ID through `signal`.
pub async fn host_with(
    ui: Arc<FakeUi>,
    timeouts: Timeouts,
    signal: Option<nexa_agent::SignalSetup>,
) -> Host {
    host_on(ui, timeouts, signal, "127.0.0.1:0".parse().unwrap()).await
}

/// An agent listening on `listen`.
#[allow(dead_code)]
pub async fn host_on(
    ui: Arc<FakeUi>,
    timeouts: Timeouts,
    signal: Option<nexa_agent::SignalSetup>,
    listen: std::net::SocketAddr,
) -> Host {
    host_full(ui, timeouts, signal, listen, None).await
}

/// An agent with a fixed password as well as its one-time code.
#[allow(dead_code)]
pub async fn host_with_password(ui: Arc<FakeUi>, timeouts: Timeouts, password: &str) -> Host {
    let stored = Arc::new(nexa_auth::HostPassword::create(password).unwrap());
    host_full(
        ui,
        timeouts,
        None,
        "127.0.0.1:0".parse().unwrap(),
        Some(stored),
    )
    .await
}

pub async fn host_full(
    ui: Arc<FakeUi>,
    timeouts: Timeouts,
    signal: Option<nexa_agent::SignalSetup>,
    listen: std::net::SocketAddr,
    password: Option<Arc<nexa_auth::HostPassword>>,
) -> Host {
    host_built(ui, timeouts, signal, listen, password, Os::Macos, true).await
}

/// An agent as the app runs it: the one-time code lets in with everything, unasked.
#[allow(dead_code)]
pub async fn host_as_shipped(ui: Arc<FakeUi>, timeouts: Timeouts, password: Option<&str>) -> Host {
    let stored = password.map(|p| Arc::new(nexa_auth::HostPassword::create(p).unwrap()));
    host_built(
        ui,
        timeouts,
        None,
        "127.0.0.1:0".parse().unwrap(),
        stored,
        Os::Macos,
        false,
    )
    .await
}

/// An agent that tells viewers it runs `os`: the viewer picks its keymap by it.
#[allow(dead_code)]
pub async fn host_as(ui: Arc<FakeUi>, os: Os) -> Host {
    host_built(
        ui,
        Timeouts::default(),
        None,
        "127.0.0.1:0".parse().unwrap(),
        None,
        os,
        true,
    )
    .await
}

async fn host_built(
    ui: Arc<FakeUi>,
    timeouts: Timeouts,
    signal: Option<nexa_agent::SignalSetup>,
    listen: std::net::SocketAddr,
    password: Option<Arc<nexa_auth::HostPassword>>,
    os: Os,
    code_asks: bool,
) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let identity = DeviceIdentity::generate();
    let store =
        PairingStore::open(dir.path().join("pairings.json"), identity.store_mac_key()).unwrap();
    let platform = FakePlatform::default();
    let agent = start(
        AgentConfig {
            lan_discovery: false,
            web: None,
            web_tls: None,
            password,
            // Most tests here choose what the dialog grants, so the code asks.
            code_asks,
            allow_terminal: true,
            listen,
            device_name: "fake host".into(),
            os,
            caps: caps(),
            timeouts,
            signal,
            files: nexa_agent::FileSettings {
                downloads: dir.path().join("Downloads/NexaDesk"),
                limits: Default::default(),
            },
            display_resize: Default::default(),
        },
        identity,
        store,
        Arc::new(platform.clone()),
        ui.clone() as Arc<dyn AgentUi>,
    )
    .await
    .unwrap();
    let addr = agent.local_addr();
    Host {
        agent,
        platform,
        ui,
        addr,
        downloads: dir.path().join("Downloads/NexaDesk"),
        _dir: dir,
    }
}

pub async fn until(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub struct FakeDecoder(pub Arc<AtomicU32>);

impl Decoder for FakeDecoder {
    fn decode(&mut self, _: &[u8], meta: FrameMeta) -> nexa_media::Result<DecodedFrame> {
        self.0.fetch_add(1, SeqCst);
        Ok(DecodedFrame {
            image: image(),
            meta,
        })
    }
}

pub struct NullPresenter;

impl Presenter for NullPresenter {
    fn resize(&mut self, _: u32, _: u32, _: f32) -> nexa_media::Result<()> {
        Ok(())
    }
    fn set_mode(&mut self, _: PresentMode) -> nexa_media::Result<()> {
        Ok(())
    }
    fn present(&mut self, _: &DecodedFrame) -> nexa_media::Result<PresentStat> {
        Ok(PresentStat::default())
    }
}
