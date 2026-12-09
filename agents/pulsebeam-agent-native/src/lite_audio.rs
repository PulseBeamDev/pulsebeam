//! Standalone stock Opus products for an admitted Lite audio format.

use crate::{AudioInput, Error, FrameMetadata, InputFrame, OpusFrame, OutputFrame};
use pulsebeam_webrtc_sys as rtc;

const OPUS_RTP_RATE_HZ: u32 = 48_000;
const MIN_APM_RATE_HZ: u32 = 8_000;
const SAMPLES_PER_BLOCK: usize = 480;
const MAX_OPUS_BLOCK: usize = 2 * SAMPLES_PER_BLOCK;
const NORMALIZED_BLOCK: u16 = 80;
const I16_SCALE: f32 = 32_768.0;

pub(crate) struct OpusInputCodec(InputCodec);

enum InputCodec {
    Pcm {
        encoder: rtc::AudioEncoder,
        conversion: Box<PcmConversion>,
    },
    Encoded {
        channels: u8,
        inspector: rtc::AudioDecoder,
    },
}

impl OpusInputCodec {
    /// `format` is the stock factory's codec descriptor, not an SDP exchange.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "entry point for the Lite actor cutover")
    )]
    pub(crate) fn new(
        environment: &rtc::Environment,
        format: &rtc::SdpAudioFormat,
        payload_type: u8,
        input: AudioInput,
    ) -> Result<Self, Error> {
        check_format(format)?;
        let codec = match input {
            AudioInput::Pcm => {
                let encoder = rtc::AudioEncoderFactory::builtin()
                    .map_err(native)?
                    .create(
                        environment,
                        format,
                        &rtc::AudioEncoderOptions {
                            payload_type: i32::from(payload_type),
                            codec_pair_id: None,
                        },
                    )
                    .map_err(native)?
                    .ok_or_else(|| invalid("unsupported Opus encoder format"))?;
                if encoder.sample_rate_hz() != 48_000
                    || encoder.rtp_timestamp_rate_hz() != 48_000
                    || !matches!(encoder.channels(), 1 | 2)
                {
                    return Err(native("unexpected stock Opus encoder layout"));
                }
                InputCodec::Pcm {
                    encoder,
                    conversion: Box::new(PcmConversion::new(environment)?),
                }
            }
            AudioInput::EncodedOpus { channels } => {
                if !matches!(channels, 1 | 2) {
                    return Err(invalid("encoded Opus requires one or two channels"));
                }
                InputCodec::Encoded {
                    channels,
                    inspector: stock_decoder(environment, format)?,
                }
            }
        };
        Ok(Self(codec))
    }

    /// For PCM, supply the first sample's 48 kHz RTP timestamp for each 10 ms
    /// block. The codec may buffer a block; its output names the packet's
    /// sampling instant, not the block that caused the packet to be emitted.
    /// Encoded input keeps its own timestamp and bytes. Packet budgeting and
    /// timeline continuity are the caller's responsibility in either mode.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "entry point for the Lite actor cutover")
    )]
    pub(crate) fn encode(
        &mut self,
        frame: InputFrame,
        pcm_sampling_timestamp: u32,
    ) -> Result<Option<OpusFrame>, Error> {
        match (&mut self.0, frame) {
            (
                InputCodec::Pcm {
                    encoder,
                    conversion,
                },
                InputFrame::Pcm { frame },
            ) => {
                let pcm = rtc::AudioPcmFrame::i16_interleaved(
                    frame.sample_rate_hz,
                    u8::try_from(frame.channels).map_err(invalid)?,
                    frame.timestamp_us,
                    frame.samples,
                )
                .map_err(invalid)?;
                let samples = conversion.convert(&pcm, encoder.channels())?;
                encode_pcm(encoder, samples, pcm_sampling_timestamp)
            }
            (
                InputCodec::Encoded {
                    channels,
                    inspector,
                },
                InputFrame::Opus { frame },
            ) => {
                let Some(toc) = frame.payload.first() else {
                    return Err(invalid("empty Opus packet"));
                };
                if (toc & 4 != 0) != (*channels == 2) {
                    return Err(invalid("Opus packet does not match the declared channels"));
                }
                if !matches!(
                    frame.samples_per_channel,
                    480 | 960 | 1440 | 1920 | 2400 | 2880
                ) {
                    return Err(invalid("invalid Opus packet duration"));
                }
                if let Some(level) = frame.audio_level {
                    rtc::OpusAudioLevel::new(level, frame.voice_activity).map_err(invalid)?;
                }
                // A TOC-derived duration alone does not validate Opus framing.
                // Use the stock decoder on a private copy and forward the original.
                decode_primary(
                    inspector,
                    frame.timestamp,
                    frame.payload.clone(),
                    Some(frame.samples_per_channel),
                )?;
                Ok(Some(frame))
            }
            _ => Err(invalid("input does not match the configured Opus codec")),
        }
    }
}

