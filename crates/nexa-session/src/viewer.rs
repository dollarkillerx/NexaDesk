//! Viewer media path (§1.2): receive and reassemble, decode, present, each on its own thread.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, Sender, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use bytes::Bytes;
use nexa_media::{DecodedFrame, Decoder, FrameMeta, Presenter};
use nexa_net::{
    recovery::{Decision, ReceiverRecovery},
    shard::{Assembler, AssemblerEvent, CompleteFrame},
};
use nexa_wire::datagram::{
    self, AudioHeader, Clock, ReportKind, VideoReport, VideoShardHeader, flags,
};
use quinn::Connection;

use crate::{feedback::FeedbackBuilder, latency::LatencyStats, mailbox::Mailbox};

/// §1.2: at most four whole frames wait for the decoder.
const DECODE_QUEUE: usize = 4;
/// §3.3: also keeps inbound traffic flowing for failover detection on a static screen (§4.5).
const CLOCK_PING_INTERVAL: Duration = Duration::from_millis(250);
const TICK: Duration = Duration::from_millis(2);

#[derive(Debug, Clone)]
pub struct ViewerParams {
    pub stream: u8,
    pub frame_deadline: Duration,
    pub reorder_grace: Duration,
}

/// Receives AudioPacket datagrams on the `media-rx` thread. Must not block.
pub type AudioSink = Arc<dyn Fn(&AudioHeader, &[u8], Instant) + Send + Sync>;

/// Optional behaviour for [`ViewerMedia::spawn_full`].
#[derive(Default)]
pub struct ViewerOptions {
    /// Runs first on every media thread (§1.2).
    pub thread_init: Option<fn()>,
    /// Where audio goes. Without one, audio packets still count towards transport
    /// feedback (they share `tx_seq` with video) and are then dropped.
    pub audio: Option<AudioSink>,
}

#[derive(Default, Debug)]
pub struct ViewerStats {
    pub complete: AtomicU64,
    pub lost: AtomicU64,
    pub dropped_waiting: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub decoded: AtomicU64,
    pub decode_errors: AtomicU64,
    pub presented: AtomicU64,
    pub replaced_before_present: AtomicU64,
    pub decoder_overruns: AtomicU64,
    pub malformed: AtomicU64,
    pub rtt_us: AtomicU64,
    pub audio_packets: AtomicU64,
}

/// The most recently presented frame, kept so a newly attached or resized view is
/// not blank on a static screen.
type LastFrame = Arc<Mutex<Option<DecodedFrame>>>;

/// Handle to a single video stream attached to a connection-scoped [`ViewerTransport`].
#[derive(Clone)]
pub struct ViewerStreamHandle {
    pub stream: u8,
    mailbox: Arc<Mailbox<DecodedFrame>>,
    last: LastFrame,
    pub stats: Arc<ViewerStats>,
    /// §6.1 segments for the HUD.
    pub latency: Arc<LatencyStats>,
}

impl ViewerStreamHandle {
    /// Presents the last frame again, for a view that just appeared or changed size.
    pub fn repaint(&self) {
        let again = self.last.lock().unwrap().as_ref().map(copy_frame);
        if let Some(frame) = again
            && let Some(newer) = self.mailbox.put(frame)
        {
            self.mailbox.put(newer); // a real frame beat us to it
        }
    }
}

struct SlotRx {
    stream: u8,
    asm: Assembler,
    recovery: ReceiverRecovery,
    decode: SyncSender<CompleteFrame>,
    failed: Receiver<u32>,
    stats: Arc<ViewerStats>,
    latency: Arc<LatencyStats>,
    events: Vec<AssemblerEvent>,
}

enum RxCmd {
    Attach(u8, Box<SlotRx>),
    Detach(u8, Sender<()>),
}

struct ActiveViewerSlot {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    handle: ViewerStreamHandle,
}

/// Connection-scoped viewer media transport owning the single `read_datagram()` demux loop,
/// single connection-wide `FeedbackBuilder`, single clock RTT loop, and shared audio sink,
/// routing `TYPE_VIDEO` shards by `stream: u8` to up to 4 independent decode/render slots.
pub struct ViewerTransport {
    stop: Arc<AtomicBool>,
    base: Instant,
    thread_init: Option<fn()>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
    rx_cmds: Mutex<Sender<RxCmd>>,
    slots: Mutex<HashMap<u8, ActiveViewerSlot>>,
    pub rtt_us: Arc<AtomicU64>,
    pub audio_packets: Arc<AtomicU64>,
    pub malformed: Arc<AtomicU64>,
}

