use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TRAILING_SILENCE_SCAN_WINDOW: Duration = Duration::from_secs(8);
const TRAILING_SILENCE_WINDOW: Duration = Duration::from_millis(20);
const MIN_TRAILING_SILENCE: Duration = Duration::from_millis(500);
const TRAILING_SILENCE_RETAINED_TAIL: Duration = Duration::from_millis(150);
const TRAILING_SILENCE_THRESHOLD_DBFS: f64 = -60.0;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::{Channels, GenericAudioBufferRef};
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_PCM_F32BE, CODEC_ID_PCM_F32BE_PLANAR,
    CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F32LE_PLANAR, CODEC_ID_PCM_F64BE, CODEC_ID_PCM_F64BE_PLANAR,
    CODEC_ID_PCM_F64LE, CODEC_ID_PCM_F64LE_PLANAR, CODEC_ID_PCM_S8, CODEC_ID_PCM_S8_PLANAR,
    CODEC_ID_PCM_S16BE, CODEC_ID_PCM_S16BE_PLANAR, CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S16LE_PLANAR,
    CODEC_ID_PCM_S24BE, CODEC_ID_PCM_S24BE_PLANAR, CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S24LE_PLANAR,
    CODEC_ID_PCM_S32BE, CODEC_ID_PCM_S32BE_PLANAR, CODEC_ID_PCM_S32LE, CODEC_ID_PCM_S32LE_PLANAR,
    CODEC_ID_PCM_U8, CODEC_ID_PCM_U8_PLANAR, CODEC_ID_PCM_U16BE, CODEC_ID_PCM_U16BE_PLANAR,
    CODEC_ID_PCM_U16LE, CODEC_ID_PCM_U16LE_PLANAR, CODEC_ID_PCM_U24BE, CODEC_ID_PCM_U24BE_PLANAR,
    CODEC_ID_PCM_U24LE, CODEC_ID_PCM_U24LE_PLANAR, CODEC_ID_PCM_U32BE, CODEC_ID_PCM_U32BE_PLANAR,
    CODEC_ID_PCM_U32LE, CODEC_ID_PCM_U32LE_PLANAR,
};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};
use symphonia_opus::OpusDecoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmSampleFormat {
    U8,
    U16,
    U24,
    U32,
    S8,
    S16,
    S24,
    S32,
    F32,
    F64,
}

impl PcmSampleFormat {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::U16 | Self::S16 => 2,
            Self::U24 | Self::S24 => 3,
            Self::U32 | Self::S32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    pub const fn bits_per_sample(self) -> u32 {
        match self {
            Self::U8 | Self::S8 => 8,
            Self::U16 | Self::S16 => 16,
            Self::U24 | Self::S24 => 24,
            Self::U32 | Self::S32 | Self::F32 => 32,
            Self::F64 => 64,
        }
    }

    pub const fn is_unsigned(self) -> bool {
        matches!(self, Self::U8 | Self::U16 | Self::U24 | Self::U32)
    }

