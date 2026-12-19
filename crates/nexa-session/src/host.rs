//! Host media path (§1.1). Capture and encode run inline on one thread; a second
//! thread packetizes and paces; a third handles everything arriving from the viewer.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use nexa_media::{
    CaptureEvent, CapturedFrame, Capturer, DisplayMode, EncodeOpts, Encoder, MediaError,
    NativeImage,
};
use nexa_net::{
    rate::{EncoderThrottle, RateConfig, RateController, SentPacket},
    recovery::{SenderAction, SenderRecovery},
    shard::{FrameInfo, Packetizer},
};
use nexa_wire::{
    control::Mode,
    datagram::{self, Clock, Pointer, ReportKind, TransportFeedback, VideoReport, flags},
};
use quinn::Connection;

use crate::{
    audio::{AudioCapture, AudioEncoder, AudioPacketizer, Framer},
    budget::{EncodeBudget, StreamBudgetGuard, StreamBudgetId},
    wait_until,
};

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub frame_id: u32,
    pub flags: u8,
    pub ref_epoch: u8,
    pub capture_ts_us: u32,
    pub data: Vec<u8>,
}

/// Where encoded frames go. QUIC is the native path; a browser transport can be
/// added as another sink without touching capture or encode.
pub trait FrameSink: Send {
    /// `false` means the next frame must not be encoded (§1.3: drop only before encoding).
    fn has_room(&self) -> bool;
    fn push(&mut self, frame: EncodedFrame);
}

#[derive(Debug, Clone)]
pub struct HostParams {
    pub stream: u8,
    pub fps: u32,
    pub mode: Mode,
    pub rate: RateConfig,
}

#[derive(Default, Debug)]
pub struct HostStats {
    pub encoded: AtomicU64,
    /// Time spent in `Encoder::encode`, in µs, over all frames.
    pub encode_us: AtomicU64,
    /// Video bytes handed to the connection, repair and probe padding included.
    pub bytes_sent: AtomicU64,
    /// The bitrate last given to the encoder.
    pub encoder_bps: AtomicU64,
    /// Active effective frame rate (updated both on rebuild and in-place budget throttles).
    pub effective_fps: AtomicU32,
    pub skipped_no_room: AtomicU64,
    pub idle_refreshes: AtomicU64,
    pub packets: AtomicU64,
    pub recoveries: AtomicU64,
    pub idrs: AtomicU64,
    pub encoder_errors: AtomicU64,
    pub malformed: AtomicU64,
    pub capture_lost: AtomicU64,
    /// Frames the encoder finished after their own encode call (`Encoder::take_ready`).
    pub late_frames: AtomicU64,
    /// Keys shown (`crate::typing`): how many, and the time from each key going in to the
    /// picture that shows it, in µs: the sum and the longest since the last look.
    pub typed: AtomicU64,
    pub typed_us: AtomicU64,
    pub typed_max_us: AtomicU64,
    /// Mouse clicks shown (`crate::typing::button_down` -> next picture within 300 ms).
    pub clicked: AtomicU64,
    pub clicked_us: AtomicU64,
    pub clicked_max_us: AtomicU64,
}

enum Cmd {
    Report(VideoReport),
    /// §4.5: the path changed under QUIC.
    PathSwitched,
    SetBitrate(u32),
    Rebuild(RebuildReason),
}

/// Why the capture and encode stages must be recreated (§6.7, §13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildReason {
    /// The display changed resolution or refresh rate.
    ModeChanged(DisplayMode),
    /// The capturer stopped delivering (screen locked, permission change, ...).
    AccessLost,
    /// The viewer asked for a different mode, frame rate or display (§6.7).
    Requested { mode: Mode, fps: u32, display: u32 },
    /// The hardware encoder failed at start or mid-session and requires rebuilding for the
    /// software tier. `transient == true` means a resource/session-limit failure for this
    /// stream only (other streams may keep using hardware).
    EncoderFallback { transient: bool },
    /// The host-wide [`EncodeBudget`] requested stepping to `degrade_rung` (`0` = native/probed,
    /// `1..=3` = stepped-down resolution rungs).
    Overload { degrade_rung: u8 },
}

pub struct Rebuilt {
    pub capturer: Box<dyn Capturer>,
    pub encoder: Box<dyn Encoder>,
    pub mode: Mode,
    pub fps: u32,
    pub size: (u32, u32),
    pub degrade_rung: u8,
}

/// Recreates the pipeline on the capture thread. It also tells the viewer: the new
/// `StreamConfig` must be sent before this returns, so it precedes the first frame.
pub trait StreamRebuilder: Send {
    fn rebuild(&mut self, reason: RebuildReason) -> nexa_media::Result<Rebuilt>;
}

/// Optional behaviour for [`HostMedia::spawn_with`].
#[derive(Default)]
pub struct HostOptions {
    pub rebuilder: Option<Box<dyn StreamRebuilder>>,
    /// Runs first on every media thread; the assembly layer sets priorities here (§1.1).
    pub thread_init: Option<fn()>,
    /// Shared host-wide software CPU encode-budget controller.
    pub budget: Option<Arc<EncodeBudget>>,
    /// Initial encoded frame dimensions `(w, h)` reported to `budget`.
    pub stream_size: (u32, u32),
}

/// Repeats the last frame after the screen goes quiet (§6.8). Besides sharpening
/// the picture this guarantees the viewer can notice a lost final frame, which it
/// otherwise never could: nothing follows it.
pub const IDLE_REFRESH_AFTER: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(600),
    Duration::from_millis(1000),
];

/// Maximum concurrent video streams supported on a single QUIC connection.
pub const MAX_STREAMS: usize = 4;

const MAX_QUEUED_FRAMES: usize = 2;

/// How often a rebuild is tried again while the display cannot be captured for now
/// ([`MediaError::Unavailable`]: a UAC prompt or the lock screen on Windows). The
/// session stays up on its last picture meanwhile.
pub const UNAVAILABLE_RETRY: Duration = Duration::from_millis(500);

/// Sends media datagrams and gives each its `tx_seq` at the moment it is sent, so
/// sequence order is send order even with video and audio on different threads. The
/// viewer's feedback would otherwise report a shard still being paced as lost when an
/// audio packet numbered after it arrived first.
struct DatagramTx {
    conn: Connection,
    next_seq: Mutex<u32>,
}

