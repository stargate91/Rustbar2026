use crate::{AudioError, opus_codec};
use ebur128::{EbuR128, Mode};
use rb_core::{Track, TrackId};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

#[derive(Debug, Clone)]
pub struct TrackReplayGainUpdate {
    pub track_id: TrackId,
    pub track_gain_db: f32,
    pub track_peak: f32,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

struct OpenedAnalysisTrack {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_idx: u32,
    rate: u32,
    channels: usize,
    total_frames: u64,
}

fn open_symphonia_track(path: &Path, start_ms: Option<u64>) -> Result<OpenedAnalysisTrack, AudioError> {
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
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);
    let decoder = opus_codec::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| AudioError::Decode(e.to_string()))?;

    if let Some(start_offset) = start_ms
        && start_offset > 0
    {
        let time = Time::try_from_secs_f64(start_offset as f64 / 1000.0).unwrap_or_default();
        let _ = reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(track_idx),
            },
        );
    }

    Ok(OpenedAnalysisTrack {
        reader,
        decoder,
        track_idx,
        rate,
        channels,
        total_frames,
    })
}

fn analyze_track_ebu(
    path: &Path,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
) -> Result<(EbuR128, f32, f32), AudioError> {
    let mut opened = open_symphonia_track(path, start_ms)?;
    let channels_u32 = opened.channels as u32;
    let mut ebu = EbuR128::new(channels_u32, opened.rate, Mode::I | Mode::TRUE_PEAK)
        .map_err(|e| AudioError::Decode(e.to_string()))?;
    let mut pcm = Vec::new();
    let start_offset = start_ms.unwrap_or(0);
    let mut frames_seen = (start_offset * opened.rate as u64) / 1000;

    while let Ok(Some(pkt)) = opened.reader.next_packet() {
        if pkt.track_id != opened.track_idx {
            continue;
        }
        if let Some(end) = end_ms
            && (frames_seen * 1000) / opened.rate.max(1) as u64 >= end
        {
            break;
        }
        if let Ok(decoded) = opened.decoder.decode(&pkt) {
            frames_seen += decoded.frames() as u64;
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
    for ch in 0..channels_u32 {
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

/// Computes `buckets` normalized amplitude peak values (`0.0..=1.0`) across an audio file.
pub fn compute_waveform_peaks(path: &Path, buckets: usize) -> Result<Vec<f32>, AudioError> {
    compute_waveform_peaks_range(path, None, None, buckets)
}

/// Computes `buckets` normalized amplitude peak values across an optional CUE subtrack time range.
pub fn compute_waveform_peaks_range(
    path: &Path,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    buckets: usize,
) -> Result<Vec<f32>, AudioError> {
    let buckets = buckets.max(16);
    let mut opened = open_symphonia_track(path, start_ms)?;

    let mut pcm: Vec<f32> = Vec::new();
    let mut frame_peaks = Vec::new();
    let mut out = vec![0.0_f32; buckets];
    let start_offset = start_ms.unwrap_or(0);

    let has_cue_bounds = start_ms.is_some() || end_ms.is_some();
    if !has_cue_bounds && let Some(tf) = std::num::NonZeroU64::new(opened.total_frames) {
        let mut frame_idx = 0_u64;
        while let Ok(Some(pkt)) = opened.reader.next_packet() {
            if pkt.track_id != opened.track_idx {
                continue;
            }
            if let Ok(decoded) = opened.decoder.decode(&pkt) {
                pcm.clear();
                decoded.copy_to_vec_interleaved(&mut pcm);
                for frame in pcm.chunks_exact(opened.channels) {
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
        let mut frames_seen = (start_offset * opened.rate as u64) / 1000;
        while let Ok(Some(pkt)) = opened.reader.next_packet() {
            if pkt.track_id != opened.track_idx {
                continue;
            }
            if let Some(end) = end_ms
                && (frames_seen * 1000) / opened.rate.max(1) as u64 >= end
            {
                break;
            }
            if let Ok(decoded) = opened.decoder.decode(&pkt) {
                frames_seen += decoded.frames() as u64;
                pcm.clear();
                decoded.copy_to_vec_interleaved(&mut pcm);
                for frame in pcm.chunks_exact(opened.channels) {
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

/// Decodes an audio file and writes a standard 16-bit PCM WAV stream to `writer`.
pub fn stream_as_wav(path: &Path, writer: &mut impl Write) -> Result<(u32, u16), AudioError> {
    let mut opened = open_symphonia_track(path, None)?;
    let channels = opened.channels as u16;
    let rate = opened.rate;

    let data_bytes = (opened.total_frames * channels as u64 * 2).min(u32::MAX as u64 - 36) as u32;
    let riff_size = if opened.total_frames > 0 { 36 + data_bytes } else { u32::MAX };
    let data_chunk_size = if opened.total_frames > 0 { data_bytes } else { u32::MAX };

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
    while let Ok(Some(pkt)) = opened.reader.next_packet() {
        if pkt.track_id != opened.track_idx {
            continue;
        }
        if let Ok(decoded) = opened.decoder.decode(&pkt) {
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