    pub const fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmChannelPosition {
    Mono,
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    RearLeft,
    RearRight,
    FrontLeftCenter,
    FrontRightCenter,
    RearCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopRearLeft,
    TopRearCenter,
    TopRearRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmSpec {
    pub sample_rate: u32,
    pub channels: usize,
    pub channel_mask: Option<u64>,
    pub sample_format: PcmSampleFormat,
    pub source_codec_is_lossless: bool,
}

impl PcmSpec {
    pub fn channel_positions(self) -> Option<Vec<PcmChannelPosition>> {
        if self.channels == 0 {
            return None;
        }

        let Some(channel_mask) = self.channel_mask else {
            return match self.channels {
                1 => Some(vec![PcmChannelPosition::Mono]),
                2 => Some(vec![
                    PcmChannelPosition::FrontLeft,
                    PcmChannelPosition::FrontRight,
                ]),
                _ => None,
            };
        };

        let mapping = [
            (1_u64 << 0, PcmChannelPosition::FrontLeft),
            (1_u64 << 1, PcmChannelPosition::FrontRight),
            (1_u64 << 2, PcmChannelPosition::FrontCenter),
            (1_u64 << 3, PcmChannelPosition::Lfe),
            (1_u64 << 4, PcmChannelPosition::RearLeft),
            (1_u64 << 5, PcmChannelPosition::RearRight),
            (1_u64 << 6, PcmChannelPosition::FrontLeftCenter),
            (1_u64 << 7, PcmChannelPosition::FrontRightCenter),
            (1_u64 << 8, PcmChannelPosition::RearCenter),
            (1_u64 << 9, PcmChannelPosition::SideLeft),
            (1_u64 << 10, PcmChannelPosition::SideRight),
            (1_u64 << 11, PcmChannelPosition::TopCenter),
            (1_u64 << 12, PcmChannelPosition::TopFrontLeft),
            (1_u64 << 13, PcmChannelPosition::TopFrontCenter),
            (1_u64 << 14, PcmChannelPosition::TopFrontRight),
            (1_u64 << 15, PcmChannelPosition::TopRearLeft),
            (1_u64 << 16, PcmChannelPosition::TopRearCenter),
            (1_u64 << 17, PcmChannelPosition::TopRearRight),
        ];

        let mut positions = Vec::with_capacity(self.channels);
        let mut remaining_mask = channel_mask;
        for (bit, position) in mapping {
            if channel_mask & bit != 0 {
                positions.push(position);
                remaining_mask &= !bit;
            }
        }

        (remaining_mask == 0 && positions.len() == self.channels).then_some(positions)
    }
}

#[derive(Debug)]
pub struct PcmBlock {
    pub(crate) spec: PcmSpec,
    pub(crate) samples: Vec<f32>,
    pub(crate) raw_samples: Vec<u8>,
}

impl PcmBlock {
    pub fn spec(&self) -> PcmSpec {
        self.spec
    }

    pub fn frames(&self) -> usize {
        self.samples.len() / self.spec.channels
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    pub fn raw_samples(&self) -> &[u8] {
        &self.raw_samples
    }
}

struct TrailingSilenceAnalyzer {
    channels: usize,
    sample_rate: u32,
    frames_per_window: usize,
    window_frames: usize,
    window_energy: f64,
    window_start: Option<Duration>,
    last_audible_end: Option<Duration>,
    rms_threshold: f64,
}

impl TrailingSilenceAnalyzer {
    fn new(rms_threshold: f64) -> Self {
        Self {
            channels: 0,
            sample_rate: 0,
            frames_per_window: 0,
            window_frames: 0,
            window_energy: 0.0,
            window_start: None,
            last_audible_end: None,
            rms_threshold,
        }
    }

    fn push_block(&mut self, block: &PcmBlock, block_start: Duration) {
        let spec = block.spec();
        if spec.channels != self.channels || spec.sample_rate != self.sample_rate {
            self.finish_window();
            self.channels = spec.channels;
            self.sample_rate = spec.sample_rate;
            let frames_per_window =
                f64::from(self.sample_rate) * TRAILING_SILENCE_WINDOW.as_secs_f64();
            self.frames_per_window = (frames_per_window.ceil() as usize).max(1);
        }

        for (frame_index, frame) in block.samples().chunks_exact(self.channels).enumerate() {
            if self.window_frames == 0 {
                self.window_start = Some(
                    block_start
                        + Duration::from_secs_f64(frame_index as f64 / f64::from(self.sample_rate)),
                );
            }

            self.window_energy += frame
                .iter()
                .map(|sample| {
                    let sample = if sample.is_finite() {
                        f64::from(*sample)
                    } else {
                        0.0
                    };
                    sample * sample
                })
                .sum::<f64>();
            self.window_frames += 1;

            if self.window_frames == self.frames_per_window {
                self.finish_window();
            }
        }
    }

    fn finish_window(&mut self) {
        if self.window_frames == 0 {
            return;
        }

        let sample_count = self.window_frames.saturating_mul(self.channels);
        let rms = (self.window_energy / sample_count as f64).sqrt();
        if rms >= self.rms_threshold
            && let Some(start) = self.window_start
        {
            self.last_audible_end = Some(
                start
                    + Duration::from_secs_f64(
                        self.window_frames as f64 / f64::from(self.sample_rate),
                    ),
            );
        }

        self.window_frames = 0;
        self.window_energy = 0.0;
        self.window_start = None;
    }

    fn finish(mut self) -> Option<Duration> {
        self.finish_window();
        self.last_audible_end
    }
}

pub struct TrackDecoder {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    duration: Option<Duration>,
    end_position: Option<Duration>,
    position: Duration,
    frames_to_skip: u64,
}

struct DecoderParts {
    track_id: u32,
    decoder: Box<dyn AudioDecoder>,
    time_base: Option<TimeBase>,
    duration: Option<Duration>,
}

fn alac_bits_per_sample(extra_data: &[u8]) -> Option<u32> {
    let mut data = extra_data;

    while data.len() >= 12 && (&data[4..8] == b"frma" || &data[4..8] == b"alac") {
        data = &data[12..];
    }

    let bits_per_sample = u32::from(*data.get(5)?);
    (1..=32)
        .contains(&bits_per_sample)
        .then_some(bits_per_sample)
}

fn pack_left_justified_s32(
    raw_samples: &[u8],
    source_bits_per_sample: u32,
) -> Result<(PcmSampleFormat, Vec<u8>)> {
    if !(1..=32).contains(&source_bits_per_sample) {
        bail!("Unsupported lossless PCM bit depth: {source_bits_per_sample}");
    }
    if !raw_samples.len().is_multiple_of(std::mem::size_of::<i32>()) {
        bail!("Decoded S32 PCM byte count is not aligned to 32-bit samples");
    }

    let (target_bits, target_format) = match source_bits_per_sample {
        1..=8 => (8, PcmSampleFormat::S8),
        9..=16 => (16, PcmSampleFormat::S16),
        17..=24 => (24, PcmSampleFormat::S24),
        25..=32 => (32, PcmSampleFormat::S32),
        _ => unreachable!(),
    };
    let target_bytes = target_format.bytes_per_sample();
    let padding_bits = 32 - source_bits_per_sample;
    let padding_mask = if padding_bits == 0 {
        0
    } else {
        (1_u32 << padding_bits) - 1
    };
    let output_shift = target_bits - source_bits_per_sample;
    let mut packed =
        Vec::with_capacity(raw_samples.len() / std::mem::size_of::<i32>() * target_bytes);

    for chunk in raw_samples.as_chunks::<4>().0 {
        let decoded = i32::from_ne_bytes(*chunk);
        if (decoded as u32) & padding_mask != 0 {
            bail!("Decoded lossless S32 sample has non-zero padding bits");
        }
        let sample = (decoded >> padding_bits) << output_shift;
        let bytes = sample.to_ne_bytes();
        let start = if cfg!(target_endian = "little") {
            0
        } else {
            bytes.len() - target_bytes
        };
        packed.extend_from_slice(&bytes[start..start + target_bytes]);
    }

    Ok((target_format, packed))
}

impl TrackDecoder {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let source = File::open(&path)
            .with_context(|| format!("Failed to open audio file {}", path.display()))?;
        let stream = MediaSourceStream::new(Box::new(source), Default::default());

        let mut hint = Hint::new();
        if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
            hint.with_extension(extension);
        }

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .with_context(|| format!("Failed to identify audio format for {}", path.display()))?;

        let parts = Self::create_decoder(&*format)
            .with_context(|| format!("Failed to initialize decoder for {}", path.display()))?;

        Ok(Self {
            path,
            format,
            decoder: parts.decoder,
            track_id: parts.track_id,
            time_base: parts.time_base,
            duration: parts.duration,
            end_position: None,
            position: Duration::ZERO,
            frames_to_skip: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn duration(&self) -> Option<Duration> {
        self.end_position.or(self.duration)
    }

    pub(super) fn set_end_position(&mut self, end_position: Option<Duration>) {
        self.end_position =
            end_position.filter(|end| self.duration.is_some_and(|duration| *end < duration));
    }

    pub fn position(&self) -> Duration {
        self.position
    }

    pub fn seek(&mut self, target: Duration) -> Result<Duration> {
        let target = self
            .duration()
            .map_or(target, |duration| target.min(duration));
        let seek_time = Time::try_new(
            i64::try_from(target.as_secs()).unwrap_or(i64::MAX),
            target.subsec_nanos(),
        )
        .unwrap_or(Time::MAX);
        let seeked = self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: seek_time,
                track_id: Some(self.track_id),
            },
        )?;

        self.decoder.reset();

        let actual = self
            .time_base
            .and_then(|time_base| time_base.calc_time(seeked.actual_ts))
            .map_or(target, |time| {
                Duration::from_secs_f64(time.as_secs_f64().max(0.0))
            });

        let delta = target.saturating_sub(actual);
        let sample_rate = self.decoder.codec_params().sample_rate.unwrap_or(0);
        self.frames_to_skip = (delta.as_secs_f64() * f64::from(sample_rate)).ceil() as u64;
        self.position = target;

        Ok(target)
    }

    pub(super) fn trailing_silence_end(path: impl AsRef<Path>) -> Result<Option<Duration>> {
        let path = path.as_ref();
        let mut decoder = Self::open(path)?;
        let Some(duration) = decoder.duration() else {
            return Ok(None);
        };

        let rms_threshold = 10.0_f64.powf(TRAILING_SILENCE_THRESHOLD_DBFS / 20.0);
        let mut scan_window = TRAILING_SILENCE_SCAN_WINDOW.min(duration);

        loop {
            let scan_start = duration.saturating_sub(scan_window);
            if scan_start > Duration::ZERO {
                decoder.seek(scan_start)?;
            }

            let mut analyzer = TrailingSilenceAnalyzer::new(rms_threshold);
            loop {
                let block_start = decoder.position();
                let Some(block) = decoder.next_block()? else {
                    break;
                };
                analyzer.push_block(&block, block_start);
            }

            if let Some(last_audible_end) = analyzer.finish() {
                if duration.saturating_sub(last_audible_end) >= MIN_TRAILING_SILENCE {
                    return Ok(Some(
                        last_audible_end
                            .saturating_add(TRAILING_SILENCE_RETAINED_TAIL)
                            .min(duration),
                    ));
                }
                return Ok(None);
            }

            if scan_start.is_zero() {
                return Ok(None);
            }

            scan_window = duration;
            decoder = Self::open(path)?;
        }
    }

    pub fn next_block(&mut self) -> Result<Option<PcmBlock>> {
        if self.end_position.is_some_and(|end| self.position >= end) {
            return Ok(None);
        }

        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(None),
                Err(SymphoniaError::ResetRequired) => {
                    self.rebuild_decoder()?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };

            if packet.track_id != self.track_id {
                continue;
            }

            let (codec, source_bits_per_sample) = {
                let params = self.decoder.codec_params();
                let codec = params.codec;
                let source_bits_per_sample = params
                    .bits_per_coded_sample
                    .or(params.bits_per_sample)
                    .or_else(|| {
                        if codec == CODEC_ID_ALAC {
                            params.extra_data.as_deref().and_then(alac_bits_per_sample)
                        } else {
                            None
                        }
                    });
                (codec, source_bits_per_sample)
            };
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::DecodeError(_) | SymphoniaError::IoError(_)) => continue,
                Err(SymphoniaError::ResetRequired) => {
                    self.rebuild_decoder()?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };

            let channels = decoded.spec().channels().count();
            let channel_mask = match decoded.spec().channels() {
                Channels::Positioned(positions) => Some(positions.bits()),
                _ => None,
            };
            let sample_rate = decoded.spec().rate();
            let decoded_sample_format = match &decoded {
                GenericAudioBufferRef::U8(_) => PcmSampleFormat::U8,
                GenericAudioBufferRef::U16(_) => PcmSampleFormat::U16,
                GenericAudioBufferRef::U24(_) => PcmSampleFormat::U24,
                GenericAudioBufferRef::U32(_) => PcmSampleFormat::U32,
                GenericAudioBufferRef::S8(_) => PcmSampleFormat::S8,
                GenericAudioBufferRef::S16(_) => PcmSampleFormat::S16,
                GenericAudioBufferRef::S24(_) => PcmSampleFormat::S24,
                GenericAudioBufferRef::S32(_) => PcmSampleFormat::S32,
                GenericAudioBufferRef::F32(_) => PcmSampleFormat::F32,
                GenericAudioBufferRef::F64(_) => PcmSampleFormat::F64,
            };
            if channels == 0 || sample_rate == 0 {
                bail!("Decoder returned an invalid audio specification");
            }

            let decoded_frames = decoded.frames();
            let mut samples = Vec::with_capacity(decoded.samples_interleaved());
            decoded.copy_to_vec_interleaved(&mut samples);

            let source_codec_is_lossless = matches!(
                codec,
                CODEC_ID_ALAC
                    | CODEC_ID_FLAC
                    | CODEC_ID_PCM_F32BE
                    | CODEC_ID_PCM_F32BE_PLANAR
                    | CODEC_ID_PCM_F32LE
                    | CODEC_ID_PCM_F32LE_PLANAR
                    | CODEC_ID_PCM_F64BE
                    | CODEC_ID_PCM_F64BE_PLANAR
                    | CODEC_ID_PCM_F64LE
                    | CODEC_ID_PCM_F64LE_PLANAR
                    | CODEC_ID_PCM_S16BE
                    | CODEC_ID_PCM_S16BE_PLANAR
                    | CODEC_ID_PCM_S16LE
                    | CODEC_ID_PCM_S16LE_PLANAR
                    | CODEC_ID_PCM_S24BE
                    | CODEC_ID_PCM_S24BE_PLANAR
                    | CODEC_ID_PCM_S24LE
                    | CODEC_ID_PCM_S24LE_PLANAR
                    | CODEC_ID_PCM_S32BE
                    | CODEC_ID_PCM_S32BE_PLANAR
                    | CODEC_ID_PCM_S32LE
                    | CODEC_ID_PCM_S32LE_PLANAR
                    | CODEC_ID_PCM_S8
                    | CODEC_ID_PCM_S8_PLANAR
                    | CODEC_ID_PCM_U16BE
                    | CODEC_ID_PCM_U16BE_PLANAR
                    | CODEC_ID_PCM_U16LE
                    | CODEC_ID_PCM_U16LE_PLANAR
                    | CODEC_ID_PCM_U24BE
                    | CODEC_ID_PCM_U24BE_PLANAR
                    | CODEC_ID_PCM_U24LE
                    | CODEC_ID_PCM_U24LE_PLANAR
                    | CODEC_ID_PCM_U32BE
                    | CODEC_ID_PCM_U32BE_PLANAR
                    | CODEC_ID_PCM_U32LE
                    | CODEC_ID_PCM_U32LE_PLANAR
                    | CODEC_ID_PCM_U8
                    | CODEC_ID_PCM_U8_PLANAR
            );
            let mut raw_samples = Vec::with_capacity(decoded.byte_len());
            decoded.copy_bytes_to_vec_interleaved(&mut raw_samples);
            let expected_bytes = decoded.byte_len();
            if raw_samples.len() != expected_bytes {
                bail!(
                    "Decoded native PCM byte count does not match the expected sample count: expected {expected_bytes}, got {}",
                    raw_samples.len()
                );
            }

            let (sample_format, mut raw_samples) = if decoded_sample_format == PcmSampleFormat::S32
                && matches!(codec, CODEC_ID_FLAC | CODEC_ID_ALAC)
            {
                if let Some(source_bits_per_sample) = source_bits_per_sample {
                    pack_left_justified_s32(&raw_samples, source_bits_per_sample)?
                } else {
                    (decoded_sample_format, raw_samples)
                }
            } else {
                (decoded_sample_format, raw_samples)
            };
            let bytes_per_frame = raw_samples
                .len()
                .checked_div(decoded_frames)
                .unwrap_or_default();

            let skipped_frames = self.frames_to_skip.min(decoded_frames as u64) as usize;
            if skipped_frames > 0 {
                samples.drain(..skipped_frames * channels);
                raw_samples.drain(..skipped_frames * bytes_per_frame);
                self.frames_to_skip -= skipped_frames as u64;
            }

            let frames = samples.len() / channels;
            if let Some(end_position) = self.end_position {
                let remaining_frames = (end_position.saturating_sub(self.position).as_secs_f64()
                    * f64::from(sample_rate))
                .round() as usize;
                let frames = frames.min(remaining_frames);
                samples.truncate(frames * channels);
                raw_samples.truncate(frames * bytes_per_frame);
            }

            let frames = samples.len() / channels;
            if frames == 0 {
                if self.end_position.is_some_and(|end| self.position >= end) {
                    return Ok(None);
                }
                continue;
            }

            let block_duration = Duration::from_secs_f64(frames as f64 / f64::from(sample_rate));
            self.position = self.position.saturating_add(block_duration);

            return Ok(Some(PcmBlock {
                spec: PcmSpec {
                    sample_rate,
                    channels,
                    channel_mask,
                    sample_format,
                    source_codec_is_lossless,
                },
                samples,
                raw_samples,
            }));
        }
    }

