use crate::dsp::DspRack;
use crate::{AudioError, opus_codec};
use rb_core::Track;
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use tracing::{debug, info, warn};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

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
        stderr: Option<ChildStderr>,
        byte_buf: Vec<u8>,
        read_chunk: Vec<u8>,
        produced_any: bool,
    },
}

pub(crate) struct OpenedDecoder {
    pub(crate) track: Track,
    rg_linear: f32,
    backend: DecoderBackend,
    pub(crate) src_rate: u32,
    src_channels: usize,
    resampler: Option<Fft<f32>>,
    resample_in: Vec<f32>,
    pcm_scratch: Vec<f32>,
    stereo_scratch: Vec<f32>,
    resample_chunk_scratch: Vec<f32>,
    pub(crate) out_pending: Vec<f32>,
    pub(crate) out_pending_pos: usize,
    frames_decoded: u64,
    start_offset_ms: u64,
}

fn spawn_ffmpeg_stream(
    path: &Path,
    start_ms: u64,
    sample_rate: u32,
) -> Result<(FfmpegProcess, BufReader<ChildStdout>, Option<ChildStderr>), AudioError> {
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
    let is_http = path
        .to_str()
        .is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"));
    if is_http {
        cmd.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "2"]);
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-vn", "-sn", "-dn", "-ac", "2", "-ar"])
        .arg(sample_rate.to_string())
        .args(["-f", "f32le", "-acodec", "pcm_f32le", "-v", "error", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        AudioError::Decode(format!("FFmpeg fallback unavailable for {}: {e}", path.display()))
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AudioError::Decode("FFmpeg stdout unavailable".into()))?;
    let stderr = child.stderr.take();
    Ok((FfmpegProcess { child }, BufReader::new(stdout), stderr))
}

impl OpenedDecoder {
    pub(crate) fn open(track: Track, rg_linear: f32, out_rate: u32) -> Result<Self, AudioError> {
        if track.is_stream() {
            info!("Opening live HTTP stream via FFmpeg: {}", track.path.display());
            return Self::open_ffmpeg(
                track,
                rg_linear,
                out_rate,
                AudioError::Decode("HTTP stream requires FFmpeg backend".into()),
            );
        }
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

        info!(
            "Using FFmpeg fallback for {} (Symphonia: {sym_err})",
            track.path.display()
        );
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
        let (proc, stdout, stderr) = spawn_ffmpeg_stream(&track.path, start_offset_ms, src_rate)
            .map_err(|ff_err| AudioError::Decode(format!("{sym_err}; {ff_err}")))?;
        let resampler = build_resampler(src_rate, out_rate)?;

        Ok(Self {
            track,
            rg_linear,
            backend: DecoderBackend::Ffmpeg {
                proc,
                stdout,
                stderr,
                byte_buf: Vec::new(),
                read_chunk: vec![0_u8; 32 * 1024],
                produced_any: false,
            },
            src_rate,
            src_channels: 2,
            resampler,
            resample_in: Vec::new(),
            pcm_scratch: Vec::new(),
            stereo_scratch: Vec::new(),
            resample_chunk_scratch: Vec::new(),
            out_pending: Vec::new(),
            out_pending_pos: 0,
            frames_decoded: (start_offset_ms * src_rate as u64) / 1000,
            start_offset_ms,
        })
    }