impl DatagramTx {
    /// Stamps `tx_seq` (bytes 4..8 in both VideoShard and AudioPacket) and sends.
    fn send(
        &self,
        packet: Bytes,
        stream: u8,
        frame_id: Option<u32>,
        rate: &Mutex<RateController>,
    ) -> Result<(), quinn::SendDatagramError> {
        let mut packet = packet
            .try_into_mut()
            .unwrap_or_else(|shared| BytesMut::from(&shared[..]));
        let mut seq = self.next_seq.lock().unwrap_or_else(|e| e.into_inner());
        let tx_seq = *seq;
        packet[4..8].copy_from_slice(&tx_seq.to_le_bytes());
        let bytes = packet.len() as u32;
        self.conn.send_datagram(packet.freeze())?;
        *seq = seq.wrapping_add(1);
        drop(seq);
        rate.lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_packet_sent(
                SentPacket {
                    tx_seq,
                    stream,
                    frame_id,
                    bytes,
                },
                Instant::now(),
            );
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct AudioStats {
    pub frames: AtomicU64,
    pub packets: AtomicU64,
    /// Not sent because the datagram queue was full: late audio is useless.
    pub dropped: AtomicU64,
    pub encode_errors: AtomicU64,
}

struct AudioThread {
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

/// What the rate controller thinks of the link now, for the stream log.
#[derive(Clone, Copy, Debug)]
pub struct RateSnapshot {
    pub target_bps: u64,
    pub link_bps: Option<u64>,
    /// Radio stalls set aside so far.
    pub stalls: u64,
    /// The bottleneck's queue, as of the last frame.
    pub queue_ms: f64,
    /// Smoothed loss, 0 to 1.
    pub loss: f64,
}

struct QueuedFrame {
    stream: u8,
    stream_gen: u64,
    frame: EncodedFrame,
    depth: Arc<AtomicUsize>,
    fps: Arc<AtomicU32>,
    stats: Arc<HostStats>,
}

struct StreamTxState {
    stream_gen: u64,
    cmds: Sender<Cmd>,
    throttle: EncoderThrottle,
    stats: Arc<HostStats>,
    pixels: Arc<AtomicU64>,
    ceiling_bps: Arc<AtomicU64>,
    last_active_at: Instant,
    last_input_at: Option<Instant>,
    budget_slot: Option<(Arc<EncodeBudget>, StreamBudgetId)>,
}

struct ActiveHostStream {
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
    cmds: Sender<Cmd>,
    stats: Arc<HostStats>,
    budget_slot: Option<(Arc<EncodeBudget>, StreamBudgetId)>,
    ceiling_bps: Arc<AtomicU64>,
}

/// Handle to one video stream slot attached to a connection-scoped [`HostTransport`].
#[derive(Clone)]
pub struct HostStreamHandle {
    pub stream: u8,
    cmds: Sender<Cmd>,
    budget_slot: Option<(Arc<EncodeBudget>, StreamBudgetId)>,
    ceiling_bps: Arc<AtomicU64>,
    streams: Arc<Mutex<HashMap<u8, StreamTxState>>>,
    pub stats: Arc<HostStats>,
}

impl HostStreamHandle {
    /// Updates this stream's individual quality bitrate ceiling (e.g. `Weak` 2.5 Mbit/s),
    /// enforced during per-stream rate distribution without constraining sibling streams.
    pub fn set_ceiling_bps(&self, bps: u64) {
        self.ceiling_bps.store(bps.max(300_000), Relaxed);
    }

    /// Asks this stream's capture thread to rebuild its pipeline (§6.7).
    pub fn request_rebuild(&self, reason: RebuildReason) {
        let _ = self.cmds.send(Cmd::Rebuild(reason));
    }

    /// Notes user input on this stream so [`EncodeBudget`] and multi-stream bitrate
    /// allocation prioritize this stream.
    pub fn note_input(&self) {
        let now = Instant::now();
        if let Some((ref budget, id)) = self.budget_slot {
            budget.note_input(id, now);
        }
        if let Some(st) = self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.stream)
        {
            st.last_input_at = Some(now);
        }
    }
}

/// Connection-scoped host media transport owning the single `DatagramTx` (connection-wide
/// monotonic `tx_seq`), single `RateController`, single `read_datagram()` demux loop,
/// single paced sender, and connection-wide audio, multiplexing up to [`MAX_STREAMS`]
/// independent capture/encode video slots.
pub struct HostTransport {
    stop: Arc<AtomicBool>,
    transport_threads: Mutex<Vec<JoinHandle<()>>>,
    frame_tx: SyncSender<QueuedFrame>,
    streams: Arc<Mutex<HashMap<u8, StreamTxState>>>,
    slots: Mutex<HashMap<u8, ActiveHostStream>>,
    next_gen: AtomicU64,
    slot_frame_ids: Mutex<HashMap<u8, Arc<AtomicU32>>>,
    tx: Arc<DatagramTx>,
    rate: Arc<Mutex<RateController>>,
    base: Instant,
    thread_init: Option<fn()>,
    audio: Mutex<Option<AudioThread>>,
    pub audio_stats: Arc<AudioStats>,
    pub transport_malformed: Arc<AtomicU64>,
}

impl HostTransport {
    /// Creates a connection-scoped media transport. Call [`Self::add_stream`] to attach
    /// one or more video pipelines (`stream` `0..MAX_STREAMS`).
    pub fn new(
        conn: Connection,
        mode: Mode,
        rate_cfg: RateConfig,
        on_pointer: Box<dyn Fn(Pointer) + Send>,
        thread_init: Option<fn()>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let rate = Arc::new(Mutex::new(RateController::new(
            rate_cfg,
            mode,
            Instant::now(),
        )));
        let base = Instant::now();
        let tx = Arc::new(DatagramTx {
            conn: conn.clone(),
            next_seq: Mutex::new(0),
        });
        let (frame_tx, frame_rx) = mpsc::sync_channel(MAX_QUEUED_FRAMES * MAX_STREAMS);
        let streams: Arc<Mutex<HashMap<u8, StreamTxState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let transport_malformed = Arc::new(AtomicU64::new(0));

        let mut transport_threads = Vec::new();
        {
            let (c, tx_c, r, st_map, s) = (
                conn.clone(),
                tx.clone(),
                rate.clone(),
                streams.clone(),
                stop.clone(),
            );
            transport_threads.push(spawn("media-tx", thread_init, move || {
                run_tx(c, tx_c, frame_rx, r, st_map, s)
            }));
        }
        {
            let (r, st_map, s, mal) = (
                rate.clone(),
                streams.clone(),
                stop.clone(),
                transport_malformed.clone(),
            );
            transport_threads.push(spawn("media-back", thread_init, move || {
                run_back(conn, r, st_map, on_pointer, base, s, mal)
            }));
        }

        Self {
            stop,
            transport_threads: Mutex::new(transport_threads),
            frame_tx,
            streams,
            slots: Mutex::new(HashMap::new()),
            next_gen: AtomicU64::new(0),
            slot_frame_ids: Mutex::new(HashMap::new()),
            tx,
            rate,
            base,
            thread_init,
            audio: Mutex::new(None),
            audio_stats: Arc::new(AudioStats::default()),
            transport_malformed,
        }
    }

    /// Attaches a capture/encode pipeline on `params.stream`, cleanly replacing any
    /// previous pipeline on the same `stream` slot without disturbing other streams.
    pub fn add_stream(
        &self,
        capturer: Box<dyn Capturer>,
        encoder: Box<dyn Encoder>,
        params: HostParams,
        options: HostOptions,
    ) -> HostStreamHandle {
        self.remove_stream(params.stream);

        let stream_gen = self.next_gen.fetch_add(1, Relaxed) + 1;
        let frame_id_counter = Arc::clone(
            self.slot_frame_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(params.stream)
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        );
        let HostOptions {
            rebuilder,
            thread_init,
            budget,
            stream_size,
        } = options;
        let init = thread_init.or(self.thread_init);
        let stream_stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(HostStats::default());
        stats.effective_fps.store(params.fps.max(1), Relaxed);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let depth = Arc::new(AtomicUsize::new(0));
        let fps = Arc::new(AtomicU32::new(params.fps.max(1)));
        let pixels = Arc::new(AtomicU64::new(
            u64::from(stream_size.0.max(640)) * u64::from(stream_size.1.max(360)),
        ));
        let ceiling_bps = Arc::new(AtomicU64::new(params.rate.max_bps.max(300_000)));
        let budget_guard = budget.map(|b| {
            b.register(
                encoder.caps().hardware,
                stream_size.0,
                stream_size.1,
                params.fps,
                0,
            )
        });
        let budget_slot = budget_guard
            .as_ref()
            .map(|g| (Arc::clone(g.budget()), g.id()));

        {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                params.stream,
                StreamTxState {
                    stream_gen,
                    cmds: cmd_tx.clone(),
                    throttle: EncoderThrottle::new(),
                    stats: stats.clone(),
                    pixels: pixels.clone(),
                    ceiling_bps: ceiling_bps.clone(),
                    last_active_at: Instant::now(),
                    last_input_at: None,
                    budget_slot: budget_slot.clone(),
                },
            );
        }

        let sink = Box::new(QuicSink {
            stream: params.stream,
            stream_gen,
            tx: self.frame_tx.clone(),
            depth: depth.clone(),
            fps: fps.clone(),
            stats: stats.clone(),
        });
        let pipeline = Pipeline {
            stream: params.stream,
            capturer,
            encoder,
            rebuilder,
            rate: self.rate.clone(),
            streams: self.streams.clone(),
            fps,
            pixels,
            budget: budget_guard,
        };
        let conn_stop = self.stop.clone();
        let s_stop = stream_stop.clone();
        let base = self.base;
        let st_clone = stats.clone();
        let thread_name = if params.stream == 0 {
            "capture-encode".to_owned()
        } else {
            format!("capture-enc-{}", params.stream)
        };
        let join = spawn(&thread_name, init, move || {
            run_encoder_with_counter(
                pipeline,
                sink,
                cmd_rx,
                base,
                conn_stop,
                s_stop,
                st_clone,
                Some(frame_id_counter),
            )
        });

        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                params.stream,
                ActiveHostStream {
                    stop: stream_stop,
                    join,
                    cmds: cmd_tx.clone(),
                    stats: stats.clone(),
                    budget_slot: budget_slot.clone(),
                    ceiling_bps: ceiling_bps.clone(),
                },
            );

        HostStreamHandle {
            stream: params.stream,
            cmds: cmd_tx,
            budget_slot,
            ceiling_bps,
            streams: self.streams.clone(),
            stats,
        }
    }

    /// Stops and removes the stream at `stream_id`, joining its capture/encode thread
    /// without affecting other active streams on the connection.
    pub fn remove_stream(&self, stream_id: u8) -> bool {
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
        let old = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
        if let Some(slot) = old {
            slot.stop.store(true, Relaxed);
            let _ = slot.join.join();
            true
        } else {
            false
        }
    }

    /// Returns a handle to an active stream slot if present.
    pub fn stream(&self, stream_id: u8) -> Option<HostStreamHandle> {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let s = slots.get(&stream_id)?;
        Some(HostStreamHandle {
            stream: stream_id,
            cmds: s.cmds.clone(),
            budget_slot: s.budget_slot.clone(),
            ceiling_bps: s.ceiling_bps.clone(),
            streams: self.streams.clone(),
            stats: s.stats.clone(),
        })
    }