    fn rebuild_decoder(&mut self) -> Result<()> {
        let parts =
            Self::create_decoder(&*self.format).context("Failed to rebuild the audio decoder")?;

        self.track_id = parts.track_id;
        self.decoder = parts.decoder;
        self.time_base = parts.time_base;
        self.duration = parts.duration;
        self.end_position = self
            .end_position
            .filter(|end| self.duration.is_some_and(|duration| *end < duration));
        self.frames_to_skip = 0;

        Ok(())
    }

    fn create_decoder(format: &dyn FormatReader) -> Result<DecoderParts> {
        let track = format
            .default_track(TrackType::Audio)
            .context("The media file does not contain a decodable audio track")?;
        let codec_parameters = track
            .codec_params
            .as_ref()
            .context("The audio track does not expose codec parameters")?;
        let audio_parameters = codec_parameters
            .audio()
            .context("The selected track is not an audio track")?
            .clone();

        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
        let decoder = codecs
            .make_audio_decoder(
                &audio_parameters,
                &AudioDecoderOptions::default().gapless(true),
            )
            .context("The audio codec is not supported by this Symphonia build")?;

        let duration = match (track.time_base, track.duration) {
            (Some(time_base), Some(duration)) => time_base
                .calc_duration(duration)
                .map(|time| Duration::from_secs_f64(time.as_secs_f64().max(0.0))),
            _ => None,
        };

        Ok(DecoderParts {
            track_id: track.id,
            decoder,
            time_base: track.time_base,
            duration,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::mem::size_of;
    use std::path::Path;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use tempfile::tempdir;

    use super::TrackDecoder;

    fn write_wave(path: &Path, format_code: u16, bits_per_sample: u16, data: &[u8]) -> Result<()> {
        let channels = 2_u16;
        let sample_rate = 44_100_u32;
        let bytes_per_sample = bits_per_sample / 8;
        let block_align = channels * bytes_per_sample;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_length = u32::try_from(data.len())?;
        let mut wave = Vec::with_capacity(44 + data.len());

        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36 + data_length).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16_u32.to_le_bytes());
        wave.extend_from_slice(&format_code.to_le_bytes());
        wave.extend_from_slice(&channels.to_le_bytes());
        wave.extend_from_slice(&sample_rate.to_le_bytes());
        wave.extend_from_slice(&byte_rate.to_le_bytes());
        wave.extend_from_slice(&block_align.to_le_bytes());
        wave.extend_from_slice(&bits_per_sample.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data_length.to_le_bytes());
        wave.extend_from_slice(data);

        fs::write(path, wave)?;
        Ok(())
    }

    fn write_test_wave(path: &Path) -> Result<()> {
        let samples: [i16; 8] = [0, 1200, -1200, 2400, -2400, 3600, -3600, 0];
        let mut data = Vec::with_capacity(samples.len() * size_of::<i16>());
        for sample in samples {
            data.extend_from_slice(&sample.to_le_bytes());
        }
        write_wave(path, 1, 16, &data)
    }

    fn write_wave_extensible(
        path: &Path,
        channels: u16,
        channel_mask: u32,
        bits_per_sample: u16,
        data: &[u8],
    ) -> Result<()> {
        let bytes_per_sample = bits_per_sample / 8;
        let block_align = channels * bytes_per_sample;
        let byte_rate = 44_100_u32 * u32::from(block_align);
        let data_length = u32::try_from(data.len())?;
        let mut wave = Vec::with_capacity(68 + data.len());

        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(60 + data_length).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&40_u32.to_le_bytes());
        wave.extend_from_slice(&0xfffe_u16.to_le_bytes());
        wave.extend_from_slice(&channels.to_le_bytes());
        wave.extend_from_slice(&44_100_u32.to_le_bytes());
        wave.extend_from_slice(&byte_rate.to_le_bytes());
        wave.extend_from_slice(&block_align.to_le_bytes());
        wave.extend_from_slice(&bits_per_sample.to_le_bytes());
        wave.extend_from_slice(&22_u16.to_le_bytes());
        wave.extend_from_slice(&bits_per_sample.to_le_bytes());
        wave.extend_from_slice(&channel_mask.to_le_bytes());
        wave.extend_from_slice(&[1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data_length.to_le_bytes());
        wave.extend_from_slice(data);

        fs::write(path, wave)?;
        Ok(())
    }

    fn decode_test_wave(path: &Path) -> Result<(super::PcmSpec, Vec<u8>)> {
        let mut decoder = TrackDecoder::open(path)?;
        let mut spec = None;
        let mut raw_samples = Vec::new();

        while let Some(block) = decoder.next_block()? {
            if let Some(previous) = spec {
                assert_eq!(previous, block.spec());
            } else {
                spec = Some(block.spec());
            }
            raw_samples.extend_from_slice(block.raw_samples());
        }

        Ok((
            spec.context("Test WAV did not contain decoded audio")?,
            raw_samples,
        ))
    }

    #[test]
    fn packs_left_justified_s32_samples_at_the_original_source_bit_depth() -> Result<()> {
        use super::{PcmSampleFormat, pack_left_justified_s32};

        let source_16 = [0_i32, 0x1234_0000, i32::MIN, 0x7fff_0000];
        let bytes_16: Vec<u8> = source_16
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        let (format_16, packed_16) = pack_left_justified_s32(&bytes_16, 16)?;
        let expected_16: Vec<u8> = [0_i16, 0x1234, i16::MIN, i16::MAX]
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        assert_eq!(format_16, PcmSampleFormat::S16);
        assert_eq!(packed_16, expected_16);

        let source_24 = [0_i32, 0x1234_5600, i32::MIN, 0x7fff_ff00];
        let bytes_24: Vec<u8> = source_24
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        let (format_24, packed_24) = pack_left_justified_s32(&bytes_24, 24)?;
        let expected_24: Vec<u8> = if cfg!(target_endian = "little") {
            [0_i32, 0x0012_3456, -0x80_0000, 0x7f_ffff]
                .iter()
                .flat_map(|sample| sample.to_le_bytes()[..3].to_vec())
                .collect()
        } else {
            [0_i32, 0x0012_3456, -0x80_0000, 0x7f_ffff]
                .iter()
                .flat_map(|sample| sample.to_be_bytes()[1..].to_vec())
                .collect()
        };
        assert_eq!(format_24, PcmSampleFormat::S24);
        assert_eq!(packed_24, expected_24);

        let source_20 = [0_i32, 0x1234_5000, -0x1234_5000];
        let bytes_20: Vec<u8> = source_20
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        let (format_20, packed_20) = pack_left_justified_s32(&bytes_20, 20)?;
        assert_eq!(format_20, PcmSampleFormat::S24);
        assert_eq!(packed_20.len(), source_20.len() * 3);

        Ok(())
    }

    #[test]
    fn rejects_left_justified_s32_samples_with_non_zero_padding() {
        use super::pack_left_justified_s32;

        let invalid_16 = 0x1234_5678_i32.to_ne_bytes();
        assert!(pack_left_justified_s32(&invalid_16, 16).is_err());
    }

    #[test]
    fn reads_alac_bit_depth_from_magic_cookie() {
        use super::alac_bits_per_sample;

        let mut cookie = [0_u8; 24];
        cookie[5] = 24;
        assert_eq!(alac_bits_per_sample(&cookie), Some(24));

        let mut atom_cookie = [0_u8; 36];
        atom_cookie[4..8].copy_from_slice(b"alac");
        atom_cookie[17] = 16;
        assert_eq!(alac_bits_per_sample(&atom_cookie), Some(16));
    }

    #[test]
    fn sample_formats_report_their_native_packed_widths() {
        use super::PcmSampleFormat;

        assert_eq!(PcmSampleFormat::U8.bytes_per_sample(), 1);
        assert_eq!(PcmSampleFormat::S16.bytes_per_sample(), 2);
        assert_eq!(PcmSampleFormat::S24.bytes_per_sample(), 3);
        assert_eq!(PcmSampleFormat::S32.bytes_per_sample(), 4);
        assert_eq!(PcmSampleFormat::F64.bytes_per_sample(), 8);
    }

    #[test]
    fn preserves_packed_s24_pcm_samples() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("s24.wav");
        let samples = [
            0_i32,
            0x0040_0000,
            -0x0040_0000,
            0x007f_ffff,
            -0x0080_0000,
            1,
            -1,
            0,
        ];
        let mut input = Vec::with_capacity(samples.len() * 3);
        let mut expected = Vec::with_capacity(samples.len() * 3);
        for sample in samples {
            let little = sample.to_le_bytes();
            input.extend_from_slice(&little[..3]);
            if cfg!(target_endian = "little") {
                expected.extend_from_slice(&little[..3]);
            } else {
                expected.extend_from_slice(&sample.to_be_bytes()[1..]);
            }
        }
        write_wave(&path, 1, 24, &input)?;

        let (spec, actual) = decode_test_wave(&path)?;
        assert_eq!(spec.sample_format, super::PcmSampleFormat::S24);
        assert!(spec.source_codec_is_lossless);
        assert_eq!(actual, expected);

        Ok(())
    }