struct PcmConversion {
    apm: rtc::AudioProcessingModule,
    input: [f32; MAX_OPUS_BLOCK],
    output: [f32; MAX_OPUS_BLOCK],
    interleaved: [i16; MAX_OPUS_BLOCK],
    low_rate_tail: Option<((u32, u8), [f32; 2])>,
}

impl PcmConversion {
    fn new(environment: &rtc::Environment) -> Result<Self, Error> {
        let mut config = rtc::AudioProcessorConfig::default();
        config.pipeline.multi_channel_capture = true;
        config.pipeline.capture_downmix_method = rtc::ApmDownmixMethod::AverageChannels;
        config.pre_amplifier.enabled = false;
        config.capture_level_adjustment.enabled = false;
        config.high_pass_filter.enabled = false;
        config.echo_canceller.enabled = false;
        config.noise_suppression.enabled = false;
        config.transient_suppression.enabled = false;
        config.gain_controller1.enabled = false;
        config.gain_controller2.enabled = false;
        Ok(Self {
            apm: rtc::AudioProcessingModule::builtin_with_config(environment, &config)
                .map_err(native)?,
            input: [0.0; MAX_OPUS_BLOCK],
            output: [0.0; MAX_OPUS_BLOCK],
            interleaved: [0; MAX_OPUS_BLOCK],
            low_rate_tail: None,
        })
    }