    /// Active stream IDs currently attached to this transport.
    pub fn stream_ids(&self) -> Vec<u8> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect()
    }

    /// Notes user input on `stream_id` (falling back to all streams if unknown).
    pub fn note_input(&self, stream_id: u8) {
        let now = Instant::now();
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = map.get_mut(&stream_id) {
            st.last_input_at = Some(now);
            if let Some((ref budget, id)) = st.budget_slot {
                budget.note_input(id, now);
            }
        }
    }

    /// Starts sending system audio from `capture`, replacing any audio already running.
    pub fn start_audio(&self, capture: Box<dyn AudioCapture>, encoder: Box<dyn AudioEncoder>) {
        self.stop_audio();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rate, stats, base) = (
            self.tx.clone(),
            self.rate.clone(),
            self.audio_stats.clone(),
            self.base,
        );
        let (s, session_stop) = (stop.clone(), self.stop.clone());
        let join = spawn("audio", self.thread_init, move || {
            run_audio(capture, encoder, tx, rate, base, s, session_stop, stats)
        });
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = Some(AudioThread { stop, join });
    }

    /// Stops audio capture and waits for it to end. Harmless when none is running.
    pub fn stop_audio(&self) {
        let running = self.audio.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(a) = running {
            a.stop.store(true, Relaxed);
            let _ = a.join.join();
        }
    }

    pub fn audio_running(&self) -> bool {
        self.audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The session's bulk allocation (§4.9), for file and clipboard transfers.
    pub fn bulk_rate(&self) -> crate::bulk::HostBulkRate {
        crate::bulk::HostBulkRate(self.rate.clone())
    }

    /// §4.5 side effects of a path switch: restarts the connection's rate controller once
    /// at 70% and requests a recovery keyframe on every active video stream.
    pub fn path_switched(&self) {
        self.rate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_path_switch(Instant::now());
        let map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        for st in map.values() {
            let _ = st.cmds.send(Cmd::PathSwitched);
        }
    }

    pub fn rate_snapshot(&self) -> RateSnapshot {
        let rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        RateSnapshot {
            target_bps: rate.target_bps(),
            link_bps: rate.link_capacity_bps(),
            stalls: rate.stalls(),
            queue_ms: rate.queue_delay_ms(),
            loss: rate.loss_ewma(),
        }
    }

    pub fn round_trip(&self) -> Duration {
        self.tx.conn.rtt()
    }

    pub fn set_max_bps(&self, max_bps: u64) {
        self.rate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_max_bps(max_bps);
    }

    /// Updates the connection's desired aggregate bitrate when resolution, frame rate,
    /// or stream count changes.
    pub fn set_wanted_bps(&self, wanted_bps: u64) {
        self.rate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_wanted_bps(wanted_bps, Instant::now());
    }

    /// Shuts down audio, all active streams, and the connection transport threads.
    pub fn shutdown(&self) {
        self.stop_audio();
        self.stop.store(true, Relaxed);
        let slots = std::mem::take(&mut *self.slots.lock().unwrap_or_else(|e| e.into_inner()));
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        for (_, slot) in slots {
            slot.stop.store(true, Relaxed);
            let _ = slot.join.join();
        }
        let threads = std::mem::take(
            &mut *self
                .transport_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for t in threads {
            let _ = t.join();
        }
    }

    pub fn stop(self) {
        self.shutdown();
    }
}

/// Single-stream facade over [`HostTransport`], kept for callers and tests that run one
/// video stream per connection.
pub struct HostMedia {
    transport: HostTransport,
    stream: HostStreamHandle,
    pub stats: Arc<HostStats>,
    pub audio_stats: Arc<AudioStats>,
}

impl HostMedia {
    /// `on_pointer` runs on the receive thread and must not block.
    pub fn spawn(
        conn: Connection,
        capturer: Box<dyn Capturer>,
        encoder: Box<dyn Encoder>,
        params: HostParams,
        on_pointer: Box<dyn Fn(Pointer) + Send>,
    ) -> Self {
        Self::spawn_with(
            conn,
            capturer,
            encoder,
            params,
            on_pointer,
            HostOptions::default(),
        )
    }

    /// [`Self::spawn`], with rebuilding after display changes and thread setup.
    pub fn spawn_with(
        conn: Connection,
        capturer: Box<dyn Capturer>,
        encoder: Box<dyn Encoder>,
        params: HostParams,
        on_pointer: Box<dyn Fn(Pointer) + Send>,
        options: HostOptions,
    ) -> Self {
        let transport = HostTransport::new(
            conn,
            params.mode,
            params.rate,
            on_pointer,
            options.thread_init,
        );
        let audio_stats = transport.audio_stats.clone();
        let stream = transport.add_stream(capturer, encoder, params, options);
        let stats = stream.stats.clone();
        Self {
            transport,
            stream,
            stats,
            audio_stats,
        }
    }

    /// Notes user input on this session so [`EncodeBudget`] prioritizes this stream.
    pub fn note_input(&self) {
        self.stream.note_input();
    }

    pub fn start_audio(&self, capture: Box<dyn AudioCapture>, encoder: Box<dyn AudioEncoder>) {
        self.transport.start_audio(capture, encoder);
    }

    pub fn stop_audio(&self) {
        self.transport.stop_audio();
    }

    pub fn audio_running(&self) -> bool {
        self.transport.audio_running()
    }

    pub fn bulk_rate(&self) -> crate::bulk::HostBulkRate {
        self.transport.bulk_rate()
    }

    pub fn path_switched(&self) {
        self.transport.path_switched();
    }

    pub fn rate_snapshot(&self) -> RateSnapshot {
        self.transport.rate_snapshot()
    }

    pub fn round_trip(&self) -> Duration {
        self.transport.round_trip()
    }

    pub fn set_max_bps(&self, max_bps: u64) {
        self.transport.set_max_bps(max_bps);
    }

    pub fn request_rebuild(&self, reason: RebuildReason) {
        self.stream.request_rebuild(reason);
    }

    pub fn stop(self) {
        self.transport.stop();
    }

    pub fn shutdown(&self) {
        self.transport.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_audio(
    mut capture: Box<dyn AudioCapture>,
    mut encoder: Box<dyn AudioEncoder>,
    tx: Arc<DatagramTx>,
    rate: Arc<Mutex<RateController>>,
    base: Instant,
    stop: Arc<AtomicBool>,
    session_stop: Arc<AtomicBool>,
    stats: Arc<AudioStats>,
) {
    let mut framer = Framer::default();
    let mut packetizer = AudioPacketizer::new(base);
    let (mut opus, mut datagram) = (Vec::with_capacity(1500), Vec::with_capacity(1500));
    while !stop.load(Relaxed) && !session_stop.load(Relaxed) {
        let chunk = match capture.next(Duration::from_millis(50)) {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(_) => return,
        };
        let mut failed = false;
        framer.push(&chunk, |pcm, at| {
            if failed {
                return;
            }
            stats.frames.fetch_add(1, Relaxed);
            opus.clear();
            if encoder.encode(pcm, &mut opus).is_err() {
                stats.encode_errors.fetch_add(1, Relaxed);
                return;
            }
            if opus.is_empty() {
                return; // the codec is still filling its look-ahead
            }
            datagram.clear();
            packetizer.packet(&opus, at, &mut datagram);
            if tx.conn.datagram_send_buffer_space() < datagram.len() {
                stats.dropped.fetch_add(1, Relaxed);
                return;
            }
            match tx.send(Bytes::copy_from_slice(&datagram), 0, None, &rate) {
                Ok(()) => {
                    stats.packets.fetch_add(1, Relaxed);
                }
                Err(_) => failed = true,
            }
        });
        if failed {
            return;
        }
    }
}

fn spawn(name: &str, init: Option<fn()>, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if let Some(init) = init {
                init();
            }
            f()
        })
        .expect("spawn thread")
}

struct QuicSink {
    stream: u8,
    stream_gen: u64,
    tx: SyncSender<QueuedFrame>,
    depth: Arc<AtomicUsize>,
    fps: Arc<AtomicU32>,
    stats: Arc<HostStats>,
}

impl FrameSink for QuicSink {
    fn has_room(&self) -> bool {
        self.depth.load(Relaxed) < MAX_QUEUED_FRAMES
    }
    fn push(&mut self, frame: EncodedFrame) {
        self.depth.fetch_add(1, Relaxed);
        let q = QueuedFrame {
            stream: self.stream,
            stream_gen: self.stream_gen,
            frame,
            depth: self.depth.clone(),
            fps: self.fps.clone(),
            stats: self.stats.clone(),
        };
        // Only one producer per stream and `has_room` passed, so this cannot block for long.
        if self.tx.send(q).is_err() {
            self.depth.fetch_sub(1, Relaxed);
        }
    }
}

/// Holds the place of the capture and encode stages while they are rebuilt: the old
/// ones are let go first, since some platforms allow only one at a time (DXGI desktop
/// duplication: one per display per process). Never used to capture or encode.
struct Released;

impl Capturer for Released {
    fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
        Ok(CaptureEvent::Idle)
    }
}

impl Encoder for Released {
    fn caps(&self) -> nexa_media::EncoderCaps {
        nexa_media::EncoderCaps::default()
    }
    fn encode(
        &mut self,
        _: &CapturedFrame,
        _: nexa_media::FrameId,
        _: EncodeOpts,
        _: &mut Vec<u8>,
    ) -> nexa_media::Result<nexa_media::EncodedMeta> {
        Err(MediaError::Other("no encoder while rebuilding".into()))
    }
    fn set_bitrate(&mut self, _: u32) -> nexa_media::Result<()> {
        Ok(())
    }
    fn invalidate_from(
        &mut self,
        _: nexa_media::FrameId,
    ) -> nexa_media::Result<nexa_media::Recovery> {
        Err(MediaError::Other("no encoder while rebuilding".into()))
    }
    fn on_frame_acked(&mut self, _: nexa_media::FrameId) {}
    fn force_idr(&mut self) {}
}

/// Sends the frames the encoder finished late (`Encoder::take_ready`), each as a frame
/// of its own and in order, stamped with `captured_at` (the newest capture they could
/// show). False when the encoder failed, and the next frame must be a key frame.
#[allow(clippy::too_many_arguments)]
fn send_ready(
    encoder: &mut dyn Encoder,
    sink: &mut dyn FrameSink,
    buf: &mut Vec<u8>,
    next_id: &mut u32,
    ref_epoch: u8,
    captured_at: Instant,
    base: Instant,
    stats: &HostStats,
) -> bool {
    loop {
        buf.clear();
        match encoder.take_ready(*next_id, buf) {
            Ok(Some(meta)) => {
                sink.push(EncodedFrame {
                    frame_id: *next_id,
                    flags: if meta.key { flags::IDR } else { 0 },
                    ref_epoch,
                    capture_ts_us: captured_at.saturating_duration_since(base).as_micros() as u32,
                    data: buf.clone(),
                });
                *next_id = next_id.wrapping_add(1);
                stats.encoded.fetch_add(1, Relaxed);
                stats.late_frames.fetch_add(1, Relaxed);
            }
            Ok(None) => return true,
            Err(_) => {
                stats.encoder_errors.fetch_add(1, Relaxed);
                return false;
            }
        }
    }
}