impl ViewerTransport {
    /// Creates a connection-scoped viewer media transport and starts its `media-rx` loop.
    pub fn new(conn: Connection, options: ViewerOptions) -> Self {
        let ViewerOptions { thread_init, audio } = options;
        let stop = Arc::new(AtomicBool::new(false));
        let base = Instant::now();
        let rtt_us = Arc::new(AtomicU64::new(0));
        let audio_packets = Arc::new(AtomicU64::new(0));
        let malformed = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let (s, rtt, aud, mal) = (
            stop.clone(),
            rtt_us.clone(),
            audio_packets.clone(),
            malformed.clone(),
        );
        let rx_thread = spawn("media-rx", thread_init, move || {
            run_rx(conn, base, cmd_rx, audio, s, rtt, aud, mal)
        });

        Self {
            stop,
            base,
            thread_init,
            rx_thread: Mutex::new(Some(rx_thread)),
            rx_cmds: Mutex::new(cmd_tx),
            slots: Mutex::new(HashMap::new()),
            rtt_us,
            audio_packets,
            malformed,
        }
    }

    /// Attaches a decode + present pipeline for `params.stream`, cleanly replacing any
    /// previous pipeline on that stream slot without disturbing other active streams.
    pub fn attach_stream(
        &self,
        decoder: Box<dyn Decoder>,
        presenter: Box<dyn Presenter>,
        params: ViewerParams,
    ) -> ViewerStreamHandle {
        self.detach_stream(params.stream);

        let slot_stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(ViewerStats::default());
        stats.rtt_us.store(self.rtt_us.load(Relaxed), Relaxed);
        let latency = Arc::new(LatencyStats::new(self.base));
        let mailbox = Arc::new(Mailbox::<DecodedFrame>::default());
        let last = LastFrame::default();
        let (decode_tx, decode_rx) = mpsc::sync_channel(DECODE_QUEUE);
        let (failed_tx, failed_rx) = mpsc::channel();

        let mut threads = Vec::new();
        let dec_name = if params.stream == 0 {
            "decode".to_owned()
        } else {
            format!("decode-{}", params.stream)
        };
        let ren_name = if params.stream == 0 {
            "render".to_owned()
        } else {
            format!("render-{}", params.stream)
        };
        {
            let (cs, ss, st, m, l) = (
                self.stop.clone(),
                slot_stop.clone(),
                stats.clone(),
                mailbox.clone(),
                latency.clone(),
            );
            threads.push(spawn(&dec_name, self.thread_init, move || {
                run_decode(decoder, decode_rx, failed_tx, m, cs, ss, st, l)
            }));
        }
        {
            let (cs, ss, st, m, l, lat) = (
                self.stop.clone(),
                slot_stop.clone(),
                stats.clone(),
                mailbox.clone(),
                last.clone(),
                latency.clone(),
            );
            threads.push(spawn(&ren_name, self.thread_init, move || {
                run_render(presenter, m, l, cs, ss, st, lat)
            }));
        }

        let slot_rx = SlotRx {
            stream: params.stream,
            asm: Assembler::new(params.frame_deadline, params.reorder_grace),
            recovery: ReceiverRecovery::new(params.stream),
            decode: decode_tx,
            failed: failed_rx,
            stats: stats.clone(),
            latency: latency.clone(),
            events: Vec::new(),
        };
        let _ = self
            .rx_cmds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(RxCmd::Attach(params.stream, Box::new(slot_rx)));

        let handle = ViewerStreamHandle {
            stream: params.stream,
            mailbox,
            last,
            stats,
            latency,
        };
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).insert(
            params.stream,
            ActiveViewerSlot {
                stop: slot_stop,
                threads,
                handle: handle.clone(),
            },
        );
        handle
    }

    /// Detaches and stops the decode/render pipeline for `stream_id`, leaving the shared
    /// `media-rx` demux loop and any other streams running uninterrupted.
    pub fn detach_stream(&self, stream_id: u8) -> bool {
        let old = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
        let Some(slot) = old else {
            return false;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        if self
            .rx_cmds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(RxCmd::Detach(stream_id, ack_tx))
            .is_ok()
        {
            let _ = ack_rx.recv_timeout(Duration::from_millis(200));
        }
        slot.stop.store(true, Relaxed);
        for t in slot.threads {
            let _ = t.join();
        }
        true
    }

    /// Returns a handle to an attached stream slot if present.
    pub fn stream(&self, stream_id: u8) -> Option<ViewerStreamHandle> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&stream_id)
            .map(|s| s.handle.clone())
    }

    /// Shuts down the `media-rx` demux loop and all attached decode/render pipelines.
    pub fn shutdown(&self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.rx_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.join();
        }
        let slots = std::mem::take(&mut *self.slots.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, slot) in slots {
            slot.stop.store(true, Relaxed);
            for t in slot.threads {
                let _ = t.join();
            }
        }
    }

    pub fn stop(self) {
        self.shutdown();
    }
}

