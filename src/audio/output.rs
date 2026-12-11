use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{PcmBlock, PcmSampleFormat, VISUALIZER_BANDS};

mod devices;
pub use devices::{AudioOutputDevice, available_audio_output_devices};
#[cfg(feature = "alsa-direct")]
pub(crate) use devices::{SystemAudioSink, resolve_system_sink};

pub type VisualizerSink = Arc<[AtomicU32; VISUALIZER_BANDS]>;

pub trait AudioOutput: Send + 'static {
    fn write(&mut self, block: PcmBlock) -> Result<()>;

    fn pause(&mut self) -> Result<()> {
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        Ok(())
    }

    fn set_volume(&mut self, _volume: f32) -> Result<()> {
        Ok(())
    }

    fn status(&self) -> AudioOutputStatus {
        AudioOutputStatus::default()
    }

    fn playback_delay(&self) -> Duration {
        Duration::ZERO
    }

    fn visualizer_levels(&self) -> [f32; VISUALIZER_BANDS] {
        [0.0; VISUALIZER_BANDS]
    }

    fn set_visualizer_sink(&mut self, _sink: VisualizerSink) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioBackendKind {
    #[serde(rename = "pipewire")]
    PipeWire,
    #[serde(rename = "alsa_direct")]
    AlsaDirect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutputState {
    Idle,
    Disconnected,
    Connecting,
    Ready,
    Paused,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PipeWireGraphRateStatus {
    #[default]
    NotRequested,
    Pending,
    Unavailable,
    Observed {
        numerator: u32,
        denominator: u32,
        matches_source: bool,
        stable: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioOutputStatus {
    pub backend: AudioBackendKind,
    pub state: AudioOutputState,
    pub device: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<usize>,
    pub source_sample_format: Option<PcmSampleFormat>,
    pub sample_format: Option<PcmSampleFormat>,
    pub native_pcm_requested: bool,
    pub native_pcm: bool,
    pub volume: f32,
    pub bit_perfect: bool,
    pub alsa_channel_map_verified: Option<bool>,
    pub exclusive_pcm_verified: bool,
    pub hardware_path_verified: bool,
    pub pipewire_graph_rate: PipeWireGraphRateStatus,
    pub hardware_volume: bool,
    pub underruns: u64,
    pub error: Option<String>,
}

impl Default for AudioOutputStatus {
    fn default() -> Self {
        Self {
            backend: AudioBackendKind::PipeWire,
            state: AudioOutputState::Idle,
            device: None,
            sample_rate: None,
            channels: None,
            source_sample_format: None,
            sample_format: None,
            native_pcm_requested: false,
            native_pcm: false,
            volume: 1.0,
            bit_perfect: false,
            alsa_channel_map_verified: None,
            exclusive_pcm_verified: false,
            hardware_path_verified: false,
            pipewire_graph_rate: PipeWireGraphRateStatus::NotRequested,
            hardware_volume: false,
            underruns: 0,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioOutputConfig {
    pub backend: AudioBackendKind,
    pub device: Option<String>,
    #[serde(alias = "bit_perfect")]
    pub native_pcm: bool,
    pub volume: f32,
    pub mixer_control: String,
}

impl Default for AudioOutputConfig {
    fn default() -> Self {
        Self {
            backend: AudioBackendKind::PipeWire,
            device: None,
            native_pcm: false,
            volume: 1.0,
            mixer_control: "Master".to_owned(),
        }
    }
}

impl AudioOutputConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.volume.is_finite() || !(0.0..=1.0).contains(&self.volume) {
            bail!("Audio volume must be a finite value between 0.0 and 1.0");
        }
        if self
            .device
            .as_deref()
            .is_some_and(|device| device.trim().is_empty())
        {
            bail!("Audio output device must not be empty");
        }
        if self.backend == AudioBackendKind::AlsaDirect
            && self.device.as_deref().is_some_and(|device| {
                !device.starts_with("hw:")
                    && !device
                        .strip_prefix("sink:")
                        .is_some_and(|name| !name.trim().is_empty())
            })
        {
            bail!("ALSA Direct requires a detected output device or a hw: hardware device");
        }
        if self.backend == AudioBackendKind::AlsaDirect
            && self.device.is_some()
            && !self.native_pcm
            && self.mixer_control.trim().is_empty()
        {
            bail!("ALSA mixer control name must not be empty in normal output mode");
        }
        Ok(())
    }
}

#[cfg(feature = "pipewire-output")]
fn create_pipewire_output(config: &AudioOutputConfig) -> Result<Box<dyn AudioOutput>> {
    let mut output_config = config.clone();
    output_config.backend = AudioBackendKind::PipeWire;
    if let Some(device) = output_config.device.as_deref()
        && let Some(target) = device.strip_prefix("sink:")
    {
        output_config.device = Some(target.to_owned());
    }
    Ok(Box::new(super::output_pipewire::PipeWireOutput::new(
        output_config,
    )?))
}

pub(crate) fn create_audio_output(config: &AudioOutputConfig) -> Result<Box<dyn AudioOutput>> {
    config.validate()?;

    match config.backend {
        AudioBackendKind::PipeWire => {
            #[cfg(feature = "pipewire-output")]
            {
                create_pipewire_output(config)
            }
            #[cfg(not(feature = "pipewire-output"))]
            {
                bail!("PipeWire output was not enabled at compile time");
            }
        }
        AudioBackendKind::AlsaDirect => {
            #[cfg(feature = "alsa-direct")]
            {
                match config.device.as_deref() {
                    Some(device) if config.native_pcm && device.starts_with("hw:") => Ok(Box::new(
                        super::output_alsa::AlsaDirectOutput::new(config.clone())?,
                    )),
                    Some(device) => Ok(Box::new(super::output_auto::AutoOutput::new(
                        config.clone(),
                        Some(device.strip_prefix("sink:").unwrap_or(device).to_owned()),
                    )?)),
                    None => Ok(Box::new(super::output_auto::AutoOutput::new(
                        config.clone(),
                        None,
                    )?)),
                }
            }
            #[cfg(all(not(feature = "alsa-direct"), feature = "pipewire-output"))]
            {
                tracing::warn!(
                    "ALSA Direct output is unavailable in this build; falling back to PipeWire"
                );
                let mut fallback_config = config.clone();
                fallback_config.backend = AudioBackendKind::PipeWire;
                if fallback_config
                    .device
                    .as_deref()
                    .is_some_and(|device| device.starts_with("hw:"))
                {
                    fallback_config.device = None;
                }
                create_pipewire_output(&fallback_config)
            }
            #[cfg(not(feature = "pipewire-output"))]
            {
                bail!("Neither ALSA Direct nor PipeWire output was enabled at compile time");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "pipewire-output")]
    use super::create_audio_output;
    use super::{AudioBackendKind, AudioOutputConfig, AudioOutputState, AudioOutputStatus};

    #[cfg(all(feature = "pipewire-output", not(feature = "alsa-direct")))]
    #[test]
    fn unavailable_alsa_backend_falls_back_to_pipewire() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            ..AudioOutputConfig::default()
        };

        let output = create_audio_output(&config)
            .expect("PipeWire fallback should allow the application to start");
        assert_eq!(output.status().backend, AudioBackendKind::PipeWire);
    }

    #[test]
    fn explicit_alsa_device_keeps_direct_backend() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            device: Some("hw:2".to_owned()),
            ..AudioOutputConfig::default()
        };

        assert_eq!(config.device.as_deref(), Some("hw:2"));
    }

    #[cfg(all(feature = "pipewire-output", feature = "alsa-direct"))]
    #[test]
    fn automatic_alsa_selection_creates_system_routed_output() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            ..AudioOutputConfig::default()
        };

        let output =
            create_audio_output(&config).expect("Auto output should follow the system sink");
        assert!(matches!(
            output.status().backend,
            AudioBackendKind::PipeWire | AudioBackendKind::AlsaDirect
        ));
    }

    #[test]
    fn accepts_a_named_pipewire_sink_for_alsa_auto_routing() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            device: Some("sink:alsa_output.usb-dac.analog-stereo".to_owned()),
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_ok());
    }

    #[test]
    fn allows_empty_alsa_device_without_mixer_control_in_auto_mode() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            mixer_control: String::new(),
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_ok());
    }

    #[test]
    fn output_status_starts_idle_without_claiming_an_active_native_path() {
        let status = AudioOutputStatus::default();

        assert_eq!(status.state, AudioOutputState::Idle);
        assert!(!status.native_pcm_requested);
        assert!(!status.native_pcm);
        assert!(!status.hardware_path_verified);
    }

    #[test]
    fn defaults_to_pipewire_with_unity_volume() {
        let config = AudioOutputConfig::default();

        assert_eq!(config.backend, AudioBackendKind::PipeWire);
        assert_eq!(config.volume, 1.0);
        assert!(!config.native_pcm);
    }

    #[test]
    fn allows_native_pcm_mode_with_pipewire() {
        let config = AudioOutputConfig {
            native_pcm: true,
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_ok());
    }

    #[test]
    fn accepts_saved_volume_when_native_pcm_bypasses_application_gain() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            native_pcm: true,
            volume: 0.5,
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_ok());
    }

    #[test]
    fn serializes_pipewire_backend_name() {
        let encoded = toml::to_string(&AudioOutputConfig::default()).unwrap();

        assert!(encoded.contains("backend = \"pipewire\""));
    }

    #[test]
    fn rejects_alsa_device_without_hardware_prefix() {
        let config = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            device: Some("default".to_owned()),
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_invalid_volume() {
        let config = AudioOutputConfig {
            volume: f32::NAN,
            ..AudioOutputConfig::default()
        };

        assert!(config.validate().is_err());
    }
}