fn frame_interval(fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps.max(1)))
}

struct Pipeline {
    stream: u8,
    capturer: Box<dyn Capturer>,
    encoder: Box<dyn Encoder>,
    rebuilder: Option<Box<dyn StreamRebuilder>>,
    rate: Arc<Mutex<RateController>>,
    streams: Arc<Mutex<HashMap<u8, StreamTxState>>>,
    fps: Arc<AtomicU32>,
    pixels: Arc<AtomicU64>,
    budget: Option<StreamBudgetGuard>,
}

#[cfg(test)]
fn run_encoder(
    pipeline: Pipeline,
    sink: Box<dyn FrameSink>,
    cmds: Receiver<Cmd>,
    base: Instant,
    conn_stop: Arc<AtomicBool>,
    stream_stop: Arc<AtomicBool>,
    stats: Arc<HostStats>,
) {
    run_encoder_with_counter(pipeline, sink, cmds, base, conn_stop, stream_stop, stats, None);
}

#[allow(clippy::too_many_arguments)]
fn run_encoder_with_counter(
    pipeline: Pipeline,
    mut sink: Box<dyn FrameSink>,
    cmds: Receiver<Cmd>,
    base: Instant,
    conn_stop: Arc<AtomicBool>,
    stream_stop: Arc<AtomicBool>,
    stats: Arc<HostStats>,
    frame_id_counter: Option<Arc<AtomicU32>>,
) {
    // Scheduled as media work (MMCSS on Windows): frames go on time.
    nexa_media::media_thread();
    let Pipeline {
        stream: stream_id,
        mut capturer,
        mut encoder,
        mut rebuilder,
        rate,
        streams,
        fps,
        pixels,
        budget,
    } = pipeline;
    let mut effective_fps = fps.load(Relaxed).max(1);
    let mut current_degrade_rung = 0u8;
    let mut interval = frame_interval(effective_fps);
    let mut pending_rebuild: Option<RebuildReason> = None;
    // Set while the display cannot be captured for now: the next try.
    let mut retry_at: Option<Instant> = None;
    let mut recovery = SenderRecovery::new();
    let mut next_id = frame_id_counter
        .as_ref()
        .map_or(0u32, |c| c.load(Relaxed));
    let mut last: Option<(NativeImage, Instant)> = None;
    let mut unsent_content = false;
    let mut recovery_pending = false;
    let mut force_key = false;
    let mut damage_gap = false;
    let mut refresh_step = IDLE_REFRESH_AFTER.len();
    let mut last_content = Instant::now();
    let mut buf = Vec::with_capacity(1 << 20);
    let mut deferred_cmds: VecDeque<Cmd> = VecDeque::new();

    while !conn_stop.load(Relaxed) && !stream_stop.load(Relaxed) {
        while let Some(cmd) = deferred_cmds.pop_front().or_else(|| cmds.try_recv().ok()) {
            match cmd {
                Cmd::SetBitrate(bps) => {
                    if encoder.set_bitrate(bps).is_err() {
                        stats.encoder_errors.fetch_add(1, Relaxed);
                    }
                }
                Cmd::Rebuild(reason) => pending_rebuild = Some(reason),
                Cmd::PathSwitched => {
                    // `HostTransport::path_switched` already applied the connection-wide
                    // 70% rate backoff once; each stream emits a fresh key frame.
                    force_key = true;
                    recovery_pending = true;
                }
                Cmd::Report(r) if r.kind == ReportKind::FrameAck => {
                    encoder.on_frame_acked(r.last_good_frame)
                }
                Cmd::Report(r) => match recovery.on_report(&r, Instant::now()) {
                    SenderAction::None => {}
                    SenderAction::Invalidate { first_lost } => {
                        stats.recoveries.fetch_add(1, Relaxed);
                        if encoder.invalidate_from(first_lost).is_err() {
                            stats.encoder_errors.fetch_add(1, Relaxed);
                            force_key = true;
                        }
                        recovery_pending = true;
                    }
                    SenderAction::ForceIdr => {
                        stats.idrs.fetch_add(1, Relaxed);
                        force_key = true;
                        recovery_pending = true;
                    }
                },
            }
        }

        if let Some(at) = retry_at {
            let now = Instant::now();
            if now < at {
                // Short naps, so commands and a stop are still seen.
                thread::sleep((at - now).min(Duration::from_millis(50)));
                continue;
            }
        }
        if let Some(reason) = pending_rebuild.take() {
            let Some(rebuilder) = rebuilder.as_mut() else {
                return;
            };
            // The old stages go first: the new capture may need the display to itself.
            drop(std::mem::replace(&mut capturer, Box::new(Released)));
            drop(std::mem::replace(&mut encoder, Box::new(Released)));
            let new = match rebuilder.rebuild(reason) {
                Ok(new) => new,
                // The display comes back by itself; a newer request replaces this one.
                Err(MediaError::Unavailable(_)) => {
                    pending_rebuild = Some(reason);
                    retry_at = Some(Instant::now() + UNAVAILABLE_RETRY);
                    continue;
                }
                Err(_) => return,
            };
            retry_at = None;
            capturer = new.capturer;
            encoder = new.encoder;
            effective_fps = new.fps.max(1);
            current_degrade_rung = new.degrade_rung;
            interval = frame_interval(effective_fps);
            fps.store(effective_fps, Relaxed);
            stats.effective_fps.store(effective_fps, Relaxed);
            pixels.store(
                u64::from(new.size.0.max(640)) * u64::from(new.size.1.max(360)),
                Relaxed,
            );
            if let Some(ref g) = budget {
                g.budget().update_pipeline(
                    g.id(),
                    encoder.caps().hardware,
                    new.size.0,
                    new.size.1,
                    effective_fps,
                    current_degrade_rung,
                );
            }
            let now = Instant::now();
            let alloc = {
                let mut r = rate.lock().unwrap();
                r.set_mode(new.mode);
                r.allocation(now)
            };
            // Reset this stream's encoder throttle, discard any stale pre-rebuild
            // `Cmd::SetBitrate` commands queued while `rebuilder.rebuild()` ran (preserving
            // all other commands in order), and apply the current share right away so the
            // rebuilt encoder and logged `encoder_bps` never diverge.
            let initial_bps = {
                let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = map.get_mut(&stream_id) {
                    st.throttle.reset();
                }
                let share = stream_video_share(&map, stream_id, alloc.video_bps, now);
                if let Some(st) = map.get_mut(&stream_id) {
                    st.throttle.update(share, now);
                }
                while let Ok(cmd) = cmds.try_recv() {
                    if !matches!(cmd, Cmd::SetBitrate(_)) {
                        deferred_cmds.push_back(cmd);
                    }
                }
                share
            };
            stats.encoder_bps.store(initial_bps, Relaxed);
            if encoder
                .set_bitrate(initial_bps.min(u64::from(u32::MAX)) as u32)
                .is_err()
            {
                stats.encoder_errors.fetch_add(1, Relaxed);
            }
            // The old frame has the old size, and the new session starts clean.
            last = None;
            unsent_content = false;
            recovery_pending = false;
            force_key = true;
            damage_gap = false;
            refresh_step = IDLE_REFRESH_AFTER.len();
            continue;
        }

        // An idle refresh, not a new picture (`flags::REPEAT`).
        let mut repeat = false;
        let mut frame = match capturer.next(interval * 2) {
            Ok(CaptureEvent::Frame(f)) => {
                if let Some(d) = crate::typing::picture(f.captured_at) {
                    let us = d.as_micros() as u64;
                    stats.typed.fetch_add(1, Relaxed);
                    stats.typed_us.fetch_add(us, Relaxed);
                    stats.typed_max_us.fetch_max(us, Relaxed);
                }
                if let Some(d) = crate::typing::click_picture(f.captured_at) {
                    let us = d.as_micros() as u64;
                    stats.clicked.fetch_add(1, Relaxed);
                    stats.clicked_us.fetch_add(us, Relaxed);
                    stats.clicked_max_us.fetch_max(us, Relaxed);
                }
                last = Some((f.image.clone(), f.captured_at));
                last_content = Instant::now();
                refresh_step = 0;
                f
            }
            Ok(CaptureEvent::Idle) => {
                // A frame the encoder held goes now, not with the next change, which on a
                // still screen can be seconds away.
                if let Some((_, captured_at)) = &last
                    && !send_ready(
                        &mut *encoder,
                        &mut *sink,
                        &mut buf,
                        &mut next_id,
                        recovery.epoch(),
                        *captured_at,
                        base,
                        &stats,
                    )
                {
                    force_key = true;
                }
                if let Some(ref c) = frame_id_counter {
                    c.store(next_id, Relaxed);
                }
                let refresh_due = refresh_step < IDLE_REFRESH_AFTER.len()
                    && last_content.elapsed() >= IDLE_REFRESH_AFTER[refresh_step];
                let retry_unsent = unsent_content && sink.has_room();
                let should_send = retry_unsent || recovery_pending || (refresh_due && sink.has_room());
                let Some((image, captured_at)) = last.clone().filter(|_| should_send) else {
                    continue;
                };
                if refresh_due && !retry_unsent && sink.has_room() {
                    refresh_step += 1;
                    stats.idle_refreshes.fetch_add(1, Relaxed);
                }
                repeat = !retry_unsent;
                CapturedFrame {
                    image,
                    captured_at,
                    dirty: Vec::new(),
                }
            }
            Ok(CaptureEvent::ModeChanged(mode)) => {
                pending_rebuild = Some(RebuildReason::ModeChanged(mode));
                if rebuilder.is_none() {
                    stats.capture_lost.fetch_add(1, Relaxed);
                    return;
                }
                continue;
            }
            Ok(CaptureEvent::AccessLost) | Err(_) => {
                stats.capture_lost.fetch_add(1, Relaxed);
                pending_rebuild = Some(RebuildReason::AccessLost);
                if rebuilder.is_none() {
                    return;
                }
                continue;
            }
        };

        if !sink.has_room() {
            // `capturer.next()` already advanced its sequence state, so the next frame's
            // incremental `dirty` rects would omit this skipped frame's damage. Mark
            // `unsent_content` so even if backpressure outlasts all idle refreshes, the
            // latest desktop frame is still delivered as soon as room returns.
            damage_gap = true;
            unsent_content = true;
            stats.skipped_no_room.fetch_add(1, Relaxed);
            continue;
        }
        if damage_gap {
            frame.dirty.clear();
        }
        buf.clear();
        let started = Instant::now();
        let encoded = encoder.encode(&frame, next_id, EncodeOpts { force_key }, &mut buf);
        let encode_elapsed = started.elapsed();
        stats
            .encode_us
            .fetch_add(encode_elapsed.as_micros() as u64, Relaxed);
        match encoded {
            Ok(meta) => {
                damage_gap = false;
                unsent_content = false;
                let mut f = 0;
                if meta.key {
                    f |= flags::IDR;
                }
                if recovery_pending || meta.recovery_point {
                    f |= flags::RECOVERY_POINT;
                }
                if repeat {
                    f |= flags::REPEAT;
                }
                sink.push(EncodedFrame {
                    frame_id: next_id,
                    flags: f,
                    ref_epoch: recovery.epoch(),
                    capture_ts_us: frame
                        .captured_at
                        .saturating_duration_since(base)
                        .as_micros() as u32,
                    data: buf.clone(),
                });
                next_id = next_id.wrapping_add(1);
                force_key = false;
                recovery_pending = false;
                stats.encoded.fetch_add(1, Relaxed);
                // And whatever else is ready: a late frame's output came first.
                if !send_ready(
                    &mut *encoder,
                    &mut *sink,
                    &mut buf,
                    &mut next_id,
                    recovery.epoch(),
                    frame.captured_at,
                    base,
                    &stats,
                ) {
                    force_key = true;
                }
                if let Some(ref c) = frame_id_counter {
                    c.store(next_id, Relaxed);
                }
                // Report active content frame CPU busy time (never idle-refresh repeats)
                // to the single host-wide EncodeBudget actuator.
                if !repeat
                    && let Some(ref g) = budget
                {
                    let directive = g.budget().report_frame(g.id(), encode_elapsed, Instant::now());
                    if directive.target_fps != effective_fps {
                        effective_fps = directive.target_fps.max(1);
                        interval = frame_interval(effective_fps);
                        capturer.set_fps(effective_fps);
                        encoder.set_fps(effective_fps);
                        fps.store(effective_fps, Relaxed);
                        stats.effective_fps.store(effective_fps, Relaxed);
                    }
                    if directive.target_degrade_rung != current_degrade_rung
                        && rebuilder.is_some()
                        && pending_rebuild.is_none()
                    {
                        pending_rebuild = Some(RebuildReason::Overload {
                            degrade_rung: directive.target_degrade_rung,
                        });
                    }
                }
            }
            // Nothing was produced and the reference chain is intact, though the encoder
            // may not have ingested this frame's incremental damage.
            Err(MediaError::FrameDropped) => {
                damage_gap = true;
                unsent_content = false;
            }
            Err(MediaError::NeedsRebuild(msg)) => {
                damage_gap = true;
                let transient = msg.starts_with("transient:");
                eprintln!("nexa-session: encoder requested rebuild ({msg})");
                pending_rebuild = Some(RebuildReason::EncoderFallback { transient });
                if rebuilder.is_none() {
                    stats.encoder_errors.fetch_add(1, Relaxed);
                    return;
                }
                continue;
            }
            Err(_) => {
                damage_gap = true;
                stats.encoder_errors.fetch_add(1, Relaxed);
                force_key = true;
            }
        }
    }
}

