use opus_decoder::OpusDecoder;
use std::sync::LazyLock;
use symphonia::core::audio::{
    AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec, Channels, GenericAudioBufferRef,
    Position,
};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia::core::codecs::registry::{
    CodecRegistry, RegisterableAudioDecoder, SupportedAudioCodec,
};
use symphonia::core::errors::{Result, decode_error, unsupported_error};
use symphonia::core::packet::PacketRef;

static CUSTOM_CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder::<OpusSymphoniaDecoder>();
    registry
});

pub fn get_codecs() -> &'static CodecRegistry {
    &CUSTOM_CODECS
}

const OPUS_SUPPORTED: &[SupportedAudioCodec] = &[SupportedAudioCodec {
    id: CODEC_ID_OPUS,
    info: CodecInfo {
        short_name: "opus",
        long_name: "Opus",
        profiles: &[],
    },
}];

pub struct OpusSymphoniaDecoder {
    params: AudioCodecParameters,
    decoder: OpusDecoder,
    channels: usize,
    pcm_scratch: Vec<f32>,
    buf: AudioBuffer<f32>,
}

impl OpusSymphoniaDecoder {
    pub fn try_new(params: &AudioCodecParameters, _opts: &AudioDecoderOptions) -> Result<Self> {
        if params.codec != CODEC_ID_OPUS {
            return unsupported_error("opus: invalid codec");
        }
        let ch_count = params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(2)
            .clamp(1, 2);
        let decoder = OpusDecoder::new(48_000, ch_count)
            .map_err(|_| symphonia::core::errors::Error::Unsupported("opus: init failed"))?;
        let channels = if ch_count == 1 {
            Channels::Positioned(Position::FRONT_LEFT)
        } else {
            Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT)
        };
        let spec = AudioSpec::new(48_000, channels);
        let buf = AudioBuffer::new(spec, OpusDecoder::MAX_FRAME_SIZE_48K);
        Ok(Self {
            params: params.clone(),
            decoder,
            channels: ch_count,
            pcm_scratch: vec![0.0; OpusDecoder::MAX_FRAME_SIZE_48K * ch_count],
            buf,
        })
    }
}

impl AudioDecoder for OpusSymphoniaDecoder {
    fn reset(&mut self) {
        if let Ok(fresh) = OpusDecoder::new(48_000, self.channels) {
            self.decoder = fresh;
        }
        self.buf.clear();
    }

    fn codec_info(&self) -> &CodecInfo {
        &OPUS_SUPPORTED[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        self.buf.clear();
        let samples_per_ch = self
            .decoder
            .decode_float(packet.data, &mut self.pcm_scratch, false)
            .map_err(|_| symphonia::core::errors::Error::DecodeError("opus: decode failed"))?;
        if samples_per_ch == 0 {
            return Ok(self.buf.as_generic_audio_buffer_ref());
        }

        let trim_start = (packet.trim_start.get() as usize).min(samples_per_ch);
        let trim_end = (packet.trim_end.get() as usize).min(samples_per_ch - trim_start);
        let keep = samples_per_ch.saturating_sub(trim_start + trim_end);
        if keep == 0 {
            return Ok(self.buf.as_generic_audio_buffer_ref());
        }

        self.buf.render_uninit(Some(keep));
        for ch in 0..self.channels {
            let Some(plane) = self.buf.plane_mut(ch) else {
                return decode_error("opus: missing plane");
            };
            for (i, dst) in plane.iter_mut().enumerate().take(keep) {
                let frame = trim_start + i;
                *dst = self.pcm_scratch[frame * self.channels + ch];
            }
        }
        Ok(self.buf.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for OpusSymphoniaDecoder {
    fn try_registry_new(
        params: &AudioCodecParameters,
        opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>>
    where
        Self: Sized,
    {
        Ok(Box::new(OpusSymphoniaDecoder::try_new(params, opts)?))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        OPUS_SUPPORTED
    }
}
