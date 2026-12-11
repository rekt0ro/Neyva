use std::collections::VecDeque;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use alsa::mixer::{Mixer, SelemId};
use alsa::pcm::{Access, Chmap, ChmapPosition, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use anyhow::{Context, Result, bail};

use super::output::{
    AudioBackendKind, AudioOutput, AudioOutputConfig, AudioOutputState, AudioOutputStatus,
    VisualizerSink,
};
use super::visualizer::VisualizerAnalyzer;
use super::{PcmBlock, PcmChannelPosition, PcmSampleFormat, PcmSpec};

const RESERVATION_OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const RESERVATION_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const TARGET_PERIOD_FRAMES: i64 = 512;
const TARGET_BUFFER_FRAMES: i64 = 2_048;
const MAX_PERIOD_FRAMES: i64 = 2_048;
const MAX_BUFFER_FRAMES: i64 = 8_192;

struct AlsaDeviceReservation {
    child: Child,
}

fn configure_parent_death_signal(command: &mut Command) {
    let parent_pid = unsafe { libc::getpid() };
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(std::io::Error::other(
                    "Neyva exited while starting the ALSA device reservation",
                ));
            }
            Ok(())
        });
    }
}

impl AlsaDeviceReservation {
    fn request(card: u32) -> Option<Self> {
        let name = format!("Audio{card}");
        let mut command = Command::new("pw-reserve");
        command
            .args(["-r", "-n", &name, "-a", "Neyva"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_parent_death_signal(&mut command);

        match command.spawn() {
            Ok(child) => Some(Self { child }),
            Err(error) => {
                tracing::warn!(
                    %error,
                    card,
                    "Could not start pw-reserve; direct ALSA will continue without a D-Bus reservation"
                );
                None
            }
        }
    }

    fn is_active(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                tracing::warn!(
                    ?status,
                    "pw-reserve exited before holding the ALSA card reservation"
                );
                false
            }
            Err(error) => {
                tracing::warn!(%error, "Could not check the pw-reserve process state");
                false
            }
        }
    }
}

impl Drop for AlsaDeviceReservation {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }
}

fn numeric_alsa_card(device: &str) -> Option<u32> {
    device
        .strip_prefix("hw:")?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()
}

fn is_device_busy(error: &alsa::Error) -> bool {
    std::io::Error::from_raw_os_error(error.errno()).kind() == std::io::ErrorKind::ResourceBusy
}

fn native_alsa_format(format: PcmSampleFormat) -> Format {
    match format {
        PcmSampleFormat::S8 => Format::S8,
        PcmSampleFormat::U8 => Format::U8,
        PcmSampleFormat::S16 => {
            if cfg!(target_endian = "little") {
                Format::S16LE
            } else {
                Format::S16BE
            }
        }
        PcmSampleFormat::U16 => {
            if cfg!(target_endian = "little") {
                Format::U16LE
            } else {
                Format::U16BE
            }
        }
        PcmSampleFormat::S24 => Format::s24_3(),
        PcmSampleFormat::U24 => Format::u24_3(),
        PcmSampleFormat::S32 => {
            if cfg!(target_endian = "little") {
                Format::S32LE
            } else {
                Format::S32BE
            }
        }
        PcmSampleFormat::U32 => {
            if cfg!(target_endian = "little") {
                Format::U32LE
            } else {
                Format::U32BE
            }
        }
        PcmSampleFormat::F32 => Format::float(),
        PcmSampleFormat::F64 => Format::float64(),
    }
}

fn expected_alsa_channel_positions(spec: PcmSpec) -> Option<Vec<ChmapPosition>> {
    spec.channel_positions().map(|positions| {
        positions
            .into_iter()
            .map(|position| match position {
                PcmChannelPosition::Mono => ChmapPosition::Mono,
                PcmChannelPosition::FrontLeft => ChmapPosition::FL,
                PcmChannelPosition::FrontRight => ChmapPosition::FR,
                PcmChannelPosition::FrontCenter => ChmapPosition::FC,
                PcmChannelPosition::Lfe => ChmapPosition::LFE,
                PcmChannelPosition::RearLeft => ChmapPosition::RL,
                PcmChannelPosition::RearRight => ChmapPosition::RR,
                PcmChannelPosition::FrontLeftCenter => ChmapPosition::FLC,
                PcmChannelPosition::FrontRightCenter => ChmapPosition::FRC,
                PcmChannelPosition::RearCenter => ChmapPosition::RC,
                PcmChannelPosition::SideLeft => ChmapPosition::SL,
                PcmChannelPosition::SideRight => ChmapPosition::SR,
                PcmChannelPosition::TopCenter => ChmapPosition::TC,
                PcmChannelPosition::TopFrontLeft => ChmapPosition::TFL,
                PcmChannelPosition::TopFrontCenter => ChmapPosition::TFC,
                PcmChannelPosition::TopFrontRight => ChmapPosition::TFR,
                PcmChannelPosition::TopRearLeft => ChmapPosition::TRL,
                PcmChannelPosition::TopRearCenter => ChmapPosition::TRC,
                PcmChannelPosition::TopRearRight => ChmapPosition::TRR,
            })
            .collect()
    })
}

fn alsa_channel_map_matches(actual: &Chmap, expected_positions: &[ChmapPosition]) -> bool {
    let expected = Chmap::from(expected_positions);
    actual.to_string() == expected.to_string()
}

fn verify_alsa_channel_map(pcm: &PCM, spec: PcmSpec) -> bool {
    let Some(expected_positions) = expected_alsa_channel_positions(spec) else {
        tracing::warn!(
            channels = spec.channels,
            channel_mask = ?spec.channel_mask,
            "Could not derive the source channel layout; ALSA Bit-Perfect status will remain unverified"
        );
        return false;
    };
    let expected_text = Chmap::from(expected_positions.as_slice()).to_string();

    match pcm.get_chmap() {
        Ok(actual) => {
            let actual_text = actual.to_string();
            let matches = alsa_channel_map_matches(&actual, expected_positions.as_slice());
            if !matches {
                tracing::warn!(
                    expected_channel_map = %expected_text,
                    actual_channel_map = %actual_text,
                    "ALSA playback channel map does not match the decoded source layout"
                );
            }
            matches
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "ALSA playback channel map is unavailable; Bit-Perfect status will remain unverified"
            );
            false
        }
    }
}

fn alsa_significant_bits_preserve_source(
    source_sample_format: PcmSampleFormat,
    significant_bits: Option<u32>,
) -> bool {
    significant_bits.is_some_and(|bits| bits >= source_sample_format.bits_per_sample())
}

