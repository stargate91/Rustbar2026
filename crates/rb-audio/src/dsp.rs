use realfft::{RealFftPlanner, RealToComplex};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::sync::Arc;

pub const EQ_BAND_CENTERS_HZ: [f32; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqConfig {
    pub enabled: bool,
    pub preamp_db: f32,
    pub bands_db: [f32; 10],
}

impl Default for EqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands_db: [0.0; 10],
        }
    }
}

impl EqConfig {
    pub fn preset_flat() -> Self {
        Self::default()
    }

    pub fn preset_rock() -> Self {
        Self {
            enabled: true,
            preamp_db: -2.0,
            bands_db: [4.5, 3.5, 2.0, 0.5, -1.5, -1.0, 1.5, 3.5, 4.5, 4.5],
        }
    }

    pub fn preset_bass_boost() -> Self {
        Self {
            enabled: true,
            preamp_db: -3.0,
            bands_db: [6.0, 5.0, 3.5, 1.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        }
    }

    pub fn preset_vocal() -> Self {
        Self {
            enabled: true,
            preamp_db: -1.0,
            bands_db: [-2.0, -1.5, -0.5, 1.5, 3.5, 4.0, 3.5, 1.5, 0.0, -1.0],
        }
    }
}

#[derive(Clone, Copy, Default)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    fn peaking(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Self {
        if gain_db.abs() < 0.01 || freq >= sample_rate * 0.45 {
            return Self {
                b0: 1.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 0.0,
            };
        }
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, x: f32, c: BiquadCoeffs) -> f32 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

/// 10-band stereo parametric/graphic biquad equalizer.
pub struct GraphicEq {
    sample_rate: u32,
    config: EqConfig,
    preamp_linear: f32,
    coeffs: [BiquadCoeffs; 10],
    left: [BiquadState; 10],
    right: [BiquadState; 10],
}

impl GraphicEq {
    pub fn new(sample_rate: u32, config: EqConfig) -> Self {
        let mut eq = Self {
            sample_rate: sample_rate.max(8000),
            config: config.clone(),
            preamp_linear: 1.0,
            coeffs: [BiquadCoeffs::default(); 10],
            left: [BiquadState::default(); 10],
            right: [BiquadState::default(); 10],
        };
        eq.recompute(config);
        eq
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(8000);
        let cfg = self.config.clone();
        self.recompute(cfg);
    }

    pub fn recompute(&mut self, config: EqConfig) {
        self.preamp_linear = if config.enabled {
            10.0_f32.powf(config.preamp_db / 20.0)
        } else {
            1.0
        };
        for (i, &freq) in EQ_BAND_CENTERS_HZ.iter().enumerate() {
            self.coeffs[i] =
                BiquadCoeffs::peaking(self.sample_rate as f32, freq, 1.41, config.bands_db[i]);
        }
        self.config = config;
    }

    pub fn reset(&mut self) {
        self.left = [BiquadState::default(); 10];
        self.right = [BiquadState::default(); 10];
    }

    pub fn process_stereo_interleaved(&mut self, samples: &mut [f32]) {
        if !self.config.enabled {
            return;
        }
        let preamp = self.preamp_linear;
        for frame in samples.as_chunks_mut::<2>().0 {
            let mut l = frame[0] * preamp;
            let mut r = frame[1] * preamp;
            for band in 0..10 {
                let c = self.coeffs[band];
                l = self.left[band].process(l, c);
                r = self.right[band].process(r, c);
            }
            frame[0] = l;
            frame[1] = r;
        }
    }
}

pub const SPECTRUM_BANDS: usize = 32;
const FFT_SIZE: usize = 2048;

/// Computes 32 logarithmic FFT spectrum bands from interleaved audio.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    ring: Vec<f32>,
    ring_pos: usize,
    input: Vec<f32>,
    spectrum: Vec<realfft::num_complex::Complex<f32>>,
    bands: [f32; SPECTRUM_BANDS],
}