    #[test]
    fn preserves_native_s32_pcm_samples() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("s32.wav");
        let samples = [0_i32, i32::MAX, i32::MIN, 0x1234_5678, -1, 1, 0, 42];
        let mut input = Vec::with_capacity(samples.len() * 4);
        for sample in samples {
            input.extend_from_slice(&sample.to_le_bytes());
        }
        write_wave(&path, 1, 32, &input)?;

        let (spec, actual) = decode_test_wave(&path)?;
        assert_eq!(spec.sample_format, super::PcmSampleFormat::S32);
        assert!(spec.source_codec_is_lossless);
        let expected: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        assert_eq!(actual, expected);

        Ok(())
    }

    #[test]
    fn preserves_float32_pcm_samples() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("f32.wav");
        let samples = [0.0_f32, 0.5, -0.5, 1.0, -1.0, 0.25, -0.25, 0.0];
        let mut input = Vec::with_capacity(samples.len() * 4);
        for sample in samples {
            input.extend_from_slice(&sample.to_le_bytes());
        }
        write_wave(&path, 3, 32, &input)?;

        let (spec, actual) = decode_test_wave(&path)?;
        assert_eq!(spec.sample_format, super::PcmSampleFormat::F32);
        assert!(spec.source_codec_is_lossless);
        let expected: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        assert_eq!(actual, expected);

        Ok(())
    }

    #[test]
    fn preserves_5_1_and_7_1_channel_masks_and_interleaved_order() -> Result<()> {
        let directory = tempdir()?;

        for (channels, channel_mask) in [
            (6_u16, 0x003f_u32),
            (6_u16, 0x060f_u32),
            (8_u16, 0x063f_u32),
        ] {
            let path = directory
                .path()
                .join(format!("{channels}-{channel_mask:04x}-channel.wav"));
            let mut input = Vec::new();
            let mut expected = Vec::new();

            for frame in 0..4_i16 {
                for channel in 0..channels {
                    let sample = (frame * 100 + i16::try_from(channel)? + 1) * 64;
                    input.extend_from_slice(&sample.to_le_bytes());
                    expected.extend_from_slice(&sample.to_ne_bytes());
                }
            }

            write_wave_extensible(&path, channels, channel_mask, 16, &input)?;
            let (spec, actual) = decode_test_wave(&path)?;

            assert_eq!(spec.channels, usize::from(channels));
            assert_eq!(spec.channel_mask, Some(u64::from(channel_mask)));
            assert_eq!(spec.sample_format, super::PcmSampleFormat::S16);
            assert_eq!(actual, expected);
        }

        Ok(())
    }

    #[test]
    fn decodes_interleaved_pcm_from_a_wave_file() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("fixture.wav");
        write_test_wave(&path)?;

        let mut decoder = TrackDecoder::open(&path)?;
        let mut frames = 0;
        let mut raw_bytes = 0;

        while let Some(block) = decoder.next_block()? {
            assert_eq!(block.spec().sample_rate, 44_100);
            assert_eq!(block.spec().channels, 2);
            assert_eq!(
                block.raw_samples().len(),
                block.frames()
                    * block.spec().channels
                    * block.spec().sample_format.bytes_per_sample()
            );
            assert!(block.spec().source_codec_is_lossless);
            frames += block.frames();
            raw_bytes += block.raw_samples().len();
        }

        assert_eq!(frames, 4);
        assert_eq!(raw_bytes, frames * 2 * 2);
        let actual_duration = decoder
            .duration()
            .expect("WAV duration should be available");
        let expected_duration = Duration::from_secs_f64(4.0 / 44_100.0);
        assert!(
            actual_duration.abs_diff(expected_duration) <= Duration::from_nanos(1),
            "decoded duration {actual_duration:?} differs from expected {expected_duration:?}"
        );

        Ok(())
    }

    #[test]
    fn seeks_to_the_requested_sample_position() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("seek.wav");
        write_test_wave(&path)?;

        let mut decoder = TrackDecoder::open(&path)?;
        let target = Duration::from_secs_f64(2.0 / 44_100.0);

        assert_eq!(decoder.seek(target)?, target);

        let block = decoder
            .next_block()?
            .expect("audio should remain after seeking");
        assert_eq!(block.frames(), 2);
        assert!(decoder.position() > target);

        Ok(())
    }

    #[test]
    fn detects_and_trims_a_long_silent_ending() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("trailing-silence.wav");
        let mut samples = Vec::with_capacity(44_100 * 11 * 2);
        for _ in 0..44_100 {
            samples.extend([8_000_i16, -8_000_i16]);
        }
        for _ in 0..(44_100 * 10) {
            samples.extend([0_i16, 0_i16]);
        }
        let input: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        write_wave(&path, 1, 16, &input)?;

        let end = TrackDecoder::trailing_silence_end(&path)?
            .context("The silent ending should be detected")?;
        assert!(end.abs_diff(Duration::from_millis(1_150)) <= Duration::from_millis(1));

        let mut decoder = TrackDecoder::open(&path)?;
        decoder.set_end_position(Some(end));
        assert_eq!(decoder.duration(), Some(end));
        let mut decoded_frames = 0;
        while let Some(block) = decoder.next_block()? {
            decoded_frames += block.frames();
        }
        assert_eq!(decoded_frames, 50_715);

        Ok(())
    }

    #[test]
    fn ignores_transients_below_the_window_rms_threshold() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("quiet-transient.wav");
        let mut samples = Vec::with_capacity(44_100 * 4);
        for _ in 0..44_100 {
            samples.extend([8_000_i16, -8_000_i16]);
        }
        for frame in 0..44_100 {
            if frame == 10_000 {
                samples.extend([200_i16, -200_i16]);
            } else {
                samples.extend([0_i16, 0_i16]);
            }
        }
        let input: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        write_wave(&path, 1, 16, &input)?;

        let end = TrackDecoder::trailing_silence_end(&path)?
            .context("The quiet transient should remain below the RMS threshold")?;
        assert!(end.abs_diff(Duration::from_millis(1_150)) <= Duration::from_millis(1));

        Ok(())
    }

    #[test]
    fn keeps_short_silent_endings_unchanged() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("short-ending.wav");
        let mut samples = Vec::with_capacity(44_100 * 2 + 8_820 * 2);
        for _ in 0..44_100 {
            samples.extend([8_000_i16, -8_000_i16]);
        }
        for _ in 0..8_820 {
            samples.extend([0_i16, 0_i16]);
        }
        let input: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        write_wave(&path, 1, 16, &input)?;

        assert_eq!(TrackDecoder::trailing_silence_end(&path)?, None);
        Ok(())
    }

    #[test]
    fn rejects_an_unrecognized_media_file() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("invalid.bin");
        fs::write(&path, b"not an audio file")?;

        assert!(TrackDecoder::open(path).is_err());

        Ok(())
    }
}