/// Single-stream facade over [`ViewerTransport`], kept for callers and tests that run one
/// video stream per connection.
pub struct ViewerMedia {
    transport: ViewerTransport,
    stream: ViewerStreamHandle,
    pub stats: Arc<ViewerStats>,
    /// §6.1 segments for the HUD.
    pub latency: Arc<LatencyStats>,
}

impl ViewerMedia {
    pub fn spawn(
        conn: Connection,
        decoder: Box<dyn Decoder>,
        presenter: Box<dyn Presenter>,
        params: ViewerParams,
    ) -> Self {
        Self::spawn_with(conn, decoder, presenter, params, None)
    }

    /// [`Self::spawn`], running `thread_init` first on every media thread (§1.2).
    pub fn spawn_with(
        conn: Connection,
        decoder: Box<dyn Decoder>,
        presenter: Box<dyn Presenter>,
        params: ViewerParams,
        thread_init: Option<fn()>,
    ) -> Self {
        Self::spawn_full(
            conn,
            decoder,
            presenter,
            params,
            ViewerOptions {
                thread_init,
                audio: None,
            },
        )
    }

    /// [`Self::spawn`] with [`ViewerOptions`].
    pub fn spawn_full(
        conn: Connection,
        decoder: Box<dyn Decoder>,
        presenter: Box<dyn Presenter>,
        params: ViewerParams,
        options: ViewerOptions,
    ) -> Self {
        let transport = ViewerTransport::new(conn, options);
        let stream = transport.attach_stream(decoder, presenter, params);
        let stats = stream.stats.clone();
        let latency = stream.latency.clone();
        Self {
            transport,
            stream,
            stats,
            latency,
        }
    }

    /// Presents the last frame again, for a view that just appeared or changed size.
    pub fn repaint(&self) {
        self.stream.repaint();
    }