impl SpectrumAnalyzer {
    pub fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let spectrum = fft.make_output_vec();
        let window: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos()))
            .collect();
        Self {
            fft,
            window,
            ring: vec![0.0; FFT_SIZE],
            ring_pos: 0,
            input: vec![0.0; FFT_SIZE],
            spectrum,
            bands: [0.0; SPECTRUM_BANDS],
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.bands.fill(0.0);
    }

    /// Feeds interleaved samples (`channels` >= 1) and returns updated 32 normalized log bands.
    pub fn push_interleaved(&mut self, samples: &[f32], channels: usize, sample_rate: u32) -> [f32; SPECTRUM_BANDS] {
        let ch = channels.max(1);
        for frame in samples.chunks_exact(ch) {
            let mono = if ch >= 2 {
                0.5 * (frame[0] + frame[1])
            } else {
                frame[0]
            };
            self.ring[self.ring_pos] = mono;
            self.ring_pos = (self.ring_pos + 1) % FFT_SIZE;
        }

        for i in 0..FFT_SIZE {
            let idx = (self.ring_pos + i) % FFT_SIZE;
            self.input[i] = self.ring[idx] * self.window[i];
        }

        let _ = self.fft.process(&mut self.input, &mut self.spectrum);

        let nyquist = (sample_rate.max(8000) as f32) * 0.5;
        let min_freq = 30.0_f32;
        let max_freq = nyquist.min(18_000.0);
        let bin_hz = sample_rate.max(8000) as f32 / FFT_SIZE as f32;

        for b in 0..SPECTRUM_BANDS {
            let f0 = min_freq * (max_freq / min_freq).powf(b as f32 / SPECTRUM_BANDS as f32);
            let f1 = min_freq * (max_freq / min_freq).powf((b + 1) as f32 / SPECTRUM_BANDS as f32);
            let bin0 = ((f0 / bin_hz).floor() as usize).clamp(1, self.spectrum.len() - 1);
            let bin1 = ((f1 / bin_hz).ceil() as usize).clamp(bin0 + 1, self.spectrum.len());

            let mut max_mag = 0.0_f32;
            for c in &self.spectrum[bin0..bin1] {
                let mag = c.norm() / (FFT_SIZE as f32 * 0.25);
                if mag > max_mag {
                    max_mag = mag;
                }
            }
            let db = 20.0 * (max_mag.max(1e-6)).log10();
            let norm = ((db + 64.0) / 64.0).clamp(0.0, 1.0);
            // Fast attack, smooth decay
            if norm >= self.bands[b] {
                self.bands[b] = norm;
            } else {
                self.bands[b] = self.bands[b] * 0.78 + norm * 0.22;
            }
        }
        self.bands
    }
}

impl Default for SpectrumAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossfeedConfig {
    pub enabled: bool,
    pub cutoff_hz: f32,
    pub feed_db: f32,
}

impl Default for CrossfeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cutoff_hz: 700.0,
            feed_db: 4.5,
        }
    }
}

/// Bauer stereophonic-to-binaural (BS2B-style) headphone crossfeed filter.
///
/// Uses the identity `out_L = in_L - lpf(in_L) + lpf(in_R)` with DC crossfeed gain
/// `k / (1 + k)` where `k = 10^(-feed_db / 20)`. Mono signals cancel cleanly with
/// zero tonal coloration while stereo separation tapers smoothly below `cutoff_hz`.
pub struct CrossfeedDsp {
    sample_rate: u32,
    config: CrossfeedConfig,
    x_pole: f32,
    cross_gain: f32,
    lp_l: f32,
    lp_r: f32,
}

impl CrossfeedDsp {
    pub fn new(sample_rate: u32, config: CrossfeedConfig) -> Self {
        let mut dsp = Self {
            sample_rate: sample_rate.max(8000),
            config: config.clone(),
            x_pole: 0.0,
            cross_gain: 0.0,
            lp_l: 0.0,
            lp_r: 0.0,
        };
        dsp.recompute(config);
        dsp
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(8000);
        let cfg = self.config.clone();
        self.recompute(cfg);
    }