    fn convert(&mut self, pcm: &rtc::AudioPcmFrame, channels: usize) -> Result<&[i16], Error> {
        let low_rate = pcm.sample_rate_hz < MIN_APM_RATE_HZ;
        let source_channels = usize::from(pcm.channels);
        let format = (pcm.sample_rate_hz, pcm.channels);
        let prior = self.low_rate_tail.filter(|(last, _)| *last == format);
        let mut tail = [0.0; 2];
        // Legacy audio coding drops surplus channels for 4/6/8-channel sources
        // and averages a stereo source for a mono encoder. Only the latter mix
        // needs APM. APM cannot upmix, so duplicate mono on interleave instead.
        let input_channels = if source_channels > 2 {
            channels
        } else {
            source_channels
        };
        let output_channels = input_channels.min(channels);
        let input_format = rtc::AudioProcessingStream {
            sample_rate_hz: pcm.sample_rate_hz.max(MIN_APM_RATE_HZ).cast_signed(),
            channels: input_channels,
        };
        let output_format = rtc::AudioProcessingStream {
            sample_rate_hz: OPUS_RTP_RATE_HZ.cast_signed(),
            channels: output_channels,
        };
        let dimensions = || native("invalid stock PCM conversion dimensions");
        let input = self
            .input
            .get_mut(..input_format.sample_count().map_err(native)?)
            .ok_or_else(dimensions)?;
        let frames = if low_rate {
            usize::from(NORMALIZED_BLOCK)
        } else {
            pcm.samples_per_channel as usize
        };
        for (channel, (plane, tail)) in input.chunks_exact_mut(frames).zip(&mut tail).enumerate() {
            let source = pcm
                .samples
                .chunks_exact(source_channels)
                .filter_map(|frame| {
                    frame
                        .get(channel)
                        .map(|&sample| f32::from(sample) / I16_SCALE)
                });
            if low_rate {
                *tail = normalize_low_rate(
                    source,
                    u16::try_from(pcm.samples_per_channel).map_err(native)?,
                    prior.and_then(|(_, samples)| samples.get(channel).copied()),
                    plane,
                );
            } else {
                for (sample, source) in plane.iter_mut().zip(source) {
                    *sample = source;
                }
            }
        }
        self.low_rate_tail = low_rate.then_some((format, tail));
        let output = self
            .output
            .get_mut(..output_format.sample_count().map_err(native)?)
            .ok_or_else(dimensions)?;
        // The interleaved i16 binding uses one StreamConfig for input and output.
        // Only the planar API accepts distinct layouts/rates.
        let status = self
            .apm
            .process_planar(input_format, input, output_format, output)
            .map_err(native)?;
        if status != rtc::AudioProcessingStatus::OK {
            return Err(native(format!("stock PCM conversion failed: {}", status.0)));
        }

        let interleaved = self
            .interleaved
            .get_mut(..channels.saturating_mul(SAMPLES_PER_BLOCK))
            .ok_or_else(dimensions)?;
        let (left, right) = match output.as_chunks::<SAMPLES_PER_BLOCK>() {
            ([mono], []) => (mono, mono),
            ([left, right], []) => (left, right),
            _ => return Err(dimensions()),
        };
        for (frame, (left, right)) in interleaved
            .chunks_exact_mut(channels)
            .zip(left.iter().zip(right))
        {
            for (sample, &value) in frame.iter_mut().zip([left, right]) {
                *sample = pcm_i16(value);
            }
        }
        Ok(interleaved)
    }
}

// The public shape is floor(rate / 100) samples per 10 ms, even when rate
// is not divisible by 100. Interpolate that block into exactly 80 samples
// before calling stock APM. The previous endpoint avoids a block-edge step
// without lookahead; a new source shape starts at its first sample instead.
#[expect(
    clippy::arithmetic_side_effects,
    reason = "phase and input length are both less than 80 before the addition"
)]
fn normalize_low_rate(
    mut input: impl Iterator<Item = f32>,
    frames: u16,
    prior: Option<f32>,
    output: &mut [f32],
) -> f32 {
    let mut right = input.next().unwrap_or_default();
    let mut left = prior.unwrap_or(right);
    let mut phase = 0;
    for sample in output {
        phase += frames;
        if phase >= NORMALIZED_BLOCK {
            phase -= NORMALIZED_BLOCK;
            left = right;
            right = input.next().unwrap_or(left);
        }
        let fraction = f32::from(phase) / f32::from(NORMALIZED_BLOCK);
        *sample = left + (right - left) * fraction;
    }
    left
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "round to the nearest PCM sample and saturate resampler overshoot"
)]
fn pcm_i16(sample: f32) -> i16 {
    (sample * I16_SCALE).round() as i16
}

fn encode_pcm(
    encoder: &rtc::AudioEncoder,
    samples: &[i16],
    timestamp: u32,
) -> Result<Option<OpusFrame>, Error> {
    let samples_per_channel = encoder
        .frames_in_next_packet()
        .checked_mul(SAMPLES_PER_BLOCK)
        .and_then(|samples| u32::try_from(samples).ok())
        .filter(|&samples| samples != 0)
        .ok_or_else(|| native("invalid stock Opus encoder packet duration"))?;
    let encoded = encoder.encode(timestamp, samples).map_err(native)?;
    Ok((!encoded.bytes.is_empty()).then_some(OpusFrame {
        timestamp: encoded.info.primary.encoded_timestamp,
        payload: encoded.bytes,
        samples_per_channel,
        audio_level: None,
        voice_activity: false,
    }))
}

