//! PipeWire system-audio loopback capture + Opus encoding on Linux.
//!
//! Captures the default PipeWire sink monitor (`stream.capture.sink = true`) at 48 kHz
//! stereo f32 and encodes with `nexa-opus` (shared with Windows).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::Relaxed},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{AudioCapture, AudioChunk, AudioEncoder, MediaError, Result};

pub struct OpusEncoder(nexa_opus::Encoder);

impl OpusEncoder {
    pub fn new() -> Result<Self> {
        let enc = nexa_opus::Encoder::new(64_000).map_err(|e| MediaError::Other(e.to_string()))?;
        Ok(Self(enc))
    }
}

impl AudioEncoder for OpusEncoder {
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<()> {
        self.0
            .encode(pcm, out)
            .map_err(|e| MediaError::Other(e.to_string()))
    }
}

/// Captures 48 kHz stereo f32 PCM from the default PipeWire output monitor.
pub struct PipeWireAudioCapture {
    rx: Receiver<Vec<f32>>,
    stop: Arc<AtomicBool>,
    quit: Option<pipewire::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireAudioCapture {
    pub fn start() -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(8);
        let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let thread = thread::Builder::new()
            .name("pw-audio-cap".into())
            .spawn(move || {
                run_audio_loop(tx, quit_rx, stop_bg, ready_tx);
            })
            .map_err(|e| MediaError::Other(format!("spawn pw-audio-cap: {e}")))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                rx,
                stop,
                quit: Some(quit_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Relaxed);
                let _ = quit_tx.send(());
                let _ = thread.join();
                Err(MediaError::Other("PipeWire audio capture init timed out".into()))
            }
        }
    }
}

impl Drop for PipeWireAudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl AudioCapture for PipeWireAudioCapture {
    fn next(&mut self, timeout: Duration) -> Result<Option<AudioChunk>> {
        match self.rx.recv_timeout(timeout) {
            Ok(samples) => Ok(Some(AudioChunk {
                samples,
                captured_at: Instant::now(),
            })),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(MediaError::Unavailable(
                "PipeWire audio stream ended (no active audio sink)".into(),
            )),
        }
    }
}

/// Non-intrusive check for PipeWire audio availability (used by `nexa-agent doctor`).
pub fn probe_audio_available() -> Result<()> {
    let cap = PipeWireAudioCapture::start()?;
    drop(cap);
    Ok(())
}

fn run_audio_loop(
    tx: SyncSender<Vec<f32>>,
    quit_rx: pipewire::channel::Receiver<()>,
    stop: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<()>>,
) {
    pipewire::init();
    let Ok(mainloop) = pipewire::main_loop::MainLoopRc::new(None) else {
        let _ = ready.send(Err(MediaError::Unavailable(
            "PipeWire audio unavailable: MainLoop::new failed".into(),
        )));
        return;
    };
    let Ok(context) = pipewire::context::ContextBox::new(mainloop.loop_(), None) else {
        let _ = ready.send(Err(MediaError::Unavailable(
            "PipeWire audio unavailable: Context::new failed".into(),
        )));
        return;
    };
    let Ok(core) = context.connect(None) else {
        let _ = ready.send(Err(MediaError::Unavailable(
            "PipeWire audio unavailable: cannot connect to PipeWire daemon".into(),
        )));
        return;
    };

    let props = pipewire::properties::properties! {
        *pipewire::keys::MEDIA_TYPE => "Audio",
        *pipewire::keys::MEDIA_CATEGORY => "Capture",
        *pipewire::keys::MEDIA_ROLE => "Screen",
        "stream.capture.sink" => "true",
    };

    let Ok(stream) = pipewire::stream::StreamBox::new(&core, "nexadesk-audio", props) else {
        let _ = ready.send(Err(MediaError::Unavailable(
            "PipeWire audio unavailable: Stream::new failed".into(),
        )));
        return;
    };

    let loop_weak_err = mainloop.downgrade();
    let _listener = match stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _old, new| {
            if matches!(new, pipewire::stream::StreamState::Error(_))
                && let Some(ml) = loop_weak_err.upgrade()
            {
                ml.quit();
            }
        })
        .process(move |stream, _| {
            if stop.load(Relaxed) {
                return;
            }
            let Some(mut buf) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buf.datas_mut();
            if datas.is_empty() {
                return;
            }
            let chunk = datas[0].chunk();
            let offset = chunk.offset() as usize;
            let size = chunk.size() as usize;
            if let Some(slice) = datas[0].data()
                && offset + size <= slice.len()
                && size >= 4
            {
                let raw = &slice[offset..offset + size];
                let mut pcm = Vec::with_capacity(size / 4);
                for bytes in raw.chunks_exact(4) {
                    pcm.push(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                }
                let _ = tx.try_send(pcm);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(MediaError::Other(format!("pw audio listener: {e}"))));
            return;
        }
    };

    let mut audio_info = libspa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(libspa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(48_000);
    audio_info.set_channels(2);

    let obj = libspa::pod::Object {
        type_: libspa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> = match libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &libspa::pod::Value::Object(obj),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let _ = ready.send(Err(MediaError::Other(format!("spa audio format: {e:?}"))));
            return;
        }
    };
    let mut params = [libspa::pod::Pod::from_bytes(&values).unwrap()];

    if let Err(e) = stream.connect(
        libspa::utils::Direction::Input,
        None,
        pipewire::stream::StreamFlags::AUTOCONNECT
            | pipewire::stream::StreamFlags::MAP_BUFFERS
            | pipewire::stream::StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready.send(Err(MediaError::Unavailable(format!(
            "PipeWire audio connect failed: {e}"
        ))));
        return;
    }

    let loop_weak = mainloop.downgrade();
    let _attached = quit_rx.attach(mainloop.loop_(), move |_| {
        if let Some(ml) = loop_weak.upgrade() {
            ml.quit();
        }
    });

    let _ = ready.send(Ok(()));
    mainloop.run();
}