    pub fn recompute(&mut self, config: CrossfeedConfig) {
        let fc = config.cutoff_hz.clamp(200.0, 2000.0);
        let feed_db = config.feed_db.clamp(1.0, 15.0);
        let k = 10.0_f32.powf(-feed_db / 20.0);
        self.cross_gain = k / (1.0 + k);
        self.x_pole = (-2.0 * PI * fc / self.sample_rate as f32).exp();
        self.config = config;
    }

    pub fn reset(&mut self) {
        self.lp_l = 0.0;
        self.lp_r = 0.0;
    }

    pub fn process_stereo_interleaved(&mut self, samples: &mut [f32]) {
        if !self.config.enabled {
            return;
        }
        let a = (1.0 - self.x_pole) * self.cross_gain;
        let x = self.x_pole;
        for frame in samples.as_chunks_mut::<2>().0 {
            let in_l = frame[0];
            let in_r = frame[1];
            self.lp_l = a * in_l + x * self.lp_l;
            self.lp_r = a * in_r + x * self.lp_r;
            frame[0] = in_l - self.lp_l + self.lp_r;
            frame[1] = in_r - self.lp_r + self.lp_l;
        }
    }
}

/// Transparent soft-clipping peak limiter active above -0.5 dBFS.
pub struct LimiterDsp {
    pub enabled: bool,
}

impl LimiterDsp {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub fn process_stereo_interleaved(&self, samples: &mut [f32]) {
        if !self.enabled {
            return;
        }
        const THRESHOLD: f32 = 0.944_060_9; // -0.5 dBFS
        const HEADROOM: f32 = 0.995 - THRESHOLD;
        for s in samples.iter_mut() {
            let abs = s.abs();
            if abs > THRESHOLD {
                let over = (abs - THRESHOLD) / HEADROOM;
                let shaped = THRESHOLD + HEADROOM * over.tanh();
                *s = shaped.copysign(*s);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DspKind {
    Crossfeed,
    Equalizer,
    SkipSilence,
    Downmix,
    Limiter,
}

impl DspKind {
    pub const DEFAULT_ORDER: [Self; 5] = [
        Self::Crossfeed,
        Self::Equalizer,
        Self::SkipSilence,
        Self::Downmix,
        Self::Limiter,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Crossfeed => "BS2B Crossfeed",
            Self::Equalizer => "10-Band Equalizer",
            Self::SkipSilence => "Skip Silence",
            Self::Downmix => "Channel Mixer / Downmix",
            Self::Limiter => "Soft Peak Limiter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkipSilenceConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub min_silence_ms: u32,
}

impl Default for SkipSilenceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -48.0,
            min_silence_ms: 400,
        }
    }
}

pub struct SkipSilenceDsp {
    sample_rate: u32,
    config: SkipSilenceConfig,
    threshold_linear: f32,
    min_frames: usize,
    silent_run_frames: usize,
}

impl SkipSilenceDsp {
    pub fn new(sample_rate: u32, config: SkipSilenceConfig) -> Self {
        let mut d = Self {
            sample_rate: sample_rate.max(8000),
            config: config.clone(),
            threshold_linear: 0.0,
            min_frames: 1,
            silent_run_frames: 0,
        };
        d.recompute(config);
        d
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(8000);
        let cfg = self.config.clone();
        self.recompute(cfg);
    }

    pub fn recompute(&mut self, config: SkipSilenceConfig) {
        let db = config.threshold_db.clamp(-80.0, -12.0);
        self.threshold_linear = 10.0_f32.powf(db / 20.0);
        let ms = config.min_silence_ms.clamp(50, 5000) as usize;
        self.min_frames = ((self.sample_rate as usize * ms) / 1000).max(1);
        self.config = config;
    }

    pub fn reset(&mut self) {
        self.silent_run_frames = 0;
    }

