pub mod dsp;
pub mod opus_codec;
#[cfg(target_os = "windows")]
pub mod wasapi_out;

pub use dsp::{CrossfeedConfig, EQ_BAND_CENTERS_HZ, EqConfig, SPECTRUM_BANDS};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use dsp::{DspRack, SpectrumAnalyzer};
use ebur128::{EbuR128, Mode};
use rb_core::{PlaybackState, Track, TrackId};
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;
use thiserror::Error;
use tracing::{debug, error, warn};

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no audio output device available")]
    NoOutputDevice,
    #[error("cpal error: {0}")]
    Cpal(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OutputMode {
    #[default]
    Shared,
    WasapiExclusive,
}

#[derive(Debug)]
pub enum AudioCommand {
    PlayTrack {
        track: Track,
        replay_gain_linear: f32,
    },
    QueueNext(Option<(Track, f32)>),
    Pause,
    Resume,
    Stop,
    SeekMs(u64),
    SetVolume(f32),
    SetEq(EqConfig),
    SetCrossfeed(CrossfeedConfig),
    SetLimiter(bool),
    SetOutputConfig {
        device: Option<String>,
        mode: OutputMode,
    },
    SwapOutput {
        producer: rtrb::Producer<f32>,
        out_rate: u32,
        out_channels: usize,
        mode: OutputMode,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
enum OutputRequest {
    UserConfig {
        device: Option<String>,
        mode: OutputMode,
    },
    PreferredRate(u32),
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    TrackStarted(TrackId),
    TrackFinished(TrackId),
    OutputDeviceChanged(String),
    Error(String),
}

/// Lock-free playback telemetry read by the UI thread.
pub struct SharedPlaybackMetrics {
    position_ms: AtomicU64,
    duration_ms: AtomicU64,
    state: AtomicU8,
    paused_gate: AtomicBool,
    flush_req: AtomicU64,
    flush_ack: AtomicU64,
    volume_bits: AtomicU32,
    peak_left_bits: AtomicU32,
    peak_right_bits: AtomicU32,
    output_sample_rate: AtomicU32,
    spectrum: [AtomicU32; SPECTRUM_BANDS],
}

impl Default for SharedPlaybackMetrics {
    fn default() -> Self {
        Self {
            position_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            state: AtomicU8::new(0),
            paused_gate: AtomicBool::new(true),
            flush_req: AtomicU64::new(0),
            flush_ack: AtomicU64::new(0),
            volume_bits: AtomicU32::new(1.0_f32.to_bits()),
            peak_left_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_right_bits: AtomicU32::new(0.0_f32.to_bits()),
            output_sample_rate: AtomicU32::new(44100),
            spectrum: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }
}

impl SharedPlaybackMetrics {
    pub fn position_ms(&self) -> u64 {
        self.position_ms.load(Ordering::Relaxed)
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> PlaybackState {
        match self.state.load(Ordering::Relaxed) {
            1 => PlaybackState::Playing,
            2 => PlaybackState::Paused,
            _ => PlaybackState::Stopped,
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn peaks(&self) -> (f32, f32) {
        (
            f32::from_bits(self.peak_left_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.peak_right_bits.load(Ordering::Relaxed)),
        )
    }

    pub fn spectrum(&self) -> [f32; SPECTRUM_BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.spectrum[i].load(Ordering::Relaxed)))
    }

    pub fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate.load(Ordering::Relaxed)
    }

    fn set_state(&self, st: PlaybackState) {
        let code = match st {
            PlaybackState::Stopped => 0,
            PlaybackState::Playing => 1,
            PlaybackState::Paused => 2,
        };
        self.state.store(code, Ordering::Relaxed);
        self.paused_gate
            .store(st != PlaybackState::Playing, Ordering::Relaxed);
    }

    fn clear_meters(&self) {
        self.peak_left_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.peak_right_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
        for b in &self.spectrum {
            b.store(0, Ordering::Relaxed);
        }
    }
}

/// Enumerates available audio output device names on the host.
pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    devices
        .filter_map(|d| d.description().ok().map(|desc| desc.name().to_string()))
        .collect()
}

pub struct AudioEngine {
    cmd_tx: Sender<AudioCommand>,
    out_tx: Sender<OutputRequest>,
    pub events: Receiver<AudioEvent>,
    pub metrics: Arc<SharedPlaybackMetrics>,
    worker: Option<JoinHandle<()>>,
    output_mgr: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Initializes the audio output manager and decoder thread.
    /// Falls back to a headless silent sink if no hardware output device exists.
    pub fn start() -> Result<Self, AudioError> {
        let (cmd_tx, cmd_rx) = unbounded::<AudioCommand>();
        let (evt_tx, evt_rx) = unbounded::<AudioEvent>();
        let (out_tx, out_rx) = unbounded::<OutputRequest>();
        let metrics = Arc::new(SharedPlaybackMetrics::default());

        // Spawn output manager thread that owns the active cpal::Stream and handles hot device switches.
        let (init_done_tx, init_done_rx) = crossbeam_channel::bounded::<(rtrb::Producer<f32>, u32, usize)>(1);
        let out_metrics = Arc::clone(&metrics);
        let out_cmd_tx = cmd_tx.clone();
        let out_evt_tx = evt_tx.clone();
        let output_mgr = thread::Builder::new()
            .name("rb-audio-out".into())
            .spawn(move || {
                output_manager_loop(
                    out_rx,
                    out_cmd_tx,
                    out_evt_tx,
                    out_metrics,
                    Some(init_done_tx),
                );
            })?;

        let (producer, out_rate, out_channels) = init_done_rx
            .recv()
            .unwrap_or_else(|_| {
                let (p, _) = rtrb::RingBuffer::<f32>::new(4096);
                (p, 44100, 2)
            });

        metrics.output_sample_rate.store(out_rate, Ordering::Relaxed);

        let worker_metrics = Arc::clone(&metrics);
        let worker_out_tx = out_tx.clone();
        let worker = thread::Builder::new()
            .name("rb-audio-decoder".into())
            .spawn(move || {
                decoder_loop(
                    cmd_rx,
                    worker_out_tx,
                    evt_tx,
                    worker_metrics,
                    producer,
                    out_rate,
                    out_channels,
                );
            })?;

        Ok(Self {
            cmd_tx,
            out_tx,
            events: evt_rx,
            metrics,
            worker: Some(worker),
            output_mgr: Some(output_mgr),
        })
    }

    pub fn send(&self, cmd: AudioCommand) {
        if let AudioCommand::SetOutputConfig { device, mode } = cmd {
            let _ = self.out_tx.send(OutputRequest::UserConfig { device, mode });
            let _ = self.cmd_tx.send(AudioCommand::SetOutputConfig { device: None, mode });
        } else {
            let _ = self.cmd_tx.send(cmd);
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        drop(self.out_tx.clone());
        if let Some(handle) = self.output_mgr.take() {
            // Unblock out_rx by dropping AudioEngine fields after signal
            let _ = handle;
        }
    }
}

fn output_manager_loop(
    out_rx: Receiver<OutputRequest>,
    cmd_tx: Sender<AudioCommand>,
    evt_tx: Sender<AudioEvent>,
    metrics: Arc<SharedPlaybackMetrics>,
    mut init_done_tx: Option<Sender<(rtrb::Producer<f32>, u32, usize)>>,
) {
    let mut active_stream: Option<Stream> = None;
    #[cfg(target_os = "windows")]
    let mut wasapi_handle: Option<wasapi_out::WasapiExclusiveHandle> = None;
    let mut null_stop: Option<Arc<AtomicBool>> = None;
    let mut requested_device: Option<String> = None;
    let mut requested_mode: OutputMode = OutputMode::Shared;
    let mut preferred_rate: Option<u32> = None;

    loop {
        // Drop previous sink before creating a new one so device handles release cleanly.
        active_stream.take();
        #[cfg(target_os = "windows")]
        wasapi_handle.take();
        if let Some(stop_flag) = null_stop.take() {
            stop_flag.store(true, Ordering::Relaxed);
        }

        let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(48_000 * 2 * 2);

        #[cfg(target_os = "windows")]
        let exclusive_attempt = if requested_mode == OutputMode::WasapiExclusive {
            match wasapi_out::start_wasapi_exclusive(
                requested_device.as_deref(),
                preferred_rate,
                consumer,
                Arc::clone(&metrics),
            ) {
                Ok(out) => {
                    wasapi_handle = Some(out.handle);
                    Ok((out.rate, out.channels, out.label, OutputMode::WasapiExclusive))
                }
                Err(boxed) => {
                    let (e, returned_consumer) = *boxed;
                    warn!("WASAPI Exclusive failed ({e}); falling back to Shared output");
                    let _ = evt_tx.send(AudioEvent::Error(format!("WASAPI Exclusive fallback: {e}")));
                    Err(returned_consumer)
                }
            }
        } else {
            Err(consumer)
        };

        #[cfg(not(target_os = "windows"))]
        let exclusive_attempt: Result<(u32, usize, String, OutputMode), rtrb::Consumer<f32>> =
            Err(consumer);

        let (rate, channels, dev_label, effective_mode) = match exclusive_attempt {
            Ok(ok) => ok,
            Err(consumer) => match open_cpal_device(requested_device.as_deref()) {
                Ok((device, config, sample_format, label)) => {
                    let r = config.sample_rate;
                    let ch = config.channels as usize;
                    match build_cpal_stream(
                        &device,
                        &config,
                        sample_format,
                        consumer,
                        Arc::clone(&metrics),
                    ) {
                        Ok(stream) => {
                            active_stream = Some(stream);
                            (r, ch, label, OutputMode::Shared)
                        }
                        Err(e) => {
                            warn!("Failed to start output stream ({e}); silent fallback");
                            let (fb_prod, fb_cons) = rtrb::RingBuffer::<f32>::new(48_000 * 2 * 2);
                            producer = fb_prod;
                            null_stop = Some(spawn_null_sink(fb_cons, Arc::clone(&metrics)));
                            (44100, 2, "Silent Fallback".into(), OutputMode::Shared)
                        }
                    }
                }
                Err(e) => {
                    warn!("Audio output unavailable ({e}); silent fallback");
                    null_stop = Some(spawn_null_sink(consumer, Arc::clone(&metrics)));
                    (44100, 2, "Silent Fallback".into(), OutputMode::Shared)
                }
            },
        };

        let active_rate = rate;
        metrics.output_sample_rate.store(rate, Ordering::Relaxed);

        if let Some(tx) = init_done_tx.take() {
            let _ = tx.send((producer, rate, channels));
        } else {
            let _ = cmd_tx.send(AudioCommand::SwapOutput {
                producer,
                out_rate: rate,
                out_channels: channels,
                mode: effective_mode,
            });
            let _ = evt_tx.send(AudioEvent::OutputDeviceChanged(format!("{dev_label} ({rate} Hz)")));
        }

        loop {
            match out_rx.recv() {
                Ok(OutputRequest::UserConfig { device, mode }) => {
                    requested_device = device;
                    requested_mode = mode;
                    break;
                }
                Ok(OutputRequest::PreferredRate(new_pref)) => {
                    preferred_rate = Some(new_pref);
                    if requested_mode == OutputMode::WasapiExclusive && active_rate != new_pref {
                        break;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

fn spawn_null_sink(
    mut consumer: rtrb::Consumer<f32>,
    metrics: Arc<SharedPlaybackMetrics>,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let _ = thread::Builder::new().name("rb-null-sink".into()).spawn(move || {
        let mut local_gen = metrics.flush_req.load(Ordering::Relaxed);
        while !stop_clone.load(Ordering::Relaxed) {
            let req = metrics.flush_req.load(Ordering::Acquire);
            if req != local_gen {
                let avail = consumer.slots();
                if avail > 0
                    && let Ok(chunk) = consumer.read_chunk(avail)
                {
                    chunk.commit_all();
                }
                local_gen = req;
                metrics.flush_ack.store(req, Ordering::Release);
            } else {
                let avail = consumer.slots().min(2048);
                if avail > 0
                    && let Ok(chunk) = consumer.read_chunk(avail)
                {
                    chunk.commit_all();
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    stop
}

fn open_cpal_device(
    target_name: Option<&str>,
) -> Result<(cpal::Device, StreamConfig, SampleFormat, String), AudioError> {
    let host = cpal::default_host();
    let device = if let Some(name) = target_name {
        host.output_devices()
            .map_err(|e| AudioError::Cpal(e.to_string()))?
            .find(|d| d.description().is_ok_and(|desc| desc.name() == name))
            .or_else(|| host.default_output_device())
    } else {
        host.default_output_device()
    }
    .ok_or(AudioError::NoOutputDevice)?;

    let label = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Default Output".into());
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::Cpal(e.to_string()))?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    Ok((device, config, sample_format, label))
}

fn build_cpal_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    mut consumer: rtrb::Consumer<f32>,
    metrics: Arc<SharedPlaybackMetrics>,
) -> Result<Stream, AudioError> {
    let err_fn = |err| error!("cpal stream error: {err}");
    let mut local_gen = metrics.flush_req.load(Ordering::Relaxed);

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            *config,
            move |data: &mut [f32], _| {
                let req = metrics.flush_req.load(Ordering::Acquire);
                if req != local_gen {
                    let drop_n = consumer.slots();
                    if drop_n > 0
                        && let Ok(chunk) = consumer.read_chunk(drop_n)
                    {
                        chunk.commit_all();
                    }
                    local_gen = req;
                    metrics.flush_ack.store(req, Ordering::Release);
                    data.fill(0.0);
                    return;
                }
                if metrics.paused_gate.load(Ordering::Relaxed) {
                    data.fill(0.0);
                    return;
                }
                let avail = consumer.slots().min(data.len());
                if avail > 0
                    && let Ok(chunk) = consumer.read_chunk(avail)
                {
                    let (s1, s2) = chunk.as_slices();
                    let n1 = s1.len();
                    data[..n1].copy_from_slice(s1);
                    data[n1..avail].copy_from_slice(s2);
                    chunk.commit_all();
                }
                if avail < data.len() {
                    data[avail..].fill(0.0);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            *config,
            move |data: &mut [i16], _| {
                let req = metrics.flush_req.load(Ordering::Acquire);
                if req != local_gen {
                    let drop_n = consumer.slots();
                    if drop_n > 0
                        && let Ok(chunk) = consumer.read_chunk(drop_n)
                    {
                        chunk.commit_all();
                    }
                    local_gen = req;
                    metrics.flush_ack.store(req, Ordering::Release);
                    data.fill(0);
                    return;
                }
                if metrics.paused_gate.load(Ordering::Relaxed) {
                    data.fill(0);
                    return;
                }
                let avail = consumer.slots().min(data.len());
                if avail > 0
                    && let Ok(chunk) = consumer.read_chunk(avail)
                {
                    let (s1, s2) = chunk.as_slices();
                    for (dst, &src) in data[..avail].iter_mut().zip(s1.iter().chain(s2.iter())) {
                        *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    }
                    chunk.commit_all();
                }
                if avail < data.len() {
                    data[avail..].fill(0);
                }
            },
            err_fn,
            None,
        ),
        other => {
            return Err(AudioError::Cpal(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Cpal(e.to_string()))?;

    stream.play().map_err(|e| AudioError::Cpal(e.to_string()))?;
    Ok(stream)
}

fn trigger_flush(metrics: &SharedPlaybackMetrics) {
    let next = metrics.flush_req.fetch_add(1, Ordering::AcqRel) + 1;
    let deadline = std::time::Instant::now() + Duration::from_millis(35);
    while metrics.flush_ack.load(Ordering::Acquire) < next {
        if std::time::Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

struct FfmpegProcess {
    child: Child,
}

impl Drop for FfmpegProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum DecoderBackend {
    Symphonia {
        reader: Box<dyn FormatReader>,
        decoder: Box<dyn AudioDecoder>,
        track_idx: u32,
    },
    Ffmpeg {
        proc: FfmpegProcess,
        stdout: BufReader<ChildStdout>,
        byte_buf: Vec<u8>,
        read_chunk: Vec<u8>,
        produced_any: bool,
    },
}

struct OpenedDecoder {
    track: Track,
    rg_linear: f32,
    backend: DecoderBackend,
    src_rate: u32,
    src_channels: usize,
    resampler: Option<Fft<f32>>,
    resample_in: Vec<f32>,
    pcm_scratch: Vec<f32>,
    out_pending: Vec<f32>,
    out_pending_pos: usize,
    frames_decoded: u64,
    start_offset_ms: u64,
}

fn spawn_ffmpeg_stream(path: &Path, start_ms: u64, sample_rate: u32) -> Result<(FfmpegProcess, BufReader<ChildStdout>), AudioError> {
    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if start_ms > 0 {
        cmd.arg("-ss").arg(format!("{:.3}", start_ms as f64 / 1000.0));
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-vn", "-sn", "-dn", "-ac", "2", "-ar"])
        .arg(sample_rate.to_string())
        .args(["-f", "f32le", "-acodec", "pcm_f32le", "-v", "error", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| {
        AudioError::Decode(format!("FFmpeg fallback unavailable for {}: {e}", path.display()))
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AudioError::Decode("FFmpeg stdout unavailable".into()))?;
    Ok((FfmpegProcess { child }, BufReader::new(stdout)))
}

impl OpenedDecoder {
    fn open(track: Track, rg_linear: f32, out_rate: u32) -> Result<Self, AudioError> {
        let sym_err = match File::open(&track.path) {
            Ok(file) => {
                let mss = MediaSourceStream::new(Box::new(file) as Box<dyn MediaSource>, Default::default());
                match Self::open_source(mss, track.clone(), rg_linear, out_rate) {
                    Ok(opened) => return Ok(opened),
                    Err(e) => e,
                }
            }
            Err(e) => return Err(AudioError::Io(e)),
        };

        Self::open_ffmpeg(track, rg_linear, out_rate, sym_err)
    }

    fn open_ffmpeg(
        track: Track,
        rg_linear: f32,
        out_rate: u32,
        sym_err: AudioError,
    ) -> Result<Self, AudioError> {
        let src_rate = if track.audio.sample_rate >= 8000 {
            track.audio.sample_rate
        } else {
            out_rate
        };
        let start_offset_ms = track.start_ms.unwrap_or(0);
        let (proc, stdout) = spawn_ffmpeg_stream(&track.path, start_offset_ms, src_rate)
            .map_err(|ff_err| AudioError::Decode(format!("{sym_err}; {ff_err}")))?;
        let resampler = build_resampler(src_rate, out_rate)?;

        Ok(Self {
            track,
            rg_linear,
            backend: DecoderBackend::Ffmpeg {
                proc,
                stdout,
                byte_buf: Vec::new(),
                read_chunk: vec![0_u8; 32 * 1024],
                produced_any: false,
            },
            src_rate,
            src_channels: 2,
            resampler,
            resample_in: Vec::new(),
            pcm_scratch: Vec::new(),
            out_pending: Vec::new(),
            out_pending_pos: 0,
            frames_decoded: (start_offset_ms * src_rate as u64) / 1000,
            start_offset_ms,
        })
    }

    fn open_source(
        mss: MediaSourceStream<'static>,
        track: Track,
        rg_linear: f32,
        out_rate: u32,
    ) -> Result<Self, AudioError> {
        let mut hint = Hint::new();
        if let Some(ext) = track.path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let mut reader = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| AudioError::Decode(e.to_string()))?;

        let (track_idx, audio_params) = {
            let st = reader
                .default_track(TrackType::Audio)
                .ok_or_else(|| AudioError::Decode("no audio track found".into()))?;
            let params = match &st.codec_params {
                Some(CodecParameters::Audio(p)) => p.clone(),
                _ => return Err(AudioError::Decode("missing audio codec parameters".into())),
            };
            (st.id, params)
        };

        let src_rate = audio_params.sample_rate.unwrap_or(out_rate);
        let src_channels = audio_params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);

        let decoder = opus_codec::get_codecs()
            .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
            .map_err(|e| AudioError::Decode(e.to_string()))?;

        let resampler = build_resampler(src_rate, out_rate)?;

        let start_offset_ms = track.start_ms.unwrap_or(0);
        if start_offset_ms > 0 {
            let time = Time::try_from_secs_f64(start_offset_ms as f64 / 1000.0).unwrap_or_default();
            let _ = reader.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(track_idx),
                },
            );
        }

        Ok(Self {
            track,
            rg_linear,
            backend: DecoderBackend::Symphonia {
                reader,
                decoder,
                track_idx,
            },
            src_rate,
            src_channels,
            resampler,
            resample_in: Vec::new(),
            pcm_scratch: Vec::new(),
            out_pending: Vec::new(),
            out_pending_pos: 0,
            frames_decoded: (start_offset_ms * src_rate as u64) / 1000,
            start_offset_ms,
        })
    }

    fn reconfigure_output_rate(&mut self, out_rate: u32) -> Result<(), AudioError> {
        self.resampler = build_resampler(self.src_rate, out_rate)?;
        self.resample_in.clear();
        self.out_pending.clear();
        self.out_pending_pos = 0;
        Ok(())
    }

    fn seek_relative_ms(&mut self, rel_ms: u64) {
        let abs_ms = self.start_offset_ms + rel_ms;
        match &mut self.backend {
            DecoderBackend::Symphonia {
                reader,
                decoder,
                track_idx,
            } => {
                let time = Time::try_from_secs_f64(abs_ms as f64 / 1000.0).unwrap_or_default();
                if reader
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time,
                            track_id: Some(*track_idx),
                        },
                    )
                    .is_ok()
                {
                    decoder.reset();
                    self.resample_in.clear();
                    self.out_pending.clear();
                    self.out_pending_pos = 0;
                    self.frames_decoded = (abs_ms * self.src_rate as u64) / 1000;
                }
            }
            DecoderBackend::Ffmpeg {
                proc,
                stdout,
                byte_buf,
                ..
            } => {
                if let Ok((new_proc, new_stdout)) =
                    spawn_ffmpeg_stream(&self.track.path, abs_ms, self.src_rate)
                {
                    *proc = new_proc;
                    *stdout = new_stdout;
                    byte_buf.clear();
                    self.resample_in.clear();
                    self.out_pending.clear();
                    self.out_pending_pos = 0;
                    self.frames_decoded = (abs_ms * self.src_rate as u64) / 1000;
                }
            }
        }
    }

    fn current_relative_ms(&self) -> u64 {
        let abs_ms = (self.frames_decoded * 1000) / self.src_rate.max(1) as u64;
        abs_ms.saturating_sub(self.start_offset_ms)
    }

    fn remaining_ms(&self) -> u64 {
        self.track
            .effective_duration_ms()
            .saturating_sub(self.current_relative_ms())
    }

    fn flush_resampler_tail(
        &mut self,
        out_channels: usize,
        gain: f32,
        dsp: &mut DspRack,
    ) -> Result<bool, AudioError> {
        if let Some(ref mut rs) = self.resampler
            && !self.resample_in.is_empty()
        {
            let rem_frames = self.resample_in.len() / 2;
            let chunk_in = rs.input_frames_next();
            let mut padded = Vec::with_capacity(chunk_in * 2);
            padded.extend_from_slice(&self.resample_in);
            padded.resize(chunk_in * 2, 0.0);
            let in_buf = InterleavedOwned::new_from(padded, 2, chunk_in)
                .map_err(|e| AudioError::Decode(e.to_string()))?;
            let mut out_buf = InterleavedOwned::<f32>::new(0.0, 2, rs.output_frames_next());
            let indexing = Indexing::new().partial_len(rem_frames.min(chunk_in));
            let (_, produced) = rs
                .process_into_buffer(&in_buf, &mut out_buf, Some(&indexing))
                .map_err(|e| AudioError::Decode(e.to_string()))?;
            let data = out_buf.take_data();
            let take = (produced * 2).min(data.len());
            let mut stereo = data[..take].to_vec();
            dsp.process_stereo_interleaved(&mut stereo, gain);
            push_adapted_channels(&stereo, out_channels, 1.0, &mut self.out_pending);
            self.resample_in.clear();
            if !self.out_pending.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn push_stereo_chunk(
        &mut self,
        stereo: &mut [f32],
        out_channels: usize,
        gain: f32,
        dsp: &mut DspRack,
    ) -> Result<bool, AudioError> {
        if let Some(ref mut rs) = self.resampler {
            self.resample_in.extend_from_slice(stereo);
            let chunk_frames = rs.input_frames_next();
            while self.resample_in.len() / 2 >= chunk_frames {
                let slice = self.resample_in[..chunk_frames * 2].to_vec();
                self.resample_in.drain(..chunk_frames * 2);
                let in_buf = InterleavedOwned::new_from(slice, 2, chunk_frames)
                    .map_err(|e| AudioError::Decode(e.to_string()))?;
                let mut out_buf = InterleavedOwned::<f32>::new(0.0, 2, rs.output_frames_next());
                let (_, produced) = rs
                    .process_into_buffer(&in_buf, &mut out_buf, None)
                    .map_err(|e| AudioError::Decode(e.to_string()))?;
                let data = out_buf.take_data();
                let take = (produced * 2).min(data.len());
                let mut out_stereo = data[..take].to_vec();
                dsp.process_stereo_interleaved(&mut out_stereo, gain);
                push_adapted_channels(&out_stereo, out_channels, 1.0, &mut self.out_pending);
            }
            Ok(!self.out_pending.is_empty())
        } else {
            dsp.process_stereo_interleaved(stereo, gain);
            push_adapted_channels(stereo, out_channels, 1.0, &mut self.out_pending);
            Ok(!self.out_pending.is_empty())
        }
    }

    /// Decodes the next packet into `out_pending` (interleaved `out_channels` f32).
    fn decode_more(
        &mut self,
        out_channels: usize,
        master_vol: f32,
        dsp: &mut DspRack,
    ) -> Result<bool, AudioError> {
        self.out_pending.clear();
        self.out_pending_pos = 0;

        if let Some(end_ms) = self.track.end_ms {
            let abs_ms = (self.frames_decoded * 1000) / self.src_rate.max(1) as u64;
            if abs_ms >= end_ms {
                return Ok(false);
            }
        }

        let gain = self.rg_linear * master_vol;

        loop {
            match &mut self.backend {
                DecoderBackend::Symphonia {
                    reader,
                    decoder,
                    track_idx,
                } => {
                    let packet = match reader.next_packet() {
                        Ok(Some(pkt)) => pkt,
                        Ok(None) => return self.flush_resampler_tail(out_channels, gain, dsp),
                        Err(SymphoniaError::ResetRequired) => {
                            decoder.reset();
                            continue;
                        }
                        Err(e) => return Err(AudioError::Decode(e.to_string())),
                    };

                    if packet.track_id != *track_idx {
                        continue;
                    }

                    let decoded = match decoder.decode(&packet) {
                        Ok(buf) => buf,
                        Err(SymphoniaError::DecodeError(_)) => continue,
                        Err(e) => return Err(AudioError::Decode(e.to_string())),
                    };

                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }

                    self.frames_decoded += frames as u64;
                    self.pcm_scratch.clear();
                    decoded.copy_to_vec_interleaved(&mut self.pcm_scratch);

                    let mut stereo = adapt_to_stereo(&self.pcm_scratch, self.src_channels);
                    if self.push_stereo_chunk(&mut stereo, out_channels, gain, dsp)? {
                        return Ok(true);
                    }
                }
                DecoderBackend::Ffmpeg {
                    stdout,
                    byte_buf,
                    read_chunk,
                    produced_any,
                    ..
                } => {
                    let n = stdout.read(read_chunk)?;
                    if n == 0 {
                        if !*produced_any {
                            return Err(AudioError::Decode(format!(
                                "FFmpeg failed to decode {}",
                                self.track.path.display()
                            )));
                        }
                        return self.flush_resampler_tail(out_channels, gain, dsp);
                    }
                    byte_buf.extend_from_slice(&read_chunk[..n]);
                    let usable_bytes = (byte_buf.len() / 8) * 8;
                    if usable_bytes == 0 {
                        continue;
                    }
                    *produced_any = true;
                    let mut stereo = Vec::with_capacity(usable_bytes / 4);
                    for chunk in byte_buf[..usable_bytes].as_chunks::<4>().0 {
                        stereo.push(f32::from_le_bytes(*chunk));
                    }
                    byte_buf.drain(..usable_bytes);
                    self.frames_decoded += (stereo.len() / 2) as u64;
                    if self.push_stereo_chunk(&mut stereo, out_channels, gain, dsp)? {
                        return Ok(true);
                    }
                }
            }
        }
    }
}

fn build_resampler(src_rate: u32, out_rate: u32) -> Result<Option<Fft<f32>>, AudioError> {
    if src_rate != out_rate {
        Ok(Some(
            Fft::<f32>::new(src_rate as usize, out_rate as usize, 1024, 2, FixedSync::Both)
                .map_err(|e| AudioError::Decode(e.to_string()))?,
        ))
    } else {
        Ok(None)
    }
}

fn adapt_to_stereo(samples: &[f32], src_channels: usize) -> Vec<f32> {
    if src_channels == 2 {
        return samples.to_vec();
    }
    if src_channels == 1 {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            out.push(s);
            out.push(s);
        }
        return out;
    }
    let frames = samples.len() / src_channels.max(1);
    let mut out = Vec::with_capacity(frames * 2);
    for frame in samples.chunks_exact(src_channels) {
        out.push(frame[0]);
        out.push(frame[1]);
    }
    out
}

fn push_adapted_channels(stereo: &[f32], out_channels: usize, gain: f32, dst: &mut Vec<f32>) {
    if out_channels == 2 {
        dst.extend(stereo.iter().map(|&s| s * gain));
    } else if out_channels == 1 {
        for pair in stereo.as_chunks::<2>().0 {
            dst.push(0.5 * (pair[0] + pair[1]) * gain);
        }
    } else {
        for pair in stereo.as_chunks::<2>().0 {
            dst.push(pair[0] * gain);
            dst.push(pair[1] * gain);
            for _ in 2..out_channels {
                dst.push(0.0);
            }
        }
    }
}

fn maybe_request_native_rate(
    src_rate: u32,
    out_rate: u32,
    output_mode: OutputMode,
    last_negotiated_rate: &mut Option<u32>,
    out_tx: &Sender<OutputRequest>,
) {
    if output_mode == OutputMode::WasapiExclusive
        && src_rate >= 8_000
        && src_rate != out_rate
        && *last_negotiated_rate != Some(src_rate)
    {
        *last_negotiated_rate = Some(src_rate);
        let _ = out_tx.send(OutputRequest::PreferredRate(src_rate));
    }
}

fn decoder_loop(
    cmd_rx: Receiver<AudioCommand>,
    out_tx: Sender<OutputRequest>,
    evt_tx: Sender<AudioEvent>,
    metrics: Arc<SharedPlaybackMetrics>,
    mut producer: rtrb::Producer<f32>,
    mut out_rate: u32,
    mut out_channels: usize,
) {
    let mut current: Option<OpenedDecoder> = None;
    let mut next_queued: Option<(Track, f32)> = None;
    let mut preloaded_next: Option<OpenedDecoder> = None;
    let mut dsp = DspRack::new(out_rate);
    let mut spectrum = SpectrumAnalyzer::new();
    let mut output_mode = OutputMode::Shared;
    let mut last_negotiated_rate: Option<u32> = None;

    loop {
        let cmd = if current.is_some() && metrics.state() == PlaybackState::Playing {
            match cmd_rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(AudioCommand::Shutdown),
            }
        } else {
            match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(c) => Some(c),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    Some(AudioCommand::Shutdown)
                }
            }
        };

        if let Some(c) = cmd {
            match c {
                AudioCommand::Shutdown => break,
                AudioCommand::SetOutputConfig { mode, .. } => {
                    output_mode = mode;
                    last_negotiated_rate = None;
                }
                AudioCommand::SwapOutput {
                    producer: new_prod,
                    out_rate: new_rate,
                    out_channels: new_ch,
                    mode,
                } => {
                    output_mode = mode;
                    producer = new_prod;
                    out_rate = new_rate;
                    out_channels = new_ch;
                    dsp.set_sample_rate(out_rate);
                    if let Some(ref mut cur) = current {
                        let _ = cur.reconfigure_output_rate(out_rate);
                    }
                    if let Some(ref mut nxt) = preloaded_next {
                        let _ = nxt.reconfigure_output_rate(out_rate);
                    }
                }
                AudioCommand::SetVolume(v) => {
                    metrics
                        .volume_bits
                        .store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
                }
                AudioCommand::SetEq(cfg) => {
                    dsp.eq.recompute(cfg);
                }
                AudioCommand::SetCrossfeed(cfg) => {
                    dsp.crossfeed.recompute(cfg);
                }
                AudioCommand::SetLimiter(enabled) => {
                    dsp.limiter.enabled = enabled;
                }
                AudioCommand::Pause => {
                    if current.is_some() {
                        metrics.set_state(PlaybackState::Paused);
                    }
                }
                AudioCommand::Resume => {
                    if current.is_some() {
                        metrics.set_state(PlaybackState::Playing);
                    }
                }
                AudioCommand::Stop => {
                    current = None;
                    next_queued = None;
                    preloaded_next = None;
                    dsp.reset();
                    spectrum.reset();
                    metrics.set_state(PlaybackState::Stopped);
                    metrics.position_ms.store(0, Ordering::Relaxed);
                    metrics.clear_meters();
                    trigger_flush(&metrics);
                }
                AudioCommand::SeekMs(ms) => {
                    if let Some(ref mut cur) = current {
                        trigger_flush(&metrics);
                        dsp.reset();
                        cur.seek_relative_ms(ms);
                        metrics.position_ms.store(ms, Ordering::Relaxed);
                    }
                }
                AudioCommand::QueueNext(next) => {
                    next_queued = next;
                    preloaded_next = None;
                }
                AudioCommand::PlayTrack {
                    track,
                    replay_gain_linear,
                } => {
                    trigger_flush(&metrics);
                    dsp.reset();
                    spectrum.reset();
                    preloaded_next = None;
                    let dur = track.effective_duration_ms();
                    let tid = track.id;
                    match OpenedDecoder::open(track, replay_gain_linear, out_rate) {
                        Ok(opened) => {
                            maybe_request_native_rate(
                                opened.src_rate,
                                out_rate,
                                output_mode,
                                &mut last_negotiated_rate,
                                &out_tx,
                            );
                            current = Some(opened);
                            metrics.duration_ms.store(dur, Ordering::Relaxed);
                            metrics.position_ms.store(0, Ordering::Relaxed);
                            metrics.set_state(PlaybackState::Playing);
                            let _ = evt_tx.send(AudioEvent::TrackStarted(tid));
                        }
                        Err(e) => {
                            error!("Failed to open track: {e}");
                            let _ = evt_tx.send(AudioEvent::Error(e.to_string()));
                            current = None;
                            metrics.set_state(PlaybackState::Stopped);
                            metrics.clear_meters();
                        }
                    }
                }
            }
            continue;
        }

        if metrics.state() != PlaybackState::Playing {
            continue;
        }

        // Pre-open queued track ahead of EOF for true zero-stall gapless transition.
        if preloaded_next.is_none()
            && let Some(ref cur) = current
            && cur.remaining_ms() <= 8_000
            && let Some((next_track, next_rg)) = next_queued.take()
        {
            match OpenedDecoder::open(next_track, next_rg, out_rate) {
                Ok(opened) => preloaded_next = Some(opened),
                Err(e) => {
                    let _ = evt_tx.send(AudioEvent::Error(e.to_string()));
                }
            }
        }

        let Some(cur) = current.as_mut() else {
            continue;
        };

        let free = producer.slots();
        if free < 1024 {
            thread::sleep(Duration::from_millis(4));
            continue;
        }

        let vol = metrics.volume();
        if cur.out_pending_pos >= cur.out_pending.len() {
            match cur.decode_more(out_channels, vol, &mut dsp) {
                Ok(true) => {}
                Ok(false) => {
                    let finished_id = cur.track.id;
                    let _ = evt_tx.send(AudioEvent::TrackFinished(finished_id));

                    let next_opened = preloaded_next.take().or_else(|| {
                        next_queued
                            .take()
                            .and_then(|(t, rg)| OpenedDecoder::open(t, rg, out_rate).ok())
                    });

                    if let Some(opened) = next_opened {
                        let dur = opened.track.effective_duration_ms();
                        let tid = opened.track.id;
                        maybe_request_native_rate(
                            opened.src_rate,
                            out_rate,
                            output_mode,
                            &mut last_negotiated_rate,
                            &out_tx,
                        );
                        current = Some(opened);
                        metrics.duration_ms.store(dur, Ordering::Relaxed);
                        metrics.position_ms.store(0, Ordering::Relaxed);
                        let _ = evt_tx.send(AudioEvent::TrackStarted(tid));
                        debug!("Gapless transition to track {}", tid.0);
                        continue;
                    }

                    current = None;
                    dsp.reset();
                    spectrum.reset();
                    metrics.set_state(PlaybackState::Stopped);
                    metrics.position_ms.store(0, Ordering::Relaxed);
                    metrics.clear_meters();
                    continue;
                }
                Err(e) => {
                    let _ = evt_tx.send(AudioEvent::Error(e.to_string()));
                    current = None;
                    metrics.set_state(PlaybackState::Stopped);
                    metrics.clear_meters();
                    continue;
                }
            }
        }

        let Some(cur) = current.as_mut() else {
            continue;
        };

        let remaining = &cur.out_pending[cur.out_pending_pos..];
        let to_write = remaining.len().min(free);
        if to_write > 0
            && let Ok(mut chunk) = producer.write_chunk(to_write)
        {
            let slice = &remaining[..to_write];
            let (d1, d2) = chunk.as_mut_slices();
            let n1 = d1.len();
            d1.copy_from_slice(&slice[..n1]);
            d2.copy_from_slice(&slice[n1..]);
            chunk.commit_all();
            cur.out_pending_pos += to_write;

            let (mut pl, mut pr) = (0.0_f32, 0.0_f32);
            for frame in slice.chunks(out_channels.max(1)) {
                pl = pl.max(frame[0].abs());
                if frame.len() > 1 {
                    pr = pr.max(frame[1].abs());
                } else {
                    pr = pl;
                }
            }
            metrics.peak_left_bits.store(pl.to_bits(), Ordering::Relaxed);
            metrics.peak_right_bits.store(pr.to_bits(), Ordering::Relaxed);

            let bands = spectrum.push_interleaved(slice, out_channels, out_rate);
            for (i, &val) in bands.iter().enumerate() {
                metrics.spectrum[i].store(val.to_bits(), Ordering::Relaxed);
            }

            metrics
                .position_ms
                .store(cur.current_relative_ms(), Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrackReplayGainUpdate {
    pub track_id: TrackId,
    pub track_gain_db: f32,
    pub track_peak: f32,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

fn analyze_track_ebu(
    path: &Path,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
) -> Result<(EbuR128, f32, f32), AudioError> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file) as Box<dyn MediaSource>, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut reader = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let (track_idx, params) = {
        let st = reader
            .default_track(TrackType::Audio)
            .ok_or_else(|| AudioError::Decode("no audio track".into()))?;
        let p = match &st.codec_params {
            Some(CodecParameters::Audio(p)) => p.clone(),
            _ => return Err(AudioError::Decode("missing audio params".into())),
        };
        (st.id, p)
    };

    let rate = params.sample_rate.unwrap_or(44100);
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1) as u32;
    let mut decoder = opus_codec::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let start_offset = start_ms.unwrap_or(0);
    if start_offset > 0 {
        let time = Time::try_from_secs_f64(start_offset as f64 / 1000.0).unwrap_or_default();
        let _ = reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(track_idx),
            },
        );
    }

    let mut ebu = EbuR128::new(channels, rate, Mode::I | Mode::TRUE_PEAK)
        .map_err(|e| AudioError::Decode(e.to_string()))?;
    let mut pcm = Vec::new();
    let mut frames_seen = (start_offset * rate as u64) / 1000;

    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.track_id != track_idx {
            continue;
        }
        if let Some(end) = end_ms
            && (frames_seen * 1000) / rate.max(1) as u64 >= end
        {
            break;
        }
        if let Ok(decoded) = decoder.decode(&pkt) {
            let f = decoded.frames();
            frames_seen += f as u64;
            pcm.clear();
            decoded.copy_to_vec_interleaved(&mut pcm);
            let _ = ebu.add_frames_f32(&pcm);
        }
    }

    let lufs = ebu
        .loudness_global()
        .map_err(|e| AudioError::Decode(e.to_string()))?;
    let gain_db = (-18.0 - lufs) as f32;
    let mut peak = 0.0_f32;
    for ch in 0..channels {
        if let Ok(p) = ebu.true_peak(ch) {
            peak = peak.max(p as f32);
        }
    }
    Ok((ebu, gain_db, peak))
}

/// Scans an audio file with EBU R128 and returns `(replaygain_track_gain_db, track_peak)`.
pub fn scan_replay_gain(path: &Path) -> Result<(f32, f32), AudioError> {
    let (_, gain, peak) = analyze_track_ebu(path, None, None)?;
    Ok((gain, peak))
}

/// Scans a collection of tracks as one album (computing both per-track and shared album ReplayGain).
pub fn scan_album_replay_gain(tracks: &[Track]) -> Result<Vec<TrackReplayGainUpdate>, AudioError> {
    let mut analyzers = Vec::with_capacity(tracks.len());
    let mut track_results = Vec::with_capacity(tracks.len());
    let mut album_peak = 0.0_f32;

    for t in tracks {
        let (ebu, gain, peak) = analyze_track_ebu(&t.path, t.start_ms, t.end_ms)?;
        album_peak = album_peak.max(peak);
        analyzers.push(ebu);
        track_results.push((t.id, gain, peak));
    }

    let album_lufs = EbuR128::loudness_global_multiple(analyzers.iter())
        .map_err(|e| AudioError::Decode(e.to_string()))?;
    let album_gain = (-18.0 - album_lufs) as f32;

    Ok(track_results
        .into_iter()
        .map(|(track_id, track_gain_db, track_peak)| TrackReplayGainUpdate {
            track_id,
            track_gain_db,
            track_peak,
            album_gain_db: Some(album_gain),
            album_peak: Some(album_peak),
        })
        .collect())
}

/// Computes `buckets` normalized amplitude peak values (`0.0..=1.0`) across an audio file (respecting CUE slice bounds if given).
pub fn compute_waveform_peaks(path: &Path, buckets: usize) -> Result<Vec<f32>, AudioError> {
    compute_waveform_peaks_range(path, None, None, buckets)
}

pub fn compute_waveform_peaks_range(
    path: &Path,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    buckets: usize,
) -> Result<Vec<f32>, AudioError> {
    let buckets = buckets.max(16);
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file) as Box<dyn MediaSource>, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut reader = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let (track_idx, params, total_frames) = {
        let st = reader
            .default_track(TrackType::Audio)
            .ok_or_else(|| AudioError::Decode("no audio track".into()))?;
        let p = match &st.codec_params {
            Some(CodecParameters::Audio(p)) => p.clone(),
            _ => return Err(AudioError::Decode("missing audio params".into())),
        };
        let frames = st.num_frames.unwrap_or(0);
        (st.id, p, frames)
    };

    let rate = params.sample_rate.unwrap_or(44100);
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);
    let mut decoder = opus_codec::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let start_offset = start_ms.unwrap_or(0);
    if start_offset > 0 {
        let time = Time::try_from_secs_f64(start_offset as f64 / 1000.0).unwrap_or_default();
        let _ = reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(track_idx),
            },
        );
    }

    let mut pcm: Vec<f32> = Vec::new();
    let mut frame_peaks = Vec::new();
    let mut out = vec![0.0_f32; buckets];

    let has_cue_bounds = start_ms.is_some() || end_ms.is_some();
    if !has_cue_bounds && let Some(tf) = std::num::NonZeroU64::new(total_frames) {
        let mut frame_idx = 0_u64;
        while let Ok(Some(pkt)) = reader.next_packet() {
            if pkt.track_id != track_idx {
                continue;
            }
            if let Ok(decoded) = decoder.decode(&pkt) {
                pcm.clear();
                decoded.copy_to_vec_interleaved(&mut pcm);
                for frame in pcm.chunks_exact(channels) {
                    let amp = frame.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
                    let b = ((frame_idx * buckets as u64) / tf.get()) as usize;
                    if b < buckets && amp > out[b] {
                        out[b] = amp;
                    }
                    frame_idx += 1;
                }
            }
        }
    } else {
        let mut frames_seen = (start_offset * rate as u64) / 1000;
        while let Ok(Some(pkt)) = reader.next_packet() {
            if pkt.track_id != track_idx {
                continue;
            }
            if let Some(end) = end_ms
                && (frames_seen * 1000) / rate.max(1) as u64 >= end
            {
                break;
            }
            if let Ok(decoded) = decoder.decode(&pkt) {
                frames_seen += decoded.frames() as u64;
                pcm.clear();
                decoded.copy_to_vec_interleaved(&mut pcm);
                for frame in pcm.chunks_exact(channels) {
                    frame_peaks.push(frame.iter().map(|s| s.abs()).fold(0.0_f32, f32::max));
                }
            }
        }
        if !frame_peaks.is_empty() {
            let total = frame_peaks.len();
            for (i, &amp) in frame_peaks.iter().enumerate() {
                let b = (i * buckets) / total;
                if b < buckets && amp > out[b] {
                    out[b] = amp;
                }
            }
        }
    }

    Ok(out)
}

/// Decodes an audio file and writes a standard 16-bit PCM WAV stream to `writer` (for external CLI encoders).
pub fn stream_as_wav(path: &Path, writer: &mut impl Write) -> Result<(u32, u16), AudioError> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file) as Box<dyn MediaSource>, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut reader = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let (track_idx, params, total_frames) = {
        let st = reader
            .default_track(TrackType::Audio)
            .ok_or_else(|| AudioError::Decode("no audio track".into()))?;
        let p = match &st.codec_params {
            Some(CodecParameters::Audio(p)) => p.clone(),
            _ => return Err(AudioError::Decode("missing audio params".into())),
        };
        (st.id, p, st.num_frames.unwrap_or(0))
    };

    let rate = params.sample_rate.unwrap_or(44100);
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1) as u16;
    let mut decoder = opus_codec::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    let data_bytes = (total_frames * channels as u64 * 2).min(u32::MAX as u64 - 36) as u32;
    let riff_size = if total_frames > 0 { 36 + data_bytes } else { u32::MAX };
    let data_chunk_size = if total_frames > 0 { data_bytes } else { u32::MAX };

    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_size.to_le_bytes())?;
    writer.write_all(b"WAVEfmt ")?;
    writer.write_all(&16_u32.to_le_bytes())?;
    writer.write_all(&1_u16.to_le_bytes())?;
    writer.write_all(&channels.to_le_bytes())?;
    writer.write_all(&rate.to_le_bytes())?;
    writer.write_all(&(rate * channels as u32 * 2).to_le_bytes())?;
    writer.write_all(&(channels * 2).to_le_bytes())?;
    writer.write_all(&16_u16.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_chunk_size.to_le_bytes())?;

    let mut pcm: Vec<f32> = Vec::new();
    let mut bytes_buf = Vec::new();
    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.track_id != track_idx {
            continue;
        }
        if let Ok(decoded) = decoder.decode(&pkt) {
            pcm.clear();
            decoded.copy_to_vec_interleaved(&mut pcm);
            bytes_buf.clear();
            bytes_buf.reserve(pcm.len() * 2);
            for &s in &pcm {
                let sample = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                bytes_buf.extend_from_slice(&sample.to_le_bytes());
            }
            writer.write_all(&bytes_buf)?;
        }
    }
    writer.flush()?;
    Ok((rate, channels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::{AudioProperties, ReplayGainInfo, TagMap};
    use std::io::Cursor;

    fn make_sine_wav(sample_rate: u32, secs: f32) -> Vec<u8> {
        let num_samples = (sample_rate as f32 * secs) as u32;
        let data_bytes = num_samples * 2 * 2;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16_u32.to_le_bytes());
        buf.extend_from_slice(&1_u16.to_le_bytes());
        buf.extend_from_slice(&2_u16.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 4).to_le_bytes());
        buf.extend_from_slice(&4_u16.to_le_bytes());
        buf.extend_from_slice(&16_u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let t = i as f32 / sample_rate as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.25 * i16::MAX as f32) as i16;
            buf.extend_from_slice(&s.to_le_bytes());
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    #[test]
    fn decodes_and_resamples_synthetic_wav() {
        let wav = make_sine_wav(44100, 0.25);
        let mss = MediaSourceStream::new(Box::new(Cursor::new(wav)), Default::default());
        let track = Track {
            id: TrackId(1),
            path: "sine.wav".into(),
            subsong_index: None,
            start_ms: None,
            end_ms: None,
            file_size: 0,
            modified_unix_secs: 0,
            added_unix_secs: 0,
            last_played_unix_secs: None,
            audio: AudioProperties::default(),
            replay_gain: ReplayGainInfo::default(),
            tags: TagMap::new(),
            rating: None,
            play_count: 0,
        };

        let mut dsp = DspRack::new(48000);
        let mut dec = OpenedDecoder::open_source(mss, track, 1.0, 48000).unwrap();
        let mut total_samples = 0;
        while dec.decode_more(2, 1.0, &mut dsp).unwrap() {
            total_samples += dec.out_pending.len();
        }
        assert!(total_samples > 0);
    }
}