    pub fn stop(self) {
        self.transport.stop();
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

fn copy_frame(f: &DecodedFrame) -> DecodedFrame {
    DecodedFrame {
        image: f.image.clone(),
        meta: f.meta,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_decode(
    mut decoder: Box<dyn Decoder>,
    frames: Receiver<CompleteFrame>,
    failed: mpsc::Sender<u32>,
    mailbox: Arc<Mailbox<DecodedFrame>>,
    conn_stop: Arc<AtomicBool>,
    slot_stop: Arc<AtomicBool>,
    stats: Arc<ViewerStats>,
    latency: Arc<LatencyStats>,
) {
    while !conn_stop.load(Relaxed) && !slot_stop.load(Relaxed) {
        let f = match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => f,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let started = Instant::now();
        match decoder.decode(
            &f.data,
            FrameMeta {
                frame_id: f.frame_id,
                capture_ts_us: f.capture_ts_us,
            },
        ) {
            Ok(d) => {
                latency.on_decoded(f.frame_id, started, Instant::now());
                stats.decoded.fetch_add(1, Relaxed);
                if mailbox.put(d).is_some() {
                    stats.replaced_before_present.fetch_add(1, Relaxed);
                }
            }
            Err(_) => {
                stats.decode_errors.fetch_add(1, Relaxed);
                let _ = failed.send(f.frame_id);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_render(
    mut presenter: Box<dyn Presenter>,
    mailbox: Arc<Mailbox<DecodedFrame>>,
    last: LastFrame,
    conn_stop: Arc<AtomicBool>,
    slot_stop: Arc<AtomicBool>,
    stats: Arc<ViewerStats>,
    latency: Arc<LatencyStats>,
) {
    let mut failures = 0u64;
    while !conn_stop.load(Relaxed) && !slot_stop.load(Relaxed) {
        presenter.wait_ready(Duration::from_millis(50));
        if let Some(f) = mailbox.take(Duration::from_millis(50)) {
            let call = Instant::now();
            match presenter.present(&f) {
                Ok(_) => {
                    latency.on_presented(f.meta.frame_id, call, Instant::now());
                    stats.presented.fetch_add(1, Relaxed);
                }
                // The first failure, then one in 300: a picture that never shows says why.
                Err(e) => {
                    if failures.is_multiple_of(300) {
                        nexa_media::diag!("present failed ({} so far): {e}", failures + 1);
                    }
                    failures += 1;
                }
            }
            *last.lock().unwrap() = Some(f);
        }
    }
}

fn send(conn: &Connection, b: &[u8]) {
    let _ = conn.send_datagram(Bytes::copy_from_slice(b));
}

#[allow(clippy::too_many_arguments)]
fn run_rx(
    conn: Connection,
    base: Instant,
    cmds: Receiver<RxCmd>,
    audio: Option<AudioSink>,
    stop: Arc<AtomicBool>,
    rtt_us: Arc<AtomicU64>,
    audio_packets: Arc<AtomicU64>,
    malformed: Arc<AtomicU64>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let mut slots: HashMap<u8, SlotRx> = HashMap::new();
        let mut fb = FeedbackBuilder::default();
        let mut next_ping = Instant::now();
        let mut last_clock: Option<(u64, u64, u64, u64)> = None;

        while !stop.load(Relaxed) {
            while let Ok(cmd) = cmds.try_recv() {
                match cmd {
                    RxCmd::Attach(id, slot) => {
                        if let Some((t1, t2, t3, t4)) = last_clock {
                            slot.latency.on_clock(t1, t2, t3, t4);
                        }
                        slots.insert(id, *slot);
                    }
                    RxCmd::Detach(id, ack) => {
                        slots.remove(&id);
                        let _ = ack.send(());
                    }
                }
            }

            match tokio::time::timeout(TICK, conn.read_datagram()).await {
                Err(_) => {}
                Ok(Err(_)) => {
                    stop.store(true, Relaxed);
                    return;
                }
                Ok(Ok(d)) => {
                    let now = Instant::now();
                    match d.first() {
                        Some(&datagram::TYPE_VIDEO) => match VideoShardHeader::parse(&d) {
                            Ok((h, body)) => {
                                // Record connection-wide `tx_seq` for EVERY valid video shard
                                // regardless of stream attachment so feedback never reports
                                // false `NotReceived` gaps across multiplexed streams.
                                fb.on_packet(h.tx_seq, base.elapsed().as_micros() as u64);
                                if let Some(slot) = slots.get_mut(&h.stream) {
                                    slot.asm.push(h, body, now, &mut slot.events);
                                }
                            }
                            Err(_) => {
                                malformed.fetch_add(1, Relaxed);
                                if let Some(s) = slots.get(&0).or_else(|| slots.values().next()) {
                                    s.stats.malformed.fetch_add(1, Relaxed);
                                }
                            }
                        },
                        Some(&datagram::TYPE_AUDIO) => match AudioHeader::parse(&d) {
                            Ok((h, body)) => {
                                fb.on_packet(h.tx_seq, base.elapsed().as_micros() as u64);
                                audio_packets.fetch_add(1, Relaxed);
                                if let Some(s) = slots.get(&0).or_else(|| slots.values().next()) {
                                    s.stats.audio_packets.fetch_add(1, Relaxed);
                                }
                                if let Some(sink) = &audio {
                                    sink(&h, body, now);
                                }
                            }
                            Err(_) => {
                                malformed.fetch_add(1, Relaxed);
                                if let Some(s) = slots.get(&0).or_else(|| slots.values().next()) {
                                    s.stats.malformed.fetch_add(1, Relaxed);
                                }
                            }
                        },
                        Some(&datagram::TYPE_CLOCK) => {
                            if let Ok(Clock::Pong { t1, t2, t3 }) = Clock::parse(&d) {
                                let t4 = base.elapsed().as_micros() as u64;
                                last_clock = Some((t1, t2, t3, t4));
                                let rtt = t4
                                    .saturating_sub(t1)
                                    .saturating_sub(t3.saturating_sub(t2));
                                rtt_us.store(rtt, Relaxed);
                                for slot in slots.values() {
                                    slot.latency.on_clock(t1, t2, t3, t4);
                                    slot.stats.rtt_us.store(rtt, Relaxed);
                                }
                            }
                        }
                        _ => {
                            malformed.fetch_add(1, Relaxed);
                            if let Some(s) = slots.get(&0).or_else(|| slots.values().next()) {
                                s.stats.malformed.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
            }

            let now = Instant::now();
            let mut disconnected: Vec<u8> = Vec::new();
            for (&stream_id, slot) in slots.iter_mut() {
                slot.asm.poll(now, &mut slot.events);
                for frame_id in slot.failed.try_iter() {
                    // A frame the decoder rejected broke the reference chain just like a lost one.
                    slot.recovery
                        .on_event(AssemblerEvent::Lost { frame_id }, now);
                }
                let mut dead = false;
                for ev in slot.events.drain(..) {
                    if matches!(ev, AssemblerEvent::Lost { .. }) {
                        slot.stats.lost.fetch_add(1, Relaxed);
                    }
                    if let AssemblerEvent::Complete(f) = &ev {
                        slot.stats.complete.fetch_add(1, Relaxed);
                        slot.stats
                            .fec_recovered
                            .fetch_add(u64::from(f.recovered_shards), Relaxed);
                    }
                    match slot.recovery.on_event(ev, now) {
                        Decision::None => {}
                        Decision::Drop { .. } => {
                            slot.stats.dropped_waiting.fetch_add(1, Relaxed);
                        }
                        Decision::Decode(f) => {
                            let id = f.frame_id;
                            // A repeat carries its original's capture time: no measure of delay.
                            if let Some((first, complete)) = f.arrival
                                && f.flags & flags::REPEAT == 0
                            {
                                slot.latency.on_complete(id, f.capture_ts_us, first, complete);
                            }
                            match slot.decode.try_send(f) {
                                Ok(()) => send(
                                    &conn,
                                    &VideoReport {
                                        stream: slot.stream,
                                        client_epoch: slot.recovery.epoch(),
                                        kind: ReportKind::FrameAck,
                                        last_good_frame: id,
                                        first_lost_frame: 0,
                                        latest_seen_frame: id,
                                    }
                                    .to_bytes(),
                                ),
                                Err(TrySendError::Full(_)) => {
                                    // The chain is broken whichever frame we skip, so treat it as lost.
                                    slot.stats.decoder_overruns.fetch_add(1, Relaxed);
                                    slot.recovery
                                        .on_event(AssemblerEvent::Lost { frame_id: id }, now);
                                    send(
                                        &conn,
                                        &VideoReport {
                                            stream: slot.stream,
                                            client_epoch: slot.recovery.epoch(),
                                            kind: ReportKind::DecoderSlow,
                                            last_good_frame: id,
                                            first_lost_frame: id,
                                            latest_seen_frame: id,
                                        }
                                        .to_bytes(),
                                    );
                                }
                                Err(TrySendError::Disconnected(_)) => {
                                    dead = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if dead {
                    disconnected.push(stream_id);
                    continue;
                }
                if let Some(r) = slot.recovery.poll(now, conn.rtt()) {
                    send(&conn, &r.to_bytes());
                }
            }
            for id in disconnected {
                slots.remove(&id);
            }
            if let Some(f) = fb.poll(base.elapsed().as_micros() as u64) {
                let mut w = Vec::with_capacity(512);
                f.encode(&mut w);
                let _ = conn.send_datagram(w.into());
            }
            if now >= next_ping {
                next_ping = now + CLOCK_PING_INTERVAL;
                send(
                    &conn,
                    &Clock::Ping {
                        t1: base.elapsed().as_micros() as u64,
                    }
                    .to_bytes(),
                );
            }
        }
    });
}