    pub fn process_stereo_vec(&mut self, samples: &mut Vec<f32>) {
        if !self.config.enabled || samples.len() < 2 {
            return;
        }
        let thresh = self.threshold_linear;
        let min_frames = self.min_frames;
        let pair_len = samples.len() / 2;
        let mut write = 0_usize;
        for read in 0..pair_len {
            let l = samples[read * 2];
            let r = samples[read * 2 + 1];
            let amp = l.abs().max(r.abs());
            if amp <= thresh {
                self.silent_run_frames = self.silent_run_frames.saturating_add(1);
                if self.silent_run_frames > min_frames {
                    continue;
                }
            } else {
                self.silent_run_frames = 0;
            }
            samples[write * 2] = l;
            samples[write * 2 + 1] = r;
            write += 1;
        }
        samples.truncate(write * 2);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DownmixMode {
    #[default]
    Off,
    MonoFold,
    SwapChannels,
}

impl DownmixMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Stereo (Pass-through)",
            Self::MonoFold => "Mono Fold-down (L+R)/2",
            Self::SwapChannels => "Swap L / R",
        }
    }
}

pub struct DownmixDsp {
    pub mode: DownmixMode,
}

impl DownmixDsp {
    pub fn process_stereo_interleaved(&self, samples: &mut [f32]) {
        match self.mode {
            DownmixMode::Off => {}
            DownmixMode::MonoFold => {
                for frame in samples.as_chunks_mut::<2>().0 {
                    let m = 0.5 * (frame[0] + frame[1]);
                    frame[0] = m;
                    frame[1] = m;
                }
            }
            DownmixMode::SwapChannels => {
                for frame in samples.as_chunks_mut::<2>().0 {
                    frame.swap(0, 1);
                }
            }
        }
    }
}

/// Configurable, reorderable stereo DSP rack + ReplayGain scaling.
pub struct DspRack {
    pub order: Vec<DspKind>,
    pub eq: GraphicEq,
    pub crossfeed: CrossfeedDsp,
    pub skip_silence: SkipSilenceDsp,
    pub downmix: DownmixDsp,
    pub limiter: LimiterDsp,
}

impl DspRack {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            order: DspKind::DEFAULT_ORDER.to_vec(),
            eq: GraphicEq::new(sample_rate, EqConfig::default()),
            crossfeed: CrossfeedDsp::new(sample_rate, CrossfeedConfig::default()),
            skip_silence: SkipSilenceDsp::new(sample_rate, SkipSilenceConfig::default()),
            downmix: DownmixDsp {
                mode: DownmixMode::Off,
            },
            limiter: LimiterDsp::new(false),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        self.eq.set_sample_rate(sample_rate);
        self.crossfeed.set_sample_rate(sample_rate);
        self.skip_silence.set_sample_rate(sample_rate);
    }

    pub fn reset(&mut self) {
        self.eq.reset();
        self.crossfeed.reset();
        self.skip_silence.reset();
    }

    pub fn process_stereo_vec(&mut self, samples: &mut Vec<f32>, gain: f32) {
        let mut gain_applied = false;
        let apply_gain = |buf: &mut [f32]| {
            if (gain - 1.0).abs() > 1e-6 {
                for s in buf.iter_mut() {
                    *s *= gain;
                }
            }
        };

        for idx in 0..self.order.len() {
            match self.order[idx] {
                DspKind::Crossfeed => self.crossfeed.process_stereo_interleaved(samples),
                DspKind::Equalizer => self.eq.process_stereo_interleaved(samples),
                DspKind::SkipSilence => self.skip_silence.process_stereo_vec(samples),
                DspKind::Downmix => self.downmix.process_stereo_interleaved(samples),
                DspKind::Limiter => {
                    if !gain_applied {
                        apply_gain(samples);
                        gain_applied = true;
                    }
                    self.limiter.process_stereo_interleaved(samples);
                }
            }
        }
        if !gain_applied {
            apply_gain(samples);
        }
    }