fn alsa_bit_perfect_is_verified(
    native_pcm: bool,
    source_codec_is_lossless: bool,
    output_format: Option<SampleFormat>,
    channel_map_verified: Option<bool>,
    source_sample_format: PcmSampleFormat,
    significant_bits: Option<u32>,
) -> bool {
    native_pcm
        && source_codec_is_lossless
        && output_format.is_some_and(SampleFormat::preserves_source_pcm)
        && channel_map_verified == Some(true)
        && alsa_significant_bits_preserve_source(source_sample_format, significant_bits)
}

fn same_hardware_spec(
    current: PcmSpec,
    requested: PcmSpec,
    native_pcm: bool,
    output_format: Option<SampleFormat>,
) -> bool {
    current.sample_rate == requested.sample_rate
        && current.channels == requested.channels
        && current.channel_mask == requested.channel_mask
        && (!native_pcm
            || (current.sample_format == requested.sample_format
                && (current.source_codec_is_lossless == requested.source_codec_is_lossless
                    || output_format.is_some_and(SampleFormat::preserves_source_pcm))))
}

fn padded_sample_formats(
    spec: PcmSpec,
    mut supports_format: impl FnMut(Format) -> bool,
) -> Option<(Format, SampleFormat)> {
    if !matches!(
        spec.sample_format,
        PcmSampleFormat::S8
            | PcmSampleFormat::S16
            | PcmSampleFormat::S24
            | PcmSampleFormat::U8
            | PcmSampleFormat::U16
            | PcmSampleFormat::U24
    ) {
        return None;
    }

    let source_bits = spec.sample_format.bits_per_sample();
    let candidates = [
        (16, Format::s16(), SampleFormat::Padded16),
        (24, Format::s24_3(), SampleFormat::Padded24),
        (
            32,
            if cfg!(target_endian = "little") {
                Format::S32LE
            } else {
                Format::S32BE
            },
            SampleFormat::Padded32,
        ),
    ];

    candidates.into_iter().find_map(|(bits, format, selected)| {
        (bits > source_bits && supports_format(format)).then_some((format, selected))
    })
}

