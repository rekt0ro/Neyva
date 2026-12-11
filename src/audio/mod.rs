mod buffer;
mod decoder;
mod engine;
mod output;
mod queue;
mod source_quality;
mod visualizer;

#[cfg(feature = "pipewire-output")]
#[path = "output/pipewire.rs"]
mod output_pipewire;

#[cfg(feature = "alsa-direct")]
#[path = "output/alsa_direct.rs"]
mod output_alsa;

pub use decoder::{PcmBlock, PcmChannelPosition, PcmSampleFormat, PcmSpec, TrackDecoder};
pub use engine::{AudioEngine, PlaybackQueueState, PlaybackSnapshot, PlaybackStatus};
pub const VISUALIZER_BANDS: usize = 32;
pub use output::{
    AudioBackendKind, AudioOutput, AudioOutputConfig, AudioOutputDevice, AudioOutputState,
    AudioOutputStatus, PipeWireGraphRateStatus, VisualizerSink, available_audio_output_devices,
};
pub use queue::{PlaybackQueue, RepeatMode};
#[allow(unused_imports)]
pub(crate) use source_quality::clear_source_quality_cache;
pub use source_quality::{
    SourceQualityReport, SourceQualityVerdict, analyze_source_quality,
    analyze_source_quality_cancellable,
};

#[cfg(all(feature = "alsa-direct", feature = "pipewire-output"))]
#[path = "output/auto.rs"]
mod output_auto;