    pub fn process_stereo_interleaved(&mut self, samples: &mut [f32], gain: f32) {
        self.crossfeed.process_stereo_interleaved(samples);
        self.eq.process_stereo_interleaved(samples);
        self.downmix.process_stereo_interleaved(samples);
        if (gain - 1.0).abs() > 1e-6 {
            for s in samples.iter_mut() {
                *s *= gain;
            }
        }
        self.limiter.process_stereo_interleaved(samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biquad_eq_processes_without_nan() {
        let mut eq = GraphicEq::new(44100, EqConfig::preset_rock());
        let mut buf: Vec<f32> = (0..1024)
            .flat_map(|i| {
                let s = (i as f32 * 0.1).sin() * 0.5;
                [s, s]
            })
            .collect();
        eq.process_stereo_interleaved(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn spectrum_analyzer_detects_1khz_tone() {
        let mut spec = SpectrumAnalyzer::new();
        let samples: Vec<f32> = (0..FFT_SIZE)
            .flat_map(|i| {
                let t = i as f32 / 44100.0;
                let s = (t * 1000.0 * 2.0 * PI).sin() * 0.8;
                [s, s]
            })
            .collect();
        let bands = spec.push_interleaved(&samples, 2, 44100);
        let peak_band = bands
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(idx, _)| idx)
            .unwrap();
        // 1 kHz sits near the middle of 30 Hz..18 kHz log scale
        assert!((12..=22).contains(&peak_band), "peak_band={peak_band}");
    }

    #[test]
    fn crossfeed_preserves_mono_and_crosses_bass() {
        let mut xfeed = CrossfeedDsp::new(
            44100,
            CrossfeedConfig {
                enabled: true,
                cutoff_hz: 700.0,
                feed_db: 4.5,
            },
        );
        // Mono input should stay strictly mono with unity gain.
        let mut mono = vec![0.4_f32; 2048];
        xfeed.process_stereo_interleaved(&mut mono);
        assert!(mono.iter().all(|&s| (s - 0.4).abs() < 1e-5));

        xfeed.reset();
        // Pure left DC step should bleed partially into right channel.
        let mut left_only = vec![0.0_f32; 4096];
        for frame in left_only.as_chunks_mut::<2>().0 {
            frame[0] = 0.8;
        }
        xfeed.process_stereo_interleaved(&mut left_only);
        let last_r = left_only[left_only.len() - 1];
        assert!(last_r > 0.25 && last_r < 0.4, "last_r={last_r}");
    }

    #[test]
    fn soft_limiter_bounds_peaks_under_unity() {
        let limiter = LimiterDsp::new(true);
        let mut samples = vec![0.2, -0.5, 1.8, -2.5];
        limiter.process_stereo_interleaved(&mut samples);
        assert!((samples[0] - 0.2).abs() < 1e-6);
        assert!((samples[1] + 0.5).abs() < 1e-6);
        assert!(samples[2] > 0.94 && samples[2] < 1.0);
        assert!(samples[3] < -0.94 && samples[3] > -1.0);
    }

    #[test]
    fn skip_silence_and_downmix_behave_cleanly() {
        let mut skip = SkipSilenceDsp::new(
            10_000,
            SkipSilenceConfig {
                enabled: true,
                threshold_db: -40.0,
                min_silence_ms: 50, // 500 frames
            },
        );
        // 1000 silent frames + 100 loud frames
        let mut buf = vec![0.0_f32; 2000];
        for _ in 0..100 {
            buf.extend_from_slice(&[0.5, -0.5]);
        }
        skip.process_stereo_vec(&mut buf);
        // Should keep 500 allowed silence frames + 100 loud frames = 600 frames (1200 samples)
        assert_eq!(buf.len(), 1200);

        let downmix = DownmixDsp {
            mode: DownmixMode::MonoFold,
        };
        let mut lr = vec![0.8_f32, 0.2];
        downmix.process_stereo_interleaved(&mut lr);
        assert!((lr[0] - 0.5).abs() < 1e-6);
        assert!((lr[1] - 0.5).abs() < 1e-6);

        let swap = DownmixDsp {
            mode: DownmixMode::SwapChannels,
        };
        swap.process_stereo_interleaved(&mut lr);
        let mut asym = vec![0.9_f32, -0.3];
        swap.process_stereo_interleaved(&mut asym);
        assert!((asym[0] + 0.3).abs() < 1e-6);
        assert!((asym[1] - 0.9).abs() < 1e-6);
    }
}