fn select_sample_format(
    spec: PcmSpec,
    native_pcm: bool,
    mut supports_format: impl FnMut(Format) -> bool,
) -> Result<(Format, SampleFormat)> {
    if native_pcm {
        let native_format = native_alsa_format(spec.sample_format);
        if supports_format(native_format) {
            return Ok((native_format, SampleFormat::Native));
        }
        if let Some(padded) = padded_sample_formats(spec, &mut supports_format) {
            return Ok(padded);
        }
        if supports_format(Format::float()) {
            return Ok((Format::float(), SampleFormat::Float32));
        }
        if supports_format(Format::s16()) {
            return Ok((Format::s16(), SampleFormat::Signed16));
        }
        bail!("ALSA device does not support float32 or signed 16-bit PCM for decoded audio");
    }

    if supports_format(Format::float()) {
        Ok((Format::float(), SampleFormat::Float32))
    } else if supports_format(Format::s16()) {
        Ok((Format::s16(), SampleFormat::Signed16))
    } else {
        bail!("ALSA device does not support interleaved float32 or signed 16-bit PCM");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    Float32,
    Signed16,
    Native,
    Padded16,
    Padded24,
    Padded32,
}

impl SampleFormat {
    fn preserves_source_pcm(self) -> bool {
        matches!(
            self,
            Self::Native | Self::Padded16 | Self::Padded24 | Self::Padded32
        )
    }

    fn output_sample_format(self, source: PcmSampleFormat) -> PcmSampleFormat {
        match self {
            Self::Padded16 | Self::Signed16 => PcmSampleFormat::S16,
            Self::Padded24 => PcmSampleFormat::S24,
            Self::Padded32 => PcmSampleFormat::S32,
            Self::Native => source,
            Self::Float32 => PcmSampleFormat::F32,
        }
    }

    fn padded_bits(self) -> Option<u32> {
        match self {
            Self::Padded16 => Some(16),
            Self::Padded24 => Some(24),
            Self::Padded32 => Some(32),
            _ => None,
        }
    }
}

fn native_pcm_is_active(native_pcm_requested: bool, output_format: Option<SampleFormat>) -> bool {
    native_pcm_requested && output_format.is_some_and(SampleFormat::preserves_source_pcm)
}

fn validate_negotiated_format(
    selected_format: Format,
    actual_format: Format,
    source_format: PcmSampleFormat,
    output_format: SampleFormat,
) -> Result<()> {
    if selected_format == actual_format {
        return Ok(());
    }

    match output_format {
        SampleFormat::Native => bail!(
            "ALSA did not accept the exact native {:?} hardware format",
            source_format
        ),
        _ => bail!(
            "ALSA did not accept the selected {:?} hardware format",
            output_format
        ),
    }
}

fn signed_pcm_sample(sample: &[u8], format: PcmSampleFormat) -> Result<i32> {
    let value = match format {
        PcmSampleFormat::S8 => i32::from(i8::from_ne_bytes([sample[0]])),
        PcmSampleFormat::U8 => i32::from((sample[0] ^ 0x80) as i8),
        PcmSampleFormat::S16 => i32::from(i16::from_ne_bytes([sample[0], sample[1]])),
        PcmSampleFormat::U16 => {
            let value = u16::from_ne_bytes([sample[0], sample[1]]) ^ 0x8000;
            i32::from(value as i16)
        }
        PcmSampleFormat::S24 | PcmSampleFormat::U24 => {
            let bits = if cfg!(target_endian = "little") {
                u32::from(sample[0]) | (u32::from(sample[1]) << 8) | (u32::from(sample[2]) << 16)
            } else {
                (u32::from(sample[0]) << 16) | (u32::from(sample[1]) << 8) | u32::from(sample[2])
            };
            let bits = if format == PcmSampleFormat::U24 {
                bits ^ 0x0080_0000
            } else {
                bits
            };
            ((bits << 8) as i32) >> 8
        }
        _ => bail!("Cannot bit-depth pad non-integer or 32-bit PCM"),
    };
    Ok(value)
}

fn pad_integer_samples(
    raw_samples: &[u8],
    source_format: PcmSampleFormat,
    target_bits: u32,
) -> Result<Vec<u8>> {
    let source_bits = source_format.bits_per_sample();
    if !matches!(target_bits, 16 | 24 | 32) || target_bits <= source_bits {
        bail!("Invalid lossless PCM container padding target: {target_bits} bits");
    }

    let source_bytes = source_format.bytes_per_sample();
    if !raw_samples.len().is_multiple_of(source_bytes) {
        bail!("PCM byte count is not aligned to the source sample width");
    }

    let target_bytes = (target_bits / 8) as usize;
    let shift = target_bits - source_bits;
    let mut output = Vec::with_capacity(raw_samples.len() / source_bytes * target_bytes);

    for sample in raw_samples.chunks_exact(source_bytes) {
        let value = signed_pcm_sample(sample, source_format)? << shift;
        let bytes = value.to_ne_bytes();
        let start = if cfg!(target_endian = "little") {
            0
        } else {
            bytes.len() - target_bytes
        };
        output.extend_from_slice(&bytes[start..start + target_bytes]);
    }

    Ok(output)
}

fn direct_alsa_device(config: &AudioOutputConfig) -> Result<&str> {
    let device = config.device.as_deref().context(
        "ALSA Direct requires an explicit hw: device; leave Output Device empty to follow the system default",
    )?;
    if !device.starts_with("hw:") {
        bail!("ALSA Direct requires a hardware device name beginning with hw:");
    }
    Ok(device)
}

pub struct AlsaDirectOutput {
    config: AudioOutputConfig,
    pcm: Option<PCM>,
    negotiated: Option<PcmSpec>,
    format: Option<SampleFormat>,
    significant_bits: Option<u32>,
    reservation_card: Option<u32>,
    reservation: Option<AlsaDeviceReservation>,
    mixer: Option<Mixer>,
    volume: f32,
    hardware_volume: bool,
    paused: bool,
    underruns: u64,
    visualizer: VisualizerAnalyzer,
    visualizer_pending: VecDeque<f32>,
    visualizer_sink: VisualizerSink,
    status: AudioOutputStatus,
}

impl AlsaDirectOutput {
    pub fn new(config: AudioOutputConfig) -> Result<Self> {
        let reservation_card = config.device.as_deref().and_then(numeric_alsa_card);
        Self::new_with_card(config, reservation_card)
    }

    pub(crate) fn new_with_card(
        config: AudioOutputConfig,
        reservation_card: Option<u32>,
    ) -> Result<Self> {
        config.validate()?;
        let device = direct_alsa_device(&config)?;

        let mixer_device = device.split(',').next().unwrap_or(device);
        let mixer = Mixer::new(mixer_device, false).ok();
        let hardware_volume = mixer
            .as_ref()
            .and_then(|mixer| mixer.find_selem(&SelemId::new(&config.mixer_control, 0)))
            .is_some_and(|element| element.has_playback_volume());
        let volume = if config.native_pcm {
            1.0
        } else {
            config.volume
        };

        let mut output = Self {
            config: config.clone(),
            pcm: None,
            negotiated: None,
            format: None,
            significant_bits: None,
            reservation_card: reservation_card.or_else(|| numeric_alsa_card(device)),
            reservation: None,
            mixer,
            volume,
            hardware_volume,
            paused: false,
            underruns: 0,
            visualizer: VisualizerAnalyzer::default(),
            visualizer_pending: VecDeque::new(),
            visualizer_sink: Arc::new(std::array::from_fn(|_| AtomicU32::new(0.0_f32.to_bits()))),
            status: AudioOutputStatus {
                backend: AudioBackendKind::AlsaDirect,
                device: Some(device.to_owned()),
                volume,
                hardware_volume,
                native_pcm_requested: config.native_pcm,
                ..AudioOutputStatus::default()
            },
        };
        if !config.native_pcm {
            output.apply_hardware_volume()?;
        }
        Ok(output)
    }

    fn record_error(&mut self, error: &anyhow::Error) {
        self.status.state = AudioOutputState::Failed;
        self.status.error = Some(format!("{error:#}"));
    }

    fn publish_visualizer_levels(&self) {
        for (shared, level) in self.visualizer_sink.iter().zip(self.visualizer.levels()) {
            shared.store(level.to_bits(), Ordering::Relaxed);
        }
    }

    fn publish_played_visualizer_samples(
        &mut self,
        channels: usize,
        sample_rate: u32,
        gain: f32,
    ) -> Result<()> {
        if channels == 0 {
            return Ok(());
        }

        let delay = match self
            .pcm
            .as_ref()
            .context("ALSA output was not configured")?
            .delay()
        {
            Ok(frames) => frames.max(0),
            Err(error) => {
                tracing::debug!(%error, "Could not read ALSA playback delay for visualizer synchronization");
                0
            }
        };
        let queued_frames = self.visualizer_pending.len() / channels;
        let delayed_frames = usize::try_from(delay)
            .unwrap_or(usize::MAX)
            .min(queued_frames);
        let played_frames = queued_frames.saturating_sub(delayed_frames);
        let played_samples = played_frames.saturating_mul(channels);
        if played_samples == 0 {
            return Ok(());
        }

        let samples = self
            .visualizer_pending
            .drain(..played_samples)
            .collect::<Vec<_>>();
        self.visualizer.set_sample_rate(sample_rate);
        self.visualizer.push_interleaved(&samples, channels, gain);
        self.publish_visualizer_levels();
        Ok(())
    }

    fn publish_remaining_visualizer_samples(&mut self) {
        let Some(spec) = self.negotiated else {
            self.visualizer_pending.clear();
            return;
        };
        let samples = self.visualizer_pending.drain(..).collect::<Vec<_>>();
        if !samples.is_empty() {
            let gain = if self.config.native_pcm || self.hardware_volume {
                1.0
            } else {
                self.volume
            };
            self.visualizer.set_sample_rate(spec.sample_rate);
            self.visualizer
                .push_interleaved(&samples, spec.channels, gain);
            self.publish_visualizer_levels();
        }
    }

    fn apply_hardware_volume(&mut self) -> Result<()> {
        if self.config.native_pcm {
            self.hardware_volume = false;
            self.volume = 1.0;
            return Ok(());
        }
        let Some(mixer) = self.mixer.as_ref() else {
            self.hardware_volume = false;
            return Ok(());
        };

        let Some(element) = mixer.find_selem(&SelemId::new(&self.config.mixer_control, 0)) else {
            self.hardware_volume = false;
            return Ok(());
        };

        if !element.has_playback_volume() {
            self.hardware_volume = false;
            return Ok(());
        }

        let (minimum, maximum) = element.get_playback_volume_range();
        let raw = minimum + ((maximum - minimum) as f32 * self.volume) as i64;
        element.set_playback_volume_all(raw)?;
        self.hardware_volume = true;
        Ok(())
    }

    pub fn prepare(&mut self, spec: PcmSpec) -> Result<()> {
        self.configure(spec)
    }

    fn open_pcm(&mut self, device: &str) -> Result<PCM> {
        if self.reservation.is_none()
            && let Some(card) = self.reservation_card
        {
            self.reservation = AlsaDeviceReservation::request(card);
        }

        let retry_deadline = Instant::now() + RESERVATION_OPEN_TIMEOUT;
        loop {
            match PCM::new(device, Direction::Playback, false) {
                Ok(pcm) => return Ok(pcm),
                Err(error) if is_device_busy(&error) && self.reservation_card.is_none() => {
                    tracing::warn!(
                        device = %device,
                        "The ALSA PCM is busy, but no numeric ALSA card ID is available for D-Bus reservation"
                    );
                    return Err(error)
                        .with_context(|| format!("Failed to open ALSA hardware device {device}"));
                }
                Err(error)
                    if self.reservation.is_some()
                        && is_device_busy(&error)
                        && Instant::now() < retry_deadline =>
                {
                    let reservation_active = self
                        .reservation
                        .as_mut()
                        .is_some_and(AlsaDeviceReservation::is_active);
                    if !reservation_active {
                        self.reservation.take();
                        return Err(error).with_context(|| {
                            format!("Failed to open ALSA hardware device {device}")
                        });
                    }
                    thread::sleep(RESERVATION_RETRY_INTERVAL);
                }
                Err(error) => {
                    if self.reservation.is_some() && is_device_busy(&error) {
                        tracing::warn!(
                            device = %device,
                            timeout_secs = RESERVATION_OPEN_TIMEOUT.as_secs(),
                            "ALSA PCM remained busy after the D-Bus reservation request"
                        );
                    }
                    return Err(error)
                        .with_context(|| format!("Failed to open ALSA hardware device {device}"));
                }
            }
        }
    }

    fn configure(&mut self, spec: PcmSpec) -> Result<()> {
        let device = direct_alsa_device(&self.config)?.to_owned();

        if self.pcm.is_some()
            && self.negotiated.is_some_and(|current| {
                same_hardware_spec(current, spec, self.config.native_pcm, self.format)
            })
        {
            self.negotiated = Some(spec);
            self.status.source_sample_format = Some(spec.sample_format);
            self.status.native_pcm = native_pcm_is_active(self.config.native_pcm, self.format);
            self.status.bit_perfect = alsa_bit_perfect_is_verified(
                self.config.native_pcm,
                spec.source_codec_is_lossless,
                self.format,
                self.status.alsa_channel_map_verified,
                spec.sample_format,
                self.significant_bits,
            );
            return Ok(());
        }

        if let Some(pcm) = self.pcm.take()
            && let Err(error) = pcm.drain()
        {
            tracing::debug!(%error, "Could not drain the previous ALSA stream before reconfiguration");
        }
        self.negotiated = None;
        self.format = None;
        self.significant_bits = None;
        self.status.state = AudioOutputState::Connecting;
        self.status.error = None;
        self.status.sample_rate = None;
        self.status.channels = None;
        self.status.source_sample_format = None;
        self.status.sample_format = None;
        self.status.native_pcm = false;
        self.status.bit_perfect = false;
        self.status.alsa_channel_map_verified = None;

        let channels = u32::try_from(spec.channels)
            .context("ALSA channel count exceeds the hardware API range")?;
        let pcm = self.open_pcm(&device)?;
        let (format, significant_bits, period_frames, buffer_frames) = {
            let hw = HwParams::any(&pcm)?;
            hw.set_rate_resample(false)?;
            hw.set_channels(channels)?;
            hw.test_rate(spec.sample_rate)?;
            hw.set_rate(spec.sample_rate, ValueOr::Nearest)?;
            hw.set_access(Access::RWInterleaved)?;

            let (alsa_format, format) =
                select_sample_format(spec, self.config.native_pcm, |format| {
                    hw.test_format(format).is_ok()
                })?;
            hw.set_format(alsa_format)?;

            hw.set_period_size_near(TARGET_PERIOD_FRAMES, ValueOr::Nearest)?;
            hw.set_buffer_size_near(TARGET_BUFFER_FRAMES)?;
            pcm.hw_params(&hw)?;

            let actual = pcm.hw_params_current()?;
            let actual_rate = actual.get_rate()?;
            let actual_channels = actual.get_channels()? as usize;
            let period_frames = actual.get_period_size()?;
            let buffer_frames = actual.get_buffer_size()?;
            if actual_rate != spec.sample_rate || actual_channels != spec.channels {
                bail!(
                    "ALSA negotiation changed the requested format: wanted {} Hz/{} channels, got {} Hz/{} channels",
                    spec.sample_rate,
                    spec.channels,
                    actual_rate,
                    actual_channels
                );
            }
            validate_negotiated_format(
                alsa_format,
                actual.get_format()?,
                spec.sample_format,
                format,
            )?;
            let significant_bits = if self.config.native_pcm {
                match actual.get_sbits() {
                    Ok(bits) => Some(bits),
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            source_sample_bits = spec.sample_format.bits_per_sample(),
                            output_sample_format = ?format,
                            "Could not verify ALSA significant sample bits; Bit-Perfect status will remain unverified"
                        );
                        None
                    }
                }
            } else {
                None
            };
            if period_frames <= 0
                || buffer_frames < period_frames
                || period_frames > MAX_PERIOD_FRAMES
                || buffer_frames > MAX_BUFFER_FRAMES
            {
                bail!(
                    "ALSA device negotiated an excessive playback buffer: period={period_frames} frames, buffer={buffer_frames} frames; maximum supported values are {MAX_PERIOD_FRAMES} and {MAX_BUFFER_FRAMES} frames"
                );
            }

            (format, significant_bits, period_frames, buffer_frames)
        };

        {
            let sw = pcm.sw_params_current()?;
            sw.set_avail_min(period_frames)?;
            sw.set_start_threshold(1)?;
            sw.set_stop_threshold(buffer_frames)?;
            pcm.sw_params(&sw)?;
        }

        let alsa_channel_map_verified = self
            .config
            .native_pcm
            .then(|| verify_alsa_channel_map(&pcm, spec));

        let period_ms = period_frames as f64 / f64::from(spec.sample_rate) * 1_000.0;
        let buffer_ms = buffer_frames as f64 / f64::from(spec.sample_rate) * 1_000.0;
        tracing::info!(
            device = %device,
            sample_rate = spec.sample_rate,
            channels = spec.channels,
            source_sample_format = ?spec.sample_format,
            output_sample_format = ?format,
            native_pcm = self.config.native_pcm,
            alsa_channel_map_verified,
            significant_bits,
            bit_perfect = alsa_bit_perfect_is_verified(
                self.config.native_pcm,
                spec.source_codec_is_lossless,
                Some(format),
                alsa_channel_map_verified,
                spec.sample_format,
                significant_bits,
            ),
            period_frames,
            period_ms,
            buffer_frames,
            buffer_ms,
            "ALSA playback buffer configured"
        );

        pcm.prepare()?;
        self.pcm = Some(pcm);
        self.negotiated = Some(spec);
        self.visualizer_pending.clear();
        self.visualizer.reset();
        self.publish_visualizer_levels();
        self.format = Some(format);
        self.significant_bits = significant_bits;
        self.status.sample_rate = Some(spec.sample_rate);
        self.status.channels = Some(spec.channels);
        self.status.source_sample_format = Some(spec.sample_format);
        self.status.alsa_channel_map_verified = alsa_channel_map_verified;
        self.status.bit_perfect = alsa_bit_perfect_is_verified(
            self.config.native_pcm,
            spec.source_codec_is_lossless,
            Some(format),
            alsa_channel_map_verified,
            spec.sample_format,
            significant_bits,
        );
        self.status.native_pcm = native_pcm_is_active(self.config.native_pcm, Some(format));
        self.status.sample_format = Some(format.output_sample_format(spec.sample_format));
        self.status.state = AudioOutputState::Ready;
        self.status.error = None;
        Ok(())
    }

    fn pcm(&mut self, spec: PcmSpec) -> Result<&PCM> {
        if self.negotiated != Some(spec) {
            self.configure(spec)?;
        }
        self.pcm.as_ref().context("ALSA output was not configured")
    }

    fn write_native(&mut self, block: &PcmBlock) -> Result<()> {
        let channels = block.spec().channels;
        let bytes_per_frame = channels
            .checked_mul(block.spec().sample_format.bytes_per_sample())
            .context("ALSA PCM frame size overflow")?;
        let expected_bytes = block
            .frames()
            .checked_mul(bytes_per_frame)
            .context("ALSA PCM block size overflow")?;
        if block.raw_samples().len() != expected_bytes {
            bail!(
                "Native PCM byte count does not match the negotiated ALSA frame layout: expected {expected_bytes}, got {}",
                block.raw_samples().len()
            );
        }

        let mut offset = 0;
        let mut underruns = 0;
        {
            let pcm = self.pcm(block.spec())?;
            let io = pcm.io_bytes();
            while offset < block.raw_samples().len() {
                match io.writei(&block.raw_samples()[offset..]) {
                    Ok(frames) if frames > 0 => offset += frames * bytes_per_frame,
                    Ok(_) => {
                        underruns += 1;
                        let _ = pcm.wait(Some(100))?;
                    }
                    Err(error) => {
                        underruns += 1;
                        pcm.try_recover(error, false)?;
                    }
                }
            }
        }
        self.underruns += underruns;
        Ok(())
    }

    fn write_i16(&mut self, block: &PcmBlock, volume: f32, raw: bool) -> Result<()> {
        let channels = block.spec().channels;
        let samples: Vec<i16> = if raw {
            let expected_bytes = block.frames() * channels * std::mem::size_of::<i16>();
            if block.raw_samples().len() != expected_bytes {
                bail!("Native PCM byte count does not match the ALSA frame layout");
            }
            block
                .raw_samples()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| i16::from_ne_bytes(*bytes))
                .collect()
        } else {
            block
                .samples()
                .iter()
                .map(|sample| {
                    let value = (sample * volume).clamp(-1.0, 1.0);
                    (value * 32768.0).round() as i16
                })
                .collect()
        };

        let mut underruns = 0;
        {
            let pcm = self.pcm(block.spec())?;
            let io = pcm.io_i16()?;
            let mut offset = 0;
            while offset < samples.len() {
                match io.writei(&samples[offset..]) {
                    Ok(frames) if frames > 0 => offset += frames * channels,
                    Ok(_) => {
                        underruns += 1;
                        let _ = pcm.wait(Some(100))?;
                    }
                    Err(error) => {
                        underruns += 1;
                        pcm.try_recover(error, false)?;
                    }
                }
            }
        }
        self.underruns += underruns;
        Ok(())
    }

    fn write_f32(&mut self, block: &PcmBlock, volume: f32) -> Result<()> {
        let samples: Vec<f32> = if volume == 1.0 {
            block.samples().to_vec()
        } else {
            block
                .samples()
                .iter()
                .map(|sample| sample * volume)
                .collect()
        };
        let channels = block.spec().channels;
        let mut underruns = 0;
        {
            let pcm = self.pcm(block.spec())?;
            let io = pcm.io_f32()?;
            let mut offset = 0;
            while offset < samples.len() {
                match io.writei(&samples[offset..]) {
                    Ok(frames) if frames > 0 => offset += frames * channels,
                    Ok(_) => {
                        underruns += 1;
                        let _ = pcm.wait(Some(100))?;
                    }
                    Err(error) => {
                        underruns += 1;
                        pcm.try_recover(error, false)?;
                    }
                }
            }
        }
        self.underruns += underruns;
        Ok(())
    }

    fn write_padded(&mut self, block: &PcmBlock, target_bits: u32) -> Result<()> {
        let channels = block.spec().channels;
        let samples =
            pad_integer_samples(block.raw_samples(), block.spec().sample_format, target_bits)?;
        let bytes_per_frame = channels
            .checked_mul((target_bits / 8) as usize)
            .context("ALSA padded PCM frame size overflow")?;
        let expected_bytes = block
            .frames()
            .checked_mul(bytes_per_frame)
            .context("ALSA padded PCM block size overflow")?;
        if samples.len() != expected_bytes {
            bail!(
                "Padded PCM byte count does not match the negotiated ALSA frame layout: expected {expected_bytes}, got {}",
                samples.len()
            );
        }

        let mut offset = 0;
        let mut underruns = 0;
        {
            let pcm = self.pcm(block.spec())?;
            let io = pcm.io_bytes();
            while offset < samples.len() {
                match io.writei(&samples[offset..]) {
                    Ok(frames) if frames > 0 => offset += frames * bytes_per_frame,
                    Ok(_) => {
                        underruns += 1;
                        let _ = pcm.wait(Some(100))?;
                    }
                    Err(error) => {
                        underruns += 1;
                        pcm.try_recover(error, false)?;
                    }
                }
            }
        }
        self.underruns += underruns;
        Ok(())
    }

    fn write_block(&mut self, block: &PcmBlock) -> Result<()> {
        if self.paused {
            self.resume()?;
        }
        if self.negotiated != Some(block.spec()) {
            self.configure(block.spec())?;
        }

        let previous_underruns = self.underruns;
        let gain = if self.config.native_pcm || self.hardware_volume {
            1.0
        } else {
            self.volume
        };
        match self
            .format
            .context("ALSA output format was not configured")?
        {
            SampleFormat::Native => self.write_native(block)?,
            SampleFormat::Signed16 => self.write_i16(block, gain, false)?,
            SampleFormat::Float32 => self.write_f32(block, gain)?,
            padded => self.write_padded(
                block,
                padded
                    .padded_bits()
                    .context("ALSA padded PCM format was not configured")?,
            )?,
        }

        self.status.state = AudioOutputState::Ready;
        self.status.volume = self.volume;
        self.status.hardware_volume = self.hardware_volume;
        self.status.underruns = self.underruns;
        self.status.error = None;
        let gain = if self.config.native_pcm || self.hardware_volume {
            1.0
        } else {
            self.volume
        };
        if self.underruns > previous_underruns {
            self.visualizer_pending.clear();
            self.visualizer.reset();
        }
        self.visualizer_pending
            .extend(block.samples().iter().copied());
        self.publish_played_visualizer_samples(
            block.spec().channels,
            block.spec().sample_rate,
            gain,
        )?;
        Ok(())
    }
}