/// Computes a single stream's current share of `total_video_bps` using the same
/// pixel-area, recent-activity, and input-focus weights as [`distribute_video_bps`].
fn stream_video_share(
    streams: &HashMap<u8, StreamTxState>,
    stream_id: u8,
    total_video_bps: u64,
    now: Instant,
) -> u64 {
    let n = streams.len();
    if n <= 1 {
        return total_video_bps;
    }
    let floor = (total_video_bps / n as u64).min(300_000);
    let pool = total_video_bps.saturating_sub(floor * n as u64);
    let mut sum_w = 0.0f64;
    let mut my_w = 0.0f64;
    for (&id, st) in streams.iter() {
        let base_w = st.pixels.load(Relaxed).max(640 * 360) as f64;
        let active = now.saturating_duration_since(st.last_active_at) <= Duration::from_secs(2);
        let activity_mult = if active { 1.0 } else { 0.15 };
        let focus_mult = if st
            .last_input_at
            .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
        {
            1.5
        } else {
            1.0
        };
        let w = base_w * activity_mult * focus_mult;
        if id == stream_id {
            my_w = w;
        }
        sum_w += w;
    }
    floor + ((pool as f64) * (my_w / sum_w.max(1.0))) as u64
}

/// Allocates the connection-wide `video_bps` budget across all active streams on the
/// connection, weighted by pixel area, recent frame activity, and recent input focus.
fn distribute_video_bps(
    streams: &mut HashMap<u8, StreamTxState>,
    total_video_bps: u64,
    now: Instant,
) {
    let n = streams.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        if let Some(st) = streams.values_mut().next() {
            let capped = total_video_bps.min(st.ceiling_bps.load(Relaxed));
            if let Some(bps) = st.throttle.update(capped, now) {
                st.stats.encoder_bps.store(bps, Relaxed);
                let _ = st
                    .cmds
                    .send(Cmd::SetBitrate(bps.min(u64::from(u32::MAX)) as u32));
            }
        }
        return;
    }

    let floor = (total_video_bps / n as u64).min(300_000);
    let mut weights: Vec<(u8, f64, u64)> = Vec::with_capacity(n);
    for (&id, st) in streams.iter() {
        let base_w = st.pixels.load(Relaxed).max(640 * 360) as f64;
        let active = now.saturating_duration_since(st.last_active_at) <= Duration::from_secs(2);
        let activity_mult = if active { 1.0 } else { 0.15 };
        let focus_mult = if st
            .last_input_at
            .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
        {
            1.5
        } else {
            1.0
        };
        let ceil = st.ceiling_bps.load(Relaxed).max(floor);
        weights.push((id, base_w * activity_mult * focus_mult, ceil));
    }
    let mut allocated: HashMap<u8, u64> = weights.iter().map(|&(id, _, _)| (id, floor)).collect();
    let mut remaining = total_video_bps.saturating_sub(floor * n as u64);
    // Distribute remaining bandwidth proportionally while honoring every stream's ceiling.
    for _ in 0..3 {
        if remaining == 0 {
            break;
        }
        let uncapped_sum: f64 = weights
            .iter()
            .filter(|&&(id, _, ceil)| allocated[&id] < ceil)
            .map(|&(_, w, _)| w)
            .sum();
        if uncapped_sum <= 0.0 {
            break;
        }
        let mut used = 0u64;
        for &(id, w, ceil) in &weights {
            let cur = allocated[&id];
            if cur >= ceil {
                continue;
            }
            let room = ceil - cur;
            let add = (((remaining as f64) * (w / uncapped_sum)) as u64).min(room);
            allocated.insert(id, cur + add);
            used += add;
        }
        if used == 0 {
            break;
        }
        remaining = remaining.saturating_sub(used);
    }
    for (id, share) in allocated {
        if let Some(st) = streams.get_mut(&id)
            && let Some(bps) = st.throttle.update(share, now)
        {
            st.stats.encoder_bps.store(bps, Relaxed);
            let _ = st
                .cmds
                .send(Cmd::SetBitrate(bps.min(u64::from(u32::MAX)) as u32));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tx(
    conn: Connection,
    tx: Arc<DatagramTx>,
    frames: Receiver<QueuedFrame>,
    rate: Arc<Mutex<RateController>>,
    streams: Arc<Mutex<HashMap<u8, StreamTxState>>>,
    stop: Arc<AtomicBool>,
) {
    // Scheduled as media work (MMCSS on Windows): frames go on time.
    nexa_media::media_thread();
    let mut packetizer = Packetizer::default();
    let mut last_capture_us: HashMap<u8, u32> = HashMap::new();
    let mut last_conn_tx: Option<Instant> = None;

    while !stop.load(Relaxed) {
        let q = match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(q) => q,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                rate.lock().unwrap().set_send_backlog(false);
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let f = q.frame;
        let stream = q.stream;
        let stream_gen = q.stream_gen;
        let depth = q.depth;
        let fps = q.fps;
        let stats = q.stats;
        let now = Instant::now();
        // Drop stale frames queued before a stream was closed or replaced on this slot.
        let (slot_live, alloc) = {
            let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
            let live = map.get(&stream).is_some_and(|st| st.stream_gen == stream_gen);
            if !live {
                depth.fetch_sub(1, Relaxed);
                continue;
            }
            let alloc = {
                let mut rate = rate.lock().unwrap();
                rate.set_send_backlog(depth.load(Relaxed) > 1);
                rate.allocation(now)
            };
            if let Some(st) = map.get_mut(&stream)
                && f.flags & flags::REPEAT == 0
            {
                st.last_active_at = now;
            }
            distribute_video_bps(&mut map, alloc.video_bps, now);
            (live, alloc)
        };
        if !slot_live {
            depth.fetch_sub(1, Relaxed);
            continue;
        }
        let Some(max_dg) = conn.max_datagram_size() else {
            return;
        };
        let info = FrameInfo {
            stream,
            flags: f.flags,
            ref_epoch: f.ref_epoch,
            frame_id: f.frame_id,
            capture_ts_us: f.capture_ts_us,
        };
        let interval = frame_interval(fps.load(Relaxed));
        // The time this frame covers: since the one before it on this stream, by capture time.
        let covers = last_capture_us.get(&stream).copied().map_or(Duration::MAX, |last| {
            let since = f.capture_ts_us.wrapping_sub(last) as i32;
            Duration::from_micros(since.max(0) as u64)
        });
        last_capture_us.insert(stream, f.capture_ts_us);
        // §4.9 recovery probes: account against a single connection-wide elapsed-time
        // budget across all streams so N concurrent streams do not multiply probe traffic.
        let conn_covers = last_conn_tx.map_or(covers, |prev| now.saturating_duration_since(prev));
        last_conn_tx = Some(now);
        let wire = (f.data.len() as f64 * (1.0 + alloc.fec_ratio)) as u64;
        let padding = rate
            .lock()
            .unwrap()
            .recovery_fill_bytes(wire, conn_covers, interval, now) as usize;
        let Ok(packets) =
            packetizer.packetize_padded(&f.data, info, alloc.fec_ratio, padding, max_dg)
        else {
            depth.fetch_sub(1, Relaxed);
            continue;
        };
        let bytes: u64 = packets.iter().map(|x| x.len() as u64).sum();
        let window = rate
            .lock()
            .unwrap()
            .pacing_window(bytes, interval, covers, now);
        let start = Instant::now();
        let n = packets.len();
        for (i, pkt) in packets.into_iter().enumerate() {
            let due = start + window.mul_f64(i as f64 / n as f64);
            if due > Instant::now() + Duration::from_micros(500) {
                wait_until(due);
            }
            // send_datagram silently drops the oldest queued datagram when full.
            let mut blocked = false;
            while conn.datagram_send_buffer_space() < pkt.len() {
                if stop.load(Relaxed) || conn.close_reason().is_some() {
                    return;
                }
                if !std::mem::replace(&mut blocked, true) {
                    // QUIC is not taking what the pacer hands it: behind, not idle.
                    rate.lock().unwrap().set_send_backlog(true);
                }
                thread::sleep(Duration::from_micros(100));
            }
            let len = pkt.len() as u64;
            if tx.send(pkt, stream, Some(f.frame_id), &rate).is_err() {
                return;
            }
            stats.packets.fetch_add(1, Relaxed);
            stats.bytes_sent.fetch_add(len, Relaxed);
        }
        depth.fetch_sub(1, Relaxed);
    }
}

/// `base` is the clock `capture_ts_us` counts from, so the viewer's clock offset
/// from `ClockPong` lines up with capture times (§6.1 cross-machine segments).
fn run_back(
    conn: Connection,
    rate: Arc<Mutex<RateController>>,
    streams: Arc<Mutex<HashMap<u8, StreamTxState>>>,
    on_pointer: Box<dyn Fn(Pointer) + Send>,
    base: Instant,
    stop: Arc<AtomicBool>,
    transport_malformed: Arc<AtomicU64>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        while !stop.load(Relaxed) {
            let d = match tokio::time::timeout(Duration::from_millis(100), conn.read_datagram())
                .await
            {
                Err(_) => continue,
                Ok(Err(_)) => {
                    stop.store(true, Relaxed);
                    return;
                }
                Ok(Ok(d)) => d,
            };
            let ok = match d.first() {
                Some(&datagram::TYPE_FEEDBACK) => TransportFeedback::parse(&d)
                    .map(|fb| rate.lock().unwrap().on_feedback(&fb, Instant::now()))
                    .is_ok(),
                Some(&datagram::TYPE_VIDEO_REPORT) => VideoReport::parse(&d)
                    .map(|r| {
                        let map = streams.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(st) = map.get(&r.stream) {
                            let _ = st.cmds.send(Cmd::Report(r));
                        }
                    })
                    .is_ok(),
                Some(&datagram::TYPE_POINTER) => Pointer::parse(&d)
                    .map(|p| {
                        let now = Instant::now();
                        {
                            let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
                            let key = if map.contains_key(&p.display) {
                                p.display
                            } else {
                                0
                            };
                            if let Some(st) = map.get_mut(&key) {
                                st.last_input_at = Some(now);
                                if let Some((ref budget, id)) = st.budget_slot {
                                    budget.note_input(id, now);
                                }
                            }
                        }
                        on_pointer(p);
                    })
                    .is_ok(),
                Some(&datagram::TYPE_CLOCK) => match Clock::parse(&d) {
                    Ok(Clock::Ping { t1 }) => {
                        let t = base.elapsed().as_micros() as u64;
                        let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(
                            &Clock::Pong { t1, t2: t, t3: t }.to_bytes(),
                        ));
                        true
                    }
                    Ok(_) => true,
                    Err(_) => false,
                },
                _ => false,
            };
            if !ok {
                transport_malformed.fetch_add(1, Relaxed);
                let map = streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = map.get(&0).or_else(|| map.values().next()) {
                    st.stats.malformed.fetch_add(1, Relaxed);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use nexa_media::{CpuFrame, EncodedMeta, EncoderCaps, FrameId, Recovery};

    use super::*;

    /// Delivers small frames; the first look reports the display lost if asked.
    struct Screen {
        lost: bool,
    }

    impl Capturer for Screen {
        fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
            if std::mem::take(&mut self.lost) {
                return Ok(CaptureEvent::AccessLost);
            }
            thread::sleep(Duration::from_millis(5));
            Ok(CaptureEvent::Frame(CapturedFrame {
                image: NativeImage::Cpu(Arc::new(CpuFrame {
                    width: 2,
                    height: 2,
                    y: vec![0; 4],
                    uv: vec![0; 2],
                })),
                captured_at: Instant::now(),
                dirty: Vec::new(),
            }))
        }
    }

    struct Plain;

    impl Encoder for Plain {
        fn caps(&self) -> EncoderCaps {
            EncoderCaps::default()
        }
        fn encode(
            &mut self,
            _: &CapturedFrame,
            frame_id: FrameId,
            opts: EncodeOpts,
            out: &mut Vec<u8>,
        ) -> nexa_media::Result<EncodedMeta> {
            out.push(0);
            Ok(EncodedMeta {
                frame_id,
                key: opts.force_key,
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

    struct Collect(Arc<Mutex<Vec<EncodedFrame>>>);

    impl FrameSink for Collect {
        fn has_room(&self) -> bool {
            true
        }
        fn push(&mut self, frame: EncodedFrame) {
            self.0.lock().unwrap().push(frame);
        }
    }

    /// Fails the first `failing` tries with `error`, then gives a working screen.
    struct Rebuilds {
        failing: u32,
        error: MediaError,
        tries: Arc<AtomicU32>,
    }

    impl StreamRebuilder for Rebuilds {
        fn rebuild(&mut self, _: RebuildReason) -> nexa_media::Result<Rebuilt> {
            if self.tries.fetch_add(1, Relaxed) < self.failing {
                return Err(self.error.clone());
            }
            Ok(Rebuilt {
                capturer: Box::new(Screen { lost: false }),
                encoder: Box::new(Plain),
                mode: Mode::Game,
                fps: 60,
                size: (1920, 1080),
                degrade_rung: 0,
            })
        }
    }

    struct Running {
        frames: Arc<Mutex<Vec<EncodedFrame>>>,
        tries: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
        thread: JoinHandle<()>,
    }

    /// The capture thread on a display that is lost at once, with `rebuilds` failing.
    fn lose_display(failing: u32, error: MediaError) -> Running {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let tries = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(Screen { lost: true }),
            encoder: Box::new(Plain),
            rebuilder: Some(Box::new(Rebuilds {
                failing,
                error,
                tries: tries.clone(),
            })),
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 10_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Game,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(60)),
            pixels: Arc::new(AtomicU64::new(1920 * 1080)),
            budget: None,
        };
        // Kept open so the thread never sees its commands end.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        std::mem::forget(cmd_tx);
        let (sink, s) = (Box::new(Collect(frames.clone())), stop.clone());
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                Arc::new(HostStats::default()),
            )
        });
        Running {
            frames,
            tries,
            stop,
            thread,
        }
    }

    fn wait_for(what: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if what() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Five frames, then a still screen.
    struct FiveThenStill(u32);

    impl Capturer for FiveThenStill {
        fn next(&mut self, timeout: Duration) -> nexa_media::Result<CaptureEvent> {
            if self.0 >= 5 {
                thread::sleep(timeout.min(Duration::from_millis(10)));
                return Ok(CaptureEvent::Idle);
            }
            self.0 += 1;
            thread::sleep(Duration::from_millis(5));
            Ok(CaptureEvent::Frame(CapturedFrame {
                image: NativeImage::Cpu(Arc::new(CpuFrame {
                    width: 2,
                    height: 2,
                    y: vec![0; 4],
                    uv: vec![0; 2],
                })),
                captured_at: Instant::now(),
                dirty: Vec::new(),
            }))
        }
    }

    /// As an asynchronous hardware encoder: each frame's output is ready some time after
    /// it goes in, the second one late; an encode returns the oldest ready output, or
    /// says the frame was held back.
    struct Late {
        n: u8,
        queue: std::collections::VecDeque<(u8, Instant)>,
    }

    impl Late {
        fn ready(&mut self, out: &mut Vec<u8>) -> bool {
            match self.queue.front() {
                Some(&(n, at)) if Instant::now() >= at => {
                    self.queue.pop_front();
                    out.push(n);
                    true
                }
                _ => false,
            }
        }
    }

    impl Encoder for Late {
        fn caps(&self) -> EncoderCaps {
            EncoderCaps::default()
        }
        fn encode(
            &mut self,
            _: &CapturedFrame,
            frame_id: FrameId,
            _: EncodeOpts,
            out: &mut Vec<u8>,
        ) -> nexa_media::Result<EncodedMeta> {
            self.n += 1;
            let late = if self.n == 2 { 80 } else { 0 };
            self.queue
                .push_back((self.n, Instant::now() + Duration::from_millis(late)));
            if !self.ready(out) {
                return Err(MediaError::FrameDropped);
            }
            Ok(EncodedMeta {
                frame_id,
                key: false,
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
        fn take_ready(
            &mut self,
            frame_id: FrameId,
            out: &mut Vec<u8>,
        ) -> nexa_media::Result<Option<EncodedMeta>> {
            Ok(self.ready(out).then_some(EncodedMeta {
                frame_id,
                key: false,
                recovery_point: false,
            }))
        }
    }

    #[test]
    fn frames_an_encoder_finishes_late_all_go_and_none_waits_for_the_next_change() {
        // One late frame used to leave every later one a frame behind for the rest of the
        // session, and on a still screen the last change never went at all.
        let frames = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(FiveThenStill(0)),
            encoder: Box::new(Late {
                n: 0,
                queue: Default::default(),
            }),
            rebuilder: None,
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 10_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Game,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(60)),
            pixels: Arc::new(AtomicU64::new(1920 * 1080)),
            budget: None,
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        std::mem::forget(cmd_tx);
        let stats = Arc::new(HostStats::default());
        let (sink, s, st) = (
            Box::new(Collect(frames.clone())),
            stop.clone(),
            stats.clone(),
        );
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                st,
            )
        });
        let sent = || -> Vec<u8> { frames.lock().unwrap().iter().map(|f| f.data[0]).collect() };
        assert!(wait_for(|| sent().len() >= 5), "sent only {:?}", sent());
        // Every frame, in order, each once, with ids that follow on.
        assert_eq!(sent(), [1, 2, 3, 4, 5]);
        let ids: Vec<u32> = frames.lock().unwrap().iter().map(|f| f.frame_id).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4]);
        assert!(stats.late_frames.load(Relaxed) >= 1);
        stop.store(true, Relaxed);
        thread.join().unwrap();
    }

    #[test]
    fn refreshes_of_a_still_screen_are_marked_as_repeats() {
        // A viewer's latency figures leave them out: they carry their original's
        // capture time, and counted as 100-300 ms of delay that was not there.
        let frames = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(FiveThenStill(0)),
            encoder: Box::new(Plain),
            rebuilder: None,
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 10_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Game,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(60)),
            pixels: Arc::new(AtomicU64::new(1920 * 1080)),
            budget: None,
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        std::mem::forget(cmd_tx);
        let (sink, s) = (Box::new(Collect(frames.clone())), stop.clone());
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                Arc::new(HostStats::default()),
            )
        });
        // Five pictures, then the refresh 100 ms into the still screen.
        assert!(wait_for(|| frames.lock().unwrap().len() >= 6));
        stop.store(true, Relaxed);
        thread.join().unwrap();
        let repeats: Vec<bool> = frames
            .lock()
            .unwrap()
            .iter()
            .map(|f| f.flags & flags::REPEAT != 0)
            .collect();
        assert_eq!(repeats[..5], [false; 5]);
        assert!(repeats[5..].iter().all(|r| *r), "{repeats:?}");
    }

    #[test]
    fn a_display_unavailable_for_now_is_tried_again_until_it_is_back() {
        // A UAC prompt up for two tries: the stream waits, then carries on.
        let started = Instant::now();
        let run = lose_display(2, MediaError::Unavailable("a secure desktop".into()));
        assert!(wait_for(|| !run.frames.lock().unwrap().is_empty()));
        assert_eq!(run.tries.load(Relaxed), 3);
        assert!(started.elapsed() >= UNAVAILABLE_RETRY * 2);
        assert!(!run.thread.is_finished());
        // The first frame after the wait starts a new picture.
        assert_ne!(run.frames.lock().unwrap()[0].flags & flags::IDR, 0);
        run.stop.store(true, Relaxed);
        run.thread.join().unwrap();
    }

    #[test]
    fn any_other_rebuild_failure_still_ends_the_stream() {
        let run = lose_display(1, MediaError::Other("the encoder went away".into()));
        assert!(wait_for(|| run.thread.is_finished()));
        assert_eq!(run.tries.load(Relaxed), 1);
        assert!(run.frames.lock().unwrap().is_empty());
    }

    #[test]
    fn encoder_needs_rebuild_triggers_encoder_fallback_with_transient_flag() {
        struct FailOnceEncoder;
        impl Encoder for FailOnceEncoder {
            fn caps(&self) -> nexa_media::EncoderCaps {
                nexa_media::EncoderCaps {
                    hardware: true,
                    ..Default::default()
                }
            }
            fn encode(
                &mut self,
                _: &CapturedFrame,
                _: nexa_media::FrameId,
                _: EncodeOpts,
                _: &mut Vec<u8>,
            ) -> nexa_media::Result<nexa_media::EncodedMeta> {
                Err(MediaError::NeedsRebuild(
                    "transient: NVENC session cap reached".into(),
                ))
            }
            fn set_bitrate(&mut self, _: u32) -> nexa_media::Result<()> {
                Ok(())
            }
            fn invalidate_from(
                &mut self,
                _: nexa_media::FrameId,
            ) -> nexa_media::Result<nexa_media::Recovery> {
                Ok(nexa_media::Recovery::Idr)
            }
            fn on_frame_acked(&mut self, _: nexa_media::FrameId) {}
            fn force_idr(&mut self) {}
        }

        struct CaptureReason(Arc<Mutex<Vec<RebuildReason>>>);
        impl StreamRebuilder for CaptureReason {
            fn rebuild(&mut self, reason: RebuildReason) -> nexa_media::Result<Rebuilt> {
                self.0.lock().unwrap().push(reason);
                Ok(Rebuilt {
                    capturer: Box::new(Screen { lost: false }),
                    encoder: Box::new(Plain),
                    mode: Mode::Office,
                    fps: 30,
                    size: (2560, 1440),
                    degrade_rung: 0,
                })
            }
        }

        let reasons = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(Screen { lost: false }),
            encoder: Box::new(FailOnceEncoder),
            rebuilder: Some(Box::new(CaptureReason(reasons.clone()))),
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 10_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Office,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(60)),
            pixels: Arc::new(AtomicU64::new(1920 * 1080)),
            budget: None,
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        std::mem::forget(cmd_tx);
        let (sink, s) = (Box::new(Collect(frames.clone())), stop.clone());
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                Arc::new(HostStats::default()),
            )
        });
        assert!(wait_for(|| !frames.lock().unwrap().is_empty()));
        stop.store(true, Relaxed);
        thread.join().unwrap();
        assert_eq!(
            *reasons.lock().unwrap(),
            vec![RebuildReason::EncoderFallback { transient: true }]
        );
    }

    #[test]
    fn distribute_video_bps_splits_total_with_focus_and_idle_weighting() {
        let now = Instant::now();
        let (tx0, _rx0) = mpsc::channel();
        let (tx1, _rx1) = mpsc::channel();
        let st0 = Arc::new(HostStats::default());
        let st1 = Arc::new(HostStats::default());
        let mut map = HashMap::new();
        map.insert(
            0,
            StreamTxState {
                stream_gen: 1,
                cmds: tx0,
                throttle: EncoderThrottle::new(),
                stats: st0.clone(),
                pixels: Arc::new(AtomicU64::new(2560 * 1440)),
                ceiling_bps: Arc::new(AtomicU64::new(100_000_000)),
                last_active_at: now,
                last_input_at: Some(now), // focused
                budget_slot: None,
            },
        );
        map.insert(
            1,
            StreamTxState {
                stream_gen: 2,
                cmds: tx1,
                throttle: EncoderThrottle::new(),
                stats: st1.clone(),
                pixels: Arc::new(AtomicU64::new(2560 * 1440)),
                ceiling_bps: Arc::new(AtomicU64::new(100_000_000)),
                last_active_at: now,
                last_input_at: None, // active but unfocused
                budget_slot: None,
            },
        );
        distribute_video_bps(&mut map, 20_000_000, now);
        let b0 = st0.encoder_bps.load(Relaxed);
        let b1 = st1.encoder_bps.load(Relaxed);
        assert!(b0 > b1, "focused stream must get larger share: b0={b0}, b1={b1}");
        assert!(
            b0 + b1 <= 20_000_000 + 2 && b0 + b1 >= 19_900_000,
            "combined allocation must match connection budget: sum={}",
            b0 + b1
        );
    }

    #[test]
    fn pre_rebuild_set_bitrate_does_not_overwrite_rebuilt_encoder() {
        struct RecordingEncoder(Arc<Mutex<Vec<u32>>>);
        impl Encoder for RecordingEncoder {
            fn caps(&self) -> nexa_media::EncoderCaps {
                nexa_media::EncoderCaps::default()
            }
            fn encode(
                &mut self,
                _: &CapturedFrame,
                frame_id: FrameId,
                _: EncodeOpts,
                out: &mut Vec<u8>,
            ) -> nexa_media::Result<EncodedMeta> {
                out.push(1);
                Ok(EncodedMeta {
                    frame_id,
                    key: true,
                    recovery_point: true,
                })
            }
            fn set_bitrate(&mut self, bps: u32) -> nexa_media::Result<()> {
                self.0.lock().unwrap().push(bps);
                Ok(())
            }
            fn invalidate_from(&mut self, _: FrameId) -> nexa_media::Result<Recovery> {
                Ok(Recovery::Idr)
            }
            fn on_frame_acked(&mut self, _: FrameId) {}
            fn force_idr(&mut self) {}
        }

        struct EnqueueStaleOnRebuild {
            cmd_tx: Sender<Cmd>,
            recorded: Arc<Mutex<Vec<u32>>>,
        }
        impl StreamRebuilder for EnqueueStaleOnRebuild {
            fn rebuild(&mut self, _: RebuildReason) -> nexa_media::Result<Rebuilt> {
                // Simulate `run_tx` queuing a stale old-share SetBitrate while rebuild runs.
                let _ = self.cmd_tx.send(Cmd::SetBitrate(1_500_000));
                Ok(Rebuilt {
                    capturer: Box::new(Screen { lost: false }),
                    encoder: Box::new(RecordingEncoder(self.recorded.clone())),
                    mode: Mode::Office,
                    fps: 30,
                    size: (2560, 1440),
                    degrade_rung: 0,
                })
            }
        }

        let frames = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(HostStats::default());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let pixels = Arc::new(AtomicU64::new(1920 * 1080));
        streams.lock().unwrap().insert(
            0,
            StreamTxState {
                stream_gen: 1,
                cmds: cmd_tx.clone(),
                throttle: EncoderThrottle::new(),
                stats: stats.clone(),
                pixels: pixels.clone(),
                ceiling_bps: Arc::new(AtomicU64::new(100_000_000)),
                last_active_at: Instant::now(),
                last_input_at: None,
                budget_slot: None,
            },
        );
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(Screen { lost: true }),
            encoder: Box::new(Plain),
            rebuilder: Some(Box::new(EnqueueStaleOnRebuild {
                cmd_tx: cmd_tx.clone(),
                recorded: recorded.clone(),
            })),
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 12_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Office,
                Instant::now(),
            ))),
            streams,
            fps: Arc::new(AtomicU32::new(30)),
            pixels,
            budget: None,
        };
        let (sink, s, st) = (
            Box::new(Collect(frames.clone())),
            stop.clone(),
            stats.clone(),
        );
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                st,
            )
        });
        assert!(wait_for(|| frames.lock().unwrap().len() >= 2));
        stop.store(true, Relaxed);
        thread.join().unwrap();
        let calls = recorded.lock().unwrap().clone();
        let logged = stats.encoder_bps.load(Relaxed) as u32;
        assert!(!calls.is_empty(), "rebuilt encoder must receive initial bitrate");
        assert_eq!(
            *calls.last().unwrap(),
            logged,
            "stale pre-rebuild SetBitrate overwrote rebuilt encoder: calls={calls:?}, logged={logged}"
        );
        assert!(
            !calls.contains(&1_500_000),
            "stale pre-rebuild SetBitrate(1.5M) must be discarded: calls={calls:?}"
        );
    }

    #[test]
    fn skipped_frame_clears_incremental_dirty_rects_on_next_encoded_frame() {
        struct DirtyCapturer {
            sent: usize,
        }
        impl Capturer for DirtyCapturer {
            fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
                if self.sent >= 3 {
                    thread::sleep(Duration::from_millis(5));
                    return Ok(CaptureEvent::Idle);
                }
                self.sent += 1;
                let rect = nexa_media::Rect {
                    x: 0,
                    y: (self.sent as u32) * 10,
                    w: 16,
                    h: 10,
                };
                Ok(CaptureEvent::Frame(CapturedFrame {
                    image: NativeImage::Cpu(Arc::new(nexa_media::CpuFrame {
                        width: 16,
                        height: 16,
                        y: vec![0; 256],
                        uv: vec![128; 128],
                    })),
                    captured_at: Instant::now(),
                    dirty: vec![rect],
                }))
            }
        }

        struct RecordDirty(Arc<Mutex<Vec<Vec<nexa_media::Rect>>>>);
        impl Encoder for RecordDirty {
            fn caps(&self) -> nexa_media::EncoderCaps {
                nexa_media::EncoderCaps::default()
            }
            fn encode(
                &mut self,
                frame: &CapturedFrame,
                frame_id: nexa_media::FrameId,
                _: EncodeOpts,
                out: &mut Vec<u8>,
            ) -> nexa_media::Result<nexa_media::EncodedMeta> {
                self.0.lock().unwrap().push(frame.dirty.clone());
                out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
                Ok(nexa_media::EncodedMeta {
                    frame_id,
                    key: frame_id == 0,
                    recovery_point: false,
                })
            }
            fn set_bitrate(&mut self, _: u32) -> nexa_media::Result<()> {
                Ok(())
            }
            fn invalidate_from(&mut self, _: nexa_media::FrameId) -> nexa_media::Result<nexa_media::Recovery> {
                Ok(nexa_media::Recovery::Idr)
            }
            fn on_frame_acked(&mut self, _: nexa_media::FrameId) {}
            fn force_idr(&mut self) {}
        }

        /// Rejects the 2nd frame via `has_room() == false`, then accepts the 3rd.
        struct SkipSecondSink {
            checks: AtomicUsize,
            pushed: Arc<Mutex<Vec<EncodedFrame>>>,
        }
        impl FrameSink for SkipSecondSink {
            fn has_room(&self) -> bool {
                self.checks.fetch_add(1, Relaxed) != 1
            }
            fn push(&mut self, frame: EncodedFrame) {
                self.pushed.lock().unwrap().push(frame);
            }
        }

        let seen_dirty = Arc::new(Mutex::new(Vec::new()));
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(HostStats::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(DirtyCapturer { sent: 0 }),
            encoder: Box::new(RecordDirty(seen_dirty.clone())),
            rebuilder: None,
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 12_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Office,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(30)),
            pixels: Arc::new(AtomicU64::new(16 * 16)),
            budget: None,
        };
        let sink = Box::new(SkipSecondSink {
            checks: AtomicUsize::new(0),
            pushed: pushed.clone(),
        });
        let (s, st) = (stop.clone(), stats.clone());
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                st,
            )
        });
        assert!(wait_for(|| pushed.lock().unwrap().len() >= 2));
        stop.store(true, Relaxed);
        thread.join().unwrap();

        assert_eq!(stats.skipped_no_room.load(Relaxed), 1);
        let recorded = seen_dirty.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].len(), 1, "first frame keeps its dirty rect");
        assert!(
            recorded[1].is_empty(),
            "frame after skipped_no_room must clear dirty rects to force full upload: {:?}",
            recorded[1]
        );
    }

    #[test]
    fn backpressure_covering_final_frame_and_refresh_window_still_delivers_when_room_returns() {
        struct SingleFrameCapturer(bool);
        impl Capturer for SingleFrameCapturer {
            fn next(&mut self, _: Duration) -> nexa_media::Result<CaptureEvent> {
                if !self.0 {
                    self.0 = true;
                    return Ok(CaptureEvent::Frame(CapturedFrame {
                        image: NativeImage::Cpu(Arc::new(nexa_media::CpuFrame {
                            width: 16,
                            height: 16,
                            y: vec![0x42; 256],
                            uv: vec![128; 128],
                        })),
                        captured_at: Instant::now(),
                        dirty: vec![nexa_media::Rect {
                            x: 0,
                            y: 0,
                            w: 8,
                            h: 8,
                        }],
                    }));
                }
                thread::sleep(Duration::from_millis(10));
                Ok(CaptureEvent::Idle)
            }
        }

        struct GatedSink {
            open: Arc<AtomicBool>,
            pushed: Arc<Mutex<Vec<EncodedFrame>>>,
        }
        impl FrameSink for GatedSink {
            fn has_room(&self) -> bool {
                self.open.load(Relaxed)
            }
            fn push(&mut self, frame: EncodedFrame) {
                self.pushed.lock().unwrap().push(frame);
            }
        }

        let open = Arc::new(AtomicBool::new(false));
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(HostStats::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let pipeline = Pipeline {
            stream: 0,
            capturer: Box::new(SingleFrameCapturer(false)),
            encoder: Box::new(Plain),
            rebuilder: None,
            rate: Arc::new(Mutex::new(RateController::new(
                RateConfig {
                    initial_bps: 12_000_000,
                    min_bps: 300_000,
                    max_bps: 100_000_000,
                },
                Mode::Office,
                Instant::now(),
            ))),
            streams: Arc::new(Mutex::new(HashMap::new())),
            fps: Arc::new(AtomicU32::new(30)),
            pixels: Arc::new(AtomicU64::new(16 * 16)),
            budget: None,
        };
        let sink = Box::new(GatedSink {
            open: open.clone(),
            pushed: pushed.clone(),
        });
        let (s, st) = (stop.clone(), stats.clone());
        let thread = thread::spawn(move || {
            run_encoder(
                pipeline,
                sink,
                cmd_rx,
                Instant::now(),
                s,
                Arc::new(AtomicBool::new(false)),
                st,
            )
        });
        // Hold backpressure past the full 1000 ms IDLE_REFRESH_AFTER window.
        assert!(wait_for(|| stats.skipped_no_room.load(Relaxed) >= 1));
        thread::sleep(Duration::from_millis(1150));
        assert!(pushed.lock().unwrap().is_empty());

        // Once sink room returns on a completely static screen, the unsent final frame
        // must still be delivered rather than leaving the viewer stale forever.
        open.store(true, Relaxed);
        assert!(
            wait_for(|| !pushed.lock().unwrap().is_empty()),
            "unsent final frame was never delivered after backpressure cleared"
        );
        stop.store(true, Relaxed);
        thread.join().unwrap();
    }
}