    pub(crate) fn open_source(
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
            if let Err(e) = reader.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(track_idx),
                },
            ) {
                warn!(
                    "Initial CUE seek to {start_offset_ms} ms failed for {}: {e}",
                    track.path.display()
                );
            }
        }
        debug!(
            "Opened Symphonia decoder: {} ({} Hz, {} ch)",
            track.path.display(),
            src_rate,
            src_channels
        );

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
            stereo_scratch: Vec::new(),
            resample_chunk_scratch: Vec::new(),
            out_pending: Vec::new(),
            out_pending_pos: 0,
            frames_decoded: (start_offset_ms * src_rate as u64) / 1000,
            start_offset_ms,
        })
    }

    pub(crate) fn reconfigure_output_rate(&mut self, out_rate: u32) -> Result<(), AudioError> {
        self.resampler = build_resampler(self.src_rate, out_rate)?;
        self.resample_in.clear();
        self.out_pending.clear();
        self.out_pending_pos = 0;
        Ok(())
    }

    pub(crate) fn seek_relative_ms(&mut self, rel_ms: u64) {
        let abs_ms = self.start_offset_ms + rel_ms;
        match &mut self.backend {
            DecoderBackend::Symphonia {
                reader,
                decoder,
                track_idx,
            } => {
                let time = Time::try_from_secs_f64(abs_ms as f64 / 1000.0).unwrap_or_default();
                match reader.seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time,
                        track_id: Some(*track_idx),
                    },
                ) {
                    Ok(_) => {
                        decoder.reset();
                        self.resample_in.clear();
                        self.out_pending.clear();
                        self.out_pending_pos = 0;
                        self.frames_decoded = (abs_ms * self.src_rate as u64) / 1000;
                    }
                    Err(e) => {
                        warn!(
                            "Symphonia seek to {abs_ms} ms failed for {}: {e}",
                            self.track.path.display()
                        );
                    }
                }
            }
            DecoderBackend::Ffmpeg {
                proc,
                stdout,
                stderr,
                byte_buf,
                ..
            } => match spawn_ffmpeg_stream(&self.track.path, abs_ms, self.src_rate) {
                Ok((new_proc, new_stdout, new_stderr)) => {
                    *proc = new_proc;
                    *stdout = new_stdout;
                    *stderr = new_stderr;
                    byte_buf.clear();
                    self.resample_in.clear();
                    self.out_pending.clear();
                    self.out_pending_pos = 0;
                    self.frames_decoded = (abs_ms * self.src_rate as u64) / 1000;
                }
                Err(e) => {
                    warn!(
                        "FFmpeg seek respawn at {abs_ms} ms failed for {}: {e}",
                        self.track.path.display()
                    );
                }
            },
        }
    }

    pub(crate) fn current_relative_ms(&self) -> u64 {
        let abs_ms = (self.frames_decoded * 1000) / self.src_rate.max(1) as u64;
        abs_ms.saturating_sub(self.start_offset_ms)
    }

    pub(crate) fn remaining_ms(&self) -> u64 {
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
            dsp.process_stereo_vec(&mut stereo, gain);
            push_adapted_channels(&stereo, out_channels, 1.0, &mut self.out_pending);
            self.resample_in.clear();
            if !self.out_pending.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn push_stereo_from_scratch(
        &mut self,
        out_channels: usize,
        gain: f32,
        dsp: &mut DspRack,
    ) -> Result<bool, AudioError> {
        if let Some(ref mut rs) = self.resampler {
            self.resample_in.extend_from_slice(&self.stereo_scratch);
            let chunk_frames = rs.input_frames_next();
            let chunk_samples = chunk_frames * 2;
            let mut offset = 0usize;
            while self.resample_in.len().saturating_sub(offset) >= chunk_samples {
                self.resample_chunk_scratch.clear();
                self.resample_chunk_scratch
                    .extend_from_slice(&self.resample_in[offset..offset + chunk_samples]);
                offset += chunk_samples;
                let slice = std::mem::take(&mut self.resample_chunk_scratch);
                let in_buf = InterleavedOwned::new_from(slice, 2, chunk_frames)
                    .map_err(|e| AudioError::Decode(e.to_string()))?;
                let mut out_buf = InterleavedOwned::<f32>::new(0.0, 2, rs.output_frames_next());
                let (_, produced) = rs
                    .process_into_buffer(&in_buf, &mut out_buf, None)
                    .map_err(|e| AudioError::Decode(e.to_string()))?;
                self.resample_chunk_scratch = in_buf.take_data();
                let mut data = out_buf.take_data();
                let take = (produced * 2).min(data.len());
                data.truncate(take);
                dsp.process_stereo_vec(&mut data, gain);
                push_adapted_channels(&data, out_channels, 1.0, &mut self.out_pending);
            }
            if offset > 0 {
                self.resample_in.drain(..offset);
            }
            Ok(!self.out_pending.is_empty())
        } else {
            dsp.process_stereo_vec(&mut self.stereo_scratch, gain);
            push_adapted_channels(&self.stereo_scratch, out_channels, 1.0, &mut self.out_pending);
            Ok(!self.out_pending.is_empty())
        }
    }

    /// Decodes the next packet into `out_pending` (interleaved `out_channels` f32, ReplayGain applied;
    /// master volume is applied in real time inside the hardware output callback).
    pub(crate) fn decode_more(
        &mut self,
        out_channels: usize,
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

        let gain = self.rg_linear;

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

                    adapt_to_stereo(&self.pcm_scratch, self.src_channels, &mut self.stereo_scratch);
                    if self.push_stereo_from_scratch(out_channels, gain, dsp)? {
                        return Ok(true);
                    }
                }
                DecoderBackend::Ffmpeg {
                    stdout,
                    stderr,
                    byte_buf,
                    read_chunk,
                    produced_any,
                    ..
                } => {
                    let n = stdout.read(read_chunk)?;
                    if n == 0 {
                        if !*produced_any {
                            let mut err_detail = String::new();
                            if let Some(mut se) = stderr.take() {
                                let _ = se.by_ref().take(4096).read_to_string(&mut err_detail);
                            }
                            let trimmed = err_detail.trim();
                            let msg = if trimmed.is_empty() {
                                format!("FFmpeg failed to decode {}", self.track.path.display())
                            } else {
                                format!(
                                    "FFmpeg failed on {}: {trimmed}",
                                    self.track.path.display()
                                )
                            };
                            return Err(AudioError::Decode(msg));
                        }
                        return self.flush_resampler_tail(out_channels, gain, dsp);
                    }
                    byte_buf.extend_from_slice(&read_chunk[..n]);
                    let usable_bytes = (byte_buf.len() / 8) * 8;
                    if usable_bytes == 0 {
                        continue;
                    }
                    *produced_any = true;
                    self.stereo_scratch.clear();
                    self.stereo_scratch.reserve(usable_bytes / 4);
                    for chunk in byte_buf[..usable_bytes].as_chunks::<4>().0 {
                        self.stereo_scratch.push(f32::from_le_bytes(*chunk));
                    }
                    byte_buf.drain(..usable_bytes);
                    self.frames_decoded += (self.stereo_scratch.len() / 2) as u64;
                    if self.push_stereo_from_scratch(out_channels, gain, dsp)? {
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

fn adapt_to_stereo(samples: &[f32], src_channels: usize, dst: &mut Vec<f32>) {
    dst.clear();
    if src_channels == 2 {
        dst.extend_from_slice(samples);
    } else if src_channels == 1 {
        dst.reserve(samples.len() * 2);
        for &s in samples {
            dst.push(s);
            dst.push(s);
        }
    } else {
        let frames = samples.len() / src_channels.max(1);
        dst.reserve(frames * 2);
        for frame in samples.chunks_exact(src_channels) {
            dst.push(frame[0]);
            dst.push(frame[1]);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::{AudioProperties, ReplayGainInfo, TagMap, TrackId};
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
        while dec.decode_more(2, &mut dsp).unwrap() {
            total_samples += dec.out_pending.len();
        }
        assert!(total_samples > 0);
    }
}