impl AudioOutput for AlsaDirectOutput {
    fn write(&mut self, block: PcmBlock) -> Result<()> {
        let result = self.write_block(&block);
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn pause(&mut self) -> Result<()> {
        let result = (|| -> Result<()> {
            let mut discarded = false;
            if let Some(pcm) = self.pcm.as_ref()
                && pcm.pause(true).is_err()
            {
                pcm.drop()?;
                pcm.prepare()?;
                discarded = true;
            }
            if discarded {
                self.visualizer_pending.clear();
            }
            self.paused = true;
            self.visualizer.reset();
            self.publish_visualizer_levels();
            if self.pcm.is_some() && self.status.state != AudioOutputState::Failed {
                self.status.state = AudioOutputState::Paused;
            }
            Ok(())
        })();
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn resume(&mut self) -> Result<()> {
        let result = (|| -> Result<()> {
            let mut discarded = false;
            if let Some(pcm) = self.pcm.as_ref()
                && pcm.pause(false).is_err()
            {
                pcm.prepare()?;
                discarded = true;
            }
            if discarded {
                self.visualizer_pending.clear();
                self.visualizer.reset();
                self.publish_visualizer_levels();
            }
            self.paused = false;
            if self.pcm.is_some() && self.status.state != AudioOutputState::Failed {
                self.status.state = AudioOutputState::Ready;
            }
            Ok(())
        })();
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn flush(&mut self) -> Result<()> {
        let result = (|| -> Result<()> {
            if let Some(pcm) = self.pcm.as_ref() {
                pcm.drop()?;
                pcm.prepare()?;
            }
            self.visualizer_pending.clear();
            self.visualizer.reset();
            self.publish_visualizer_levels();
            Ok(())
        })();
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn drain(&mut self) -> Result<()> {
        let result = (|| -> Result<()> {
            if let Some(pcm) = self.pcm.as_ref() {
                pcm.drain()?;
            }
            self.publish_remaining_visualizer_samples();
            Ok(())
        })();
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn set_volume(&mut self, volume: f32) -> Result<()> {
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            bail!("Audio volume must be between 0.0 and 1.0");
        }

        if self.config.native_pcm {
            self.volume = 1.0;
            self.status.volume = 1.0;
            return Ok(());
        }

        let previous_volume = self.volume;
        self.volume = volume;
        if let Err(error) = self.apply_hardware_volume() {
            self.volume = previous_volume;
            let _ = self.apply_hardware_volume();
            self.status.state = AudioOutputState::Failed;
            self.status.error = Some(format!("{error:#}"));
            return Err(error);
        }

        self.status.volume = volume;
        self.status.hardware_volume = self.hardware_volume;
        Ok(())
    }

    fn status(&self) -> AudioOutputStatus {
        let mut status = self.status.clone();
        status.volume = self.volume;
        status.hardware_volume = self.hardware_volume;
        status.underruns = self.underruns;
        status
    }

    fn playback_delay(&self) -> Duration {
        let Some(spec) = self.negotiated else {
            return Duration::ZERO;
        };
        let Some(pcm) = self.pcm.as_ref() else {
            return Duration::ZERO;
        };
        match pcm.delay() {
            Ok(frames) => {
                Duration::from_secs_f64(frames.max(0) as f64 / f64::from(spec.sample_rate))
            }
            Err(error) => {
                tracing::debug!(%error, "Could not read ALSA playback delay");
                Duration::ZERO
            }
        }
    }

    fn visualizer_levels(&self) -> [f32; super::VISUALIZER_BANDS] {
        self.visualizer.levels()
    }

    fn set_visualizer_sink(&mut self, sink: VisualizerSink) -> bool {
        self.visualizer_sink = sink;
        self.publish_visualizer_levels();
        true
    }
}

#[cfg(test)]
mod tests {
    use alsa::pcm::{Chmap, ChmapPosition, Format};

    use super::{
        Command, SampleFormat, alsa_bit_perfect_is_verified, alsa_channel_map_matches,
        alsa_significant_bits_preserve_source, configure_parent_death_signal, direct_alsa_device,
        expected_alsa_channel_positions, native_pcm_is_active, numeric_alsa_card,
        pad_integer_samples, same_hardware_spec, select_sample_format, validate_negotiated_format,
    };
    use crate::audio::{AudioBackendKind, AudioOutputConfig, PcmSampleFormat, PcmSpec};

    fn spec(sample_format: PcmSampleFormat, source_codec_is_lossless: bool) -> PcmSpec {
        PcmSpec {
            sample_rate: 44_100,
            channels: 2,
            channel_mask: None,
            sample_format,
            source_codec_is_lossless,
        }
    }

    #[test]
    fn bit_perfect_requires_lossless_native_pcm_a_verified_channel_map_and_full_source_resolution()
    {
        assert!(alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Native),
            Some(true),
            PcmSampleFormat::S16,
            Some(16),
        ));
        assert!(alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Padded24),
            Some(true),
            PcmSampleFormat::S16,
            Some(24),
        ));
        assert!(!alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Native),
            None,
            PcmSampleFormat::S16,
            Some(16),
        ));
        assert!(!alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Native),
            Some(false),
            PcmSampleFormat::S16,
            Some(16),
        ));
        assert!(!alsa_bit_perfect_is_verified(
            true,
            false,
            Some(SampleFormat::Native),
            Some(true),
            PcmSampleFormat::S16,
            Some(16),
        ));
        assert!(!alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Float32),
            Some(true),
            PcmSampleFormat::F32,
            Some(32),
        ));
        assert!(!alsa_bit_perfect_is_verified(
            false,
            true,
            Some(SampleFormat::Native),
            Some(true),
            PcmSampleFormat::S16,
            Some(16),
        ));
    }

    #[test]
    fn bit_perfect_requires_sbits_to_cover_the_source_depth_without_disabling_native_pcm() {
        assert!(alsa_significant_bits_preserve_source(
            PcmSampleFormat::S16,
            Some(16),
        ));
        assert!(alsa_significant_bits_preserve_source(
            PcmSampleFormat::S16,
            Some(24),
        ));
        assert!(!alsa_significant_bits_preserve_source(
            PcmSampleFormat::S24,
            Some(16),
        ));
        assert!(!alsa_significant_bits_preserve_source(
            PcmSampleFormat::S24,
            None,
        ));

        assert!(native_pcm_is_active(true, Some(SampleFormat::Padded24)));
        assert!(!alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Padded24),
            Some(true),
            PcmSampleFormat::S16,
            None,
        ));
        assert!(alsa_bit_perfect_is_verified(
            true,
            true,
            Some(SampleFormat::Padded24),
            Some(true),
            PcmSampleFormat::S16,
            Some(16),
        ));
    }

    #[test]
    fn native_pcm_is_active_only_when_the_selected_format_preserves_source_samples() {
        assert!(native_pcm_is_active(true, Some(SampleFormat::Native)));
        assert!(native_pcm_is_active(true, Some(SampleFormat::Padded16)));
        assert!(native_pcm_is_active(true, Some(SampleFormat::Padded24)));
        assert!(native_pcm_is_active(true, Some(SampleFormat::Padded32)));
        assert!(!native_pcm_is_active(true, Some(SampleFormat::Float32)));
        assert!(!native_pcm_is_active(true, Some(SampleFormat::Signed16)));
        assert!(!native_pcm_is_active(false, Some(SampleFormat::Native)));
        assert!(!native_pcm_is_active(true, None));
    }

    #[test]
    fn maps_source_layouts_to_standard_alsa_channel_positions() {
        assert_eq!(
            expected_alsa_channel_positions(spec(PcmSampleFormat::S16, true)),
            Some(vec![ChmapPosition::FL, ChmapPosition::FR])
        );

        let surround = PcmSpec {
            channels: 6,
            channel_mask: Some(0x003f),
            ..spec(PcmSampleFormat::S16, true)
        };
        assert_eq!(
            expected_alsa_channel_positions(surround),
            Some(vec![
                ChmapPosition::FL,
                ChmapPosition::FR,
                ChmapPosition::FC,
                ChmapPosition::LFE,
                ChmapPosition::RL,
                ChmapPosition::RR,
            ])
        );

        let unknown = PcmSpec {
            channels: 6,
            channel_mask: None,
            ..spec(PcmSampleFormat::S16, true)
        };
        assert!(expected_alsa_channel_positions(unknown).is_none());
    }

    #[test]
    fn channel_map_verification_checks_position_order() {
        let expected = [ChmapPosition::FL, ChmapPosition::FR];
        let matching = Chmap::from(&expected[..]);
        let swapped = Chmap::from(&[ChmapPosition::FR, ChmapPosition::FL][..]);

        assert!(alsa_channel_map_matches(&matching, &expected));
        assert!(!alsa_channel_map_matches(&swapped, &expected));
    }

    #[test]
    fn channel_layout_changes_force_alsa_reconfiguration() {
        let current = PcmSpec {
            channels: 6,
            channel_mask: Some(0x003f),
            ..spec(PcmSampleFormat::S16, true)
        };
        let requested = PcmSpec {
            channel_mask: Some(0x060f),
            ..current
        };

        assert!(!same_hardware_spec(
            current,
            requested,
            true,
            Some(SampleFormat::Native),
        ));
    }

    #[test]
    fn direct_alsa_requires_an_explicit_hardware_device() {
        let automatic = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            ..AudioOutputConfig::default()
        };
        assert!(direct_alsa_device(&automatic).is_err());

        let fixed = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            device: Some("hw:2".to_owned()),
            ..AudioOutputConfig::default()
        };
        assert_eq!(direct_alsa_device(&fixed).unwrap(), "hw:2");
    }

    #[test]
    fn reservation_child_exits_when_the_spawning_thread_terminates() {
        use std::os::unix::process::ExitStatusExt;
        use std::thread;
        use std::time::{Duration, Instant};

        let mut child = thread::spawn(|| {
            let mut command = Command::new("/bin/sleep");
            command.arg("30");
            configure_parent_death_signal(&mut command);
            command.spawn().expect("sleep child should start")
        })
        .join()
        .expect("spawning thread should return the child process");

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait().expect("child status should be readable") {
                assert_eq!(status.signal(), Some(libc::SIGTERM));
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not receive the configured parent-death signal");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn retries_only_for_the_actual_alsa_busy_errno() {
        assert!(super::is_device_busy(&alsa::Error::new("snd_pcm_open", 16)));
        assert!(!super::is_device_busy(&alsa::Error::new("snd_pcm_open", 2)));
    }

    #[test]
    fn parses_numeric_alsa_card_for_pw_reserve() {
        assert_eq!(numeric_alsa_card("hw:2,0"), Some(2));
        assert_eq!(numeric_alsa_card("hw:CARD=USB,DEV=0"), None);
    }

    #[test]
    fn pads_lossless_signed_16_bit_samples_to_24_and_32_bit_containers() {
        let source = [-32768_i16, -1, 0, 0x1234, 32767];
        let raw = source
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect::<Vec<_>>();

        let padded_24 = pad_integer_samples(&raw, PcmSampleFormat::S16, 24)
            .expect("S16 samples should fit in a 24-bit container");
        let expected_24: Vec<u8> = [-8_388_608_i32, -256, 0, 0x0012_3400, 8_388_352]
            .iter()
            .flat_map(|sample| {
                let bytes = sample.to_ne_bytes();
                if cfg!(target_endian = "little") {
                    bytes[..3].to_vec()
                } else {
                    bytes[1..].to_vec()
                }
            })
            .collect();
        assert_eq!(padded_24, expected_24);

        let padded_32 = pad_integer_samples(&raw, PcmSampleFormat::S16, 32)
            .expect("S16 samples should fit in a 32-bit container");
        let expected_32: Vec<u8> = source
            .iter()
            .map(|sample| i32::from(*sample) << 16)
            .flat_map(i32::to_ne_bytes)
            .collect();
        assert_eq!(padded_32, expected_32);
    }

    #[test]
    fn pads_unsigned_pcm_to_signed_hardware_containers_without_changing_sample_values() {
        let source_u8 = [0_u8, 128, 255];
        let padded_u8 = pad_integer_samples(&source_u8, PcmSampleFormat::U8, 16)
            .expect("U8 samples should fit in a signed 16-bit container");
        let expected_u8: Vec<u8> = [-32768_i16, 0, 32512]
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        assert_eq!(padded_u8, expected_u8);

        let source_u16 = [0_u16, 32768, u16::MAX];
        let raw_u16 = source_u16
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect::<Vec<_>>();
        let padded_u16 = pad_integer_samples(&raw_u16, PcmSampleFormat::U16, 24)
            .expect("U16 samples should fit in a signed 24-bit container");
        let expected_u16: Vec<u8> = [-8_388_608_i32, 0, 8_388_352]
            .iter()
            .flat_map(|sample| {
                let bytes = sample.to_ne_bytes();
                if cfg!(target_endian = "little") {
                    bytes[..3].to_vec()
                } else {
                    bytes[1..].to_vec()
                }
            })
            .collect();
        assert_eq!(padded_u16, expected_u16);
    }

    #[test]
    fn pads_lossless_24_bit_pcm_to_a_32_bit_container() {
        let source = [-8_388_608_i32, -1, 0, 0x123456, 8_388_607];
        let raw = source
            .iter()
            .flat_map(|sample| {
                let bytes = sample.to_ne_bytes();
                if cfg!(target_endian = "little") {
                    bytes[..3].to_vec()
                } else {
                    bytes[1..].to_vec()
                }
            })
            .collect::<Vec<_>>();
        let padded = pad_integer_samples(&raw, PcmSampleFormat::S24, 32)
            .expect("S24 samples should fit in a 32-bit container");
        let expected: Vec<u8> = source
            .iter()
            .map(|sample| *sample << 8)
            .flat_map(i32::to_ne_bytes)
            .collect();
        assert_eq!(padded, expected);
    }

    #[test]
    fn native_pcm_selects_24_or_32_bit_container_padding_when_exact_format_is_unavailable() {
        let source = spec(PcmSampleFormat::S16, true);
        let (selected_24, format_24) =
            select_sample_format(source, true, |format| format == Format::s24_3())
                .expect("S16 should be padded to the supported 24-bit container");
        assert_eq!(selected_24, Format::s24_3());
        assert_eq!(format_24, SampleFormat::Padded24);

        let (selected_32, format_32) = select_sample_format(source, true, |format| {
            if cfg!(target_endian = "little") {
                format == Format::S32LE
            } else {
                format == Format::S32BE
            }
        })
        .expect("S16 should be padded to the supported 32-bit container");
        assert_eq!(
            selected_32,
            if cfg!(target_endian = "little") {
                Format::S32LE
            } else {
                Format::S32BE
            }
        );
        assert_eq!(format_32, SampleFormat::Padded32);
    }

    #[test]
    fn native_pcm_preserves_supported_lossy_decoder_format() {
        let (_, selected) =
            select_sample_format(spec(PcmSampleFormat::F32, false), true, |format| {
                format == Format::float()
            })
            .expect("supported float output should be selected");

        assert_eq!(selected, SampleFormat::Native);
    }

    #[test]
    fn native_pcm_falls_back_for_lossy_sources_when_native_format_is_unsupported() {
        let (_, selected) =
            select_sample_format(spec(PcmSampleFormat::F32, false), true, |format| {
                format == Format::s16()
            })
            .expect("lossy PCM should fall back to signed 16-bit output");

        assert_eq!(selected, SampleFormat::Signed16);
    }

    #[test]
    fn native_pcm_accepts_the_selected_signed_16_fallback_for_lossy_f32() {
        let source = spec(PcmSampleFormat::F32, false);
        let (selected_alsa, selected) =
            select_sample_format(source, true, |format| format == Format::s16())
                .expect("lossy F32 should fall back to signed 16-bit output");

        assert_eq!(selected, SampleFormat::Signed16);
        assert_eq!(selected_alsa, Format::s16());
        validate_negotiated_format(selected_alsa, Format::s16(), source.sample_format, selected)
            .expect("ALSA's accepted fallback format should pass validation");
    }

    #[test]
    fn native_pcm_rejects_a_hardware_format_different_from_the_selected_fallback() {
        let source = spec(PcmSampleFormat::F32, false);
        let (selected_alsa, selected) =
            select_sample_format(source, true, |format| format == Format::s16())
                .expect("lossy F32 should fall back to signed 16-bit output");

        let result = validate_negotiated_format(
            selected_alsa,
            Format::float(),
            source.sample_format,
            selected,
        );

        assert!(result.is_err());
    }

    #[test]
    fn native_pcm_falls_back_when_lossless_native_format_is_unsupported() {
        let source = spec(PcmSampleFormat::S24, true);
        let (selected_alsa, selected) =
            select_sample_format(source, true, |format| format == Format::float())
                .expect("Native PCM should fall back when the exact format is unsupported");

        assert_eq!(selected, SampleFormat::Float32);
        assert_eq!(selected_alsa, Format::float());
    }

    #[test]
    fn normal_mode_prefers_float_then_uses_signed_16_bit_fallback() {
        let (_, float) = select_sample_format(spec(PcmSampleFormat::F32, false), false, |format| {
            format == Format::float() || format == Format::s16()
        })
        .expect("float output should be selected");
        assert_eq!(float, SampleFormat::Float32);

        let (_, signed_16) =
            select_sample_format(spec(PcmSampleFormat::F32, false), false, |format| {
                format == Format::s16()
            })
            .expect("signed 16-bit output should be selected");
        assert_eq!(signed_16, SampleFormat::Signed16);
    }

    #[test]
    fn changing_only_lossless_source_flag_reuses_a_padded_alsa_format() {
        let lossless = spec(PcmSampleFormat::S16, true);
        let lossy = spec(PcmSampleFormat::S16, false);

        assert!(same_hardware_spec(
            lossless,
            lossy,
            true,
            Some(SampleFormat::Padded24),
        ));
    }

    #[test]
    fn changing_only_lossless_source_flag_reuses_a_native_alsa_format() {
        let lossless = spec(PcmSampleFormat::S16, true);
        let lossy = spec(PcmSampleFormat::S16, false);

        assert!(same_hardware_spec(
            lossless,
            lossy,
            true,
            Some(SampleFormat::Native),
        ));
    }

    #[test]
    fn switching_from_lossy_fallback_to_lossless_reconfigures_alsa() {
        let lossless = spec(PcmSampleFormat::S32, true);
        let lossy = spec(PcmSampleFormat::S32, false);

        assert!(!same_hardware_spec(
            lossy,
            lossless,
            true,
            Some(SampleFormat::Signed16),
        ));
        assert!(!same_hardware_spec(
            lossy,
            lossless,
            true,
            Some(SampleFormat::Float32),
        ));
    }

    #[test]
    fn native_pcm_reconfigures_when_source_sample_format_changes() {
        let signed_16 = spec(PcmSampleFormat::S16, true);
        let float_32 = spec(PcmSampleFormat::F32, false);

        assert!(!same_hardware_spec(
            signed_16,
            float_32,
            true,
            Some(SampleFormat::Native),
        ));
    }

    #[test]
    fn normal_mode_reuses_alsa_pcm_when_only_source_format_changes() {
        let signed_16 = spec(PcmSampleFormat::S16, true);
        let float_32 = spec(PcmSampleFormat::F32, false);

        assert!(same_hardware_spec(
            signed_16,
            float_32,
            false,
            Some(SampleFormat::Signed16),
        ));
    }
}