pub(crate) struct OpusDecoder(rtc::AudioDecoder);

impl OpusDecoder {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "entry point for the Lite actor cutover")
    )]
    pub(crate) fn new(
        environment: &rtc::Environment,
        format: &rtc::SdpAudioFormat,
    ) -> Result<Self, Error> {
        check_format(format)?;
        stock_decoder(environment, format).map(Self)
    }

    /// Decode the primary data from one released Opus packet. Repair and
    /// ordering belong outside the codec; do not decode an alternate FEC frame.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "entry point for the Lite actor cutover")
    )]
    pub(crate) fn decode(
        &mut self,
        timestamp: u32,
        payload: Vec<u8>,
    ) -> Result<(OutputFrame, FrameMetadata), Error> {
        let decoded = decode_primary(&self.0, timestamp, payload, None)?;
        Ok((
            OutputFrame::Pcm {
                sample_rate_hz: OPUS_RTP_RATE_HZ,
                channels: decoded.channels,
                samples: decoded.samples,
            },
            FrameMetadata {
                rtp_timestamp: Some(timestamp),
                samples_per_channel: Some(decoded.samples_per_channel),
                ..FrameMetadata::default()
            },
        ))
    }
}

struct DecodedOpus {
    channels: u8,
    samples_per_channel: u32,
    samples: Vec<i16>,
}

fn decode_primary(
    decoder: &rtc::AudioDecoder,
    timestamp: u32,
    payload: Vec<u8>,
    expected_duration: Option<u32>,
) -> Result<DecodedOpus, Error> {
    if payload.is_empty() {
        return Err(invalid("empty Opus packet"));
    }
    let primary = decoder
        .parse_payload(payload, timestamp)
        .map_err(native)?
        .into_iter()
        .find(|item| item.priority == 0 && item.timestamp == timestamp)
        .and_then(|item| item.frame)
        .ok_or_else(|| invalid("missing primary Opus frame"))?;
    let duration = primary.duration();
    if !(120..=5760).contains(&duration)
        || expected_duration.is_some_and(|expected| expected as usize != duration)
    {
        return Err(invalid("invalid Opus packet duration"));
    }
    let channels = match primary.channels() {
        1 => 1,
        2 => 2,
        _ => return Err(native("unexpected stock Opus decoder layout")),
    };
    let decoded = primary
        .decode()
        .map_err(native)?
        .ok_or_else(|| invalid("could not decode Opus frame"))?;
    if duration.checked_mul(usize::from(channels)) != Some(decoded.samples.len()) {
        return Err(native("invalid decoded Opus sample count"));
    }
    Ok(DecodedOpus {
        channels,
        samples_per_channel: u32::try_from(duration).map_err(native)?,
        samples: decoded.samples,
    })
}

fn check_format(format: &rtc::SdpAudioFormat) -> Result<(), Error> {
    if !format.name.eq_ignore_ascii_case(b"opus")
        || format.clockrate_hz != 48_000
        || format.num_channels != 2
    {
        return Err(invalid("expected the Opus/48000/2 RTP format"));
    }
    Ok(())
}

fn stock_decoder(
    environment: &rtc::Environment,
    format: &rtc::SdpAudioFormat,
) -> Result<rtc::AudioDecoder, Error> {
    let decoder = rtc::AudioDecoderFactory::builtin()
        .map_err(native)?
        .create(environment, format)
        .map_err(native)?
        .ok_or_else(|| invalid("unsupported Opus decoder format"))?;
    if decoder.sample_rate_hz() != 48_000 || !matches!(decoder.channels(), 1 | 2) {
        return Err(native("unexpected stock Opus decoder layout"));
    }
    Ok(decoder)
}

fn invalid(error: impl ToString) -> Error {
    Error::InvalidInput(error.to_string())
}

fn native(error: impl ToString) -> Error {
    Error::Rtc(error.to_string())
}

#[cfg(test)]
mod tests;
