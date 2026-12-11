use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use libspa_sys as spa_sys;
use pipewire as pw;
use pw::spa::pod::Pod;
use pw::{
    properties::{PropertiesBox, properties},
    spa,
};
use rtrb::{Consumer, Producer, RingBuffer};

use super::output::{
    AudioBackendKind, AudioOutput, AudioOutputConfig, AudioOutputState, AudioOutputStatus,
    PipeWireGraphRateStatus, VisualizerSink,
};
use super::visualizer::VisualizerAnalyzer;
use super::{PcmBlock, PcmChannelPosition, PcmSampleFormat, PcmSpec, VISUALIZER_BANDS};

const RING_CAPACITY_FRAMES: usize = 16_384;
const VISUALIZER_RING_CAPACITY: usize = 16_384;
const VISUALIZER_BATCH_SAMPLES: usize = 256;
const PIPEWIRE_TARGET_LATENCY_FRAMES: usize = 512;

fn can_reuse_pipewire_session(state: AudioOutputState, drained: bool) -> bool {
    !drained
        && !matches!(
            state,
            AudioOutputState::Failed | AudioOutputState::Disconnected
        )
}

fn should_reconnect_pipewire_after_write_error(state: AudioOutputState) -> bool {
    matches!(
        state,
        AudioOutputState::Failed | AudioOutputState::Disconnected
    )
}

fn should_fallback_after_exclusive_session(state: AudioOutputState, drained: bool) -> bool {
    !drained
        && matches!(
            state,
            AudioOutputState::Failed | AudioOutputState::Disconnected
        )
}

fn should_attempt_pipewire_exclusive_native_pcm(native_pcm: bool) -> bool {
    native_pcm
}

fn pipewire_graph_rate_matches(
    graph_rate_num: u32,
    graph_rate_denom: u32,
    expected_rate: u32,
) -> bool {
    graph_rate_num > 0
        && graph_rate_denom > 0
        && expected_rate > 0
        && u64::from(graph_rate_denom) == u64::from(graph_rate_num) * u64::from(expected_rate)
}

fn pipewire_bit_perfect_is_verified(
    exclusive_pcm_verified: bool,
    hardware_path_verified: bool,
    source_codec_is_lossless: bool,
) -> bool {
    exclusive_pcm_verified && hardware_path_verified && source_codec_is_lossless
}

#[derive(Default)]
struct PipeWireHardwarePathMonitor {
    verified: AtomicBool,
}

impl PipeWireHardwarePathMonitor {
    fn is_verified(&self) -> bool {
        self.verified.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct PipeWireHardwareNodeStatus {
    passthrough: AtomicBool,
}

struct PipeWireNodeWatch {
    _node: pw::node::Node,
    _listener: pw::node::NodeListener,
    status: Arc<PipeWireHardwareNodeStatus>,
}

#[derive(Default)]
struct PipeWireHardwarePortStatus {
    node_id: u32,
    is_input: bool,
    format_matches: AtomicBool,
}

struct PipeWirePortWatch {
    _port: pw::port::Port,
    _listener: pw::port::PortListener,
    status: Arc<PipeWireHardwarePortStatus>,
}

#[derive(Default)]
struct PipeWireRegistryState {
    nodes: HashMap<u32, PipeWireNodeWatch>,
    ports: HashMap<u32, PipeWirePortWatch>,
    links: HashMap<u32, (u32, u32)>,
}

fn pipewire_port_config_values_are_passthrough(direction: Option<u32>, mode: Option<u32>) -> bool {
    direction == Some(spa_sys::SPA_DIRECTION_INPUT)
        && mode == Some(spa_sys::SPA_PARAM_PORT_CONFIG_MODE_passthrough)
}

fn pipewire_port_config_is_passthrough(param: &Pod) -> bool {
    let Ok(object) = param.as_object() else {
        return false;
    };
    let direction = object
        .find_prop(spa::utils::Id(spa_sys::SPA_PARAM_PORT_CONFIG_direction))
        .and_then(|property| property.value().get_id().ok())
        .map(|value| value.0);
    let mode = object
        .find_prop(spa::utils::Id(spa_sys::SPA_PARAM_PORT_CONFIG_mode))
        .and_then(|property| property.value().get_id().ok())
        .map(|value| value.0);
    pipewire_port_config_values_are_passthrough(direction, mode)
}

fn pipewire_port_format_matches(param: &Pod, spec: PcmSpec, expected_positions: &[u32]) -> bool {
    let mut actual = spa::param::audio::AudioInfoRaw::new();
    if actual.parse(param).is_err() {
        return false;
    }

    let channels = actual.channels() as usize;
    let positions = actual.position();
    actual.rate() == spec.sample_rate
        && actual.format() == pipewire_audio_format(spec.sample_format)
        && channels == spec.channels
        && channels <= expected_positions.len()
        && channels <= positions.len()
        && positions[..channels] == expected_positions[..channels]
}

fn is_pipewire_alsa_audio_sink(properties: &PropertiesBox) -> bool {
    properties.get("media.class") == Some("Audio/Sink")
        && properties.get("device.api") == Some("alsa")
        && properties
            .get("node.name")
            .is_some_and(|name| name.starts_with("alsa_output."))
        && properties.get("api.alsa.path").is_some()
}

fn pipewire_sink_has_single_matching_input_port<'a>(
    ports: impl Iterator<Item = &'a PipeWireHardwarePortStatus>,
    sink_node_id: u32,
) -> bool {
    let mut matching_port = None;
    for port in ports.filter(|port| port.node_id == sink_node_id && port.is_input) {
        if matching_port.is_some() {
            return false;
        }
        matching_port = Some(port.format_matches.load(Ordering::Acquire));
    }
    matching_port.unwrap_or(false)
}

fn pipewire_exclusive_hardware_sink_target(
    links: &HashMap<u32, (u32, u32)>,
    stream_node_id: u32,
) -> Option<u32> {
    if stream_node_id == 0 || stream_node_id == u32::MAX {
        return None;
    }
    let mut sink_ids = links
        .values()
        .filter(|(output_node, _)| *output_node == stream_node_id)
        .map(|(_, input_node)| *input_node)
        .collect::<Vec<_>>();
    sink_ids.sort_unstable();
    sink_ids.dedup();
    let [sink_id] = sink_ids.as_slice() else {
        return None;
    };
    let has_other_streams = links
        .values()
        .any(|(output_node, input_node)| input_node == sink_id && *output_node != stream_node_id);
    (!has_other_streams).then_some(*sink_id)
}

fn update_pipewire_hardware_path(
    state: &PipeWireRegistryState,
    stream_node_id: u32,
    monitor: &PipeWireHardwarePathMonitor,
) {
    let verified = pipewire_exclusive_hardware_sink_target(&state.links, stream_node_id)
        .is_some_and(|sink_id| {
            state.nodes.get(&sink_id).is_some_and(|node| {
                node.status.passthrough.load(Ordering::Acquire)
                    && pipewire_sink_has_single_matching_input_port(
                        state.ports.values().map(|port| port.status.as_ref()),
                        sink_id,
                    )
            })
        });
    monitor.verified.store(verified, Ordering::Release);
}

const GRAPH_RATE_PENDING: u32 = 0;
const GRAPH_RATE_UNAVAILABLE: u32 = 1;
const GRAPH_RATE_MATCHED: u32 = 2;
const GRAPH_RATE_MISMATCHED: u32 = 3;
const GRAPH_RATE_STABLE_SAMPLE_COUNT: u32 = 3;

#[derive(Default)]
struct GraphRateMonitor {
    generation: AtomicU64,
    streaming: AtomicBool,
    sequence: AtomicU32,
    sample_generation: AtomicU64,
    state: AtomicU32,
    numerator: AtomicU32,
    denominator: AtomicU32,
    consecutive_matches: AtomicU32,
}

impl GraphRateMonitor {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn start_streaming(&self) {
        self.streaming.store(true, Ordering::Release);
    }

    fn stop_streaming(&self) {
        self.streaming.store(false, Ordering::Release);
        self.invalidate();
    }

    fn streaming_generation(&self) -> Option<u64> {
        if !self.streaming.load(Ordering::Acquire) {
            return None;
        }

        let generation = self.generation();
        (self.streaming.load(Ordering::Acquire) && self.generation() == generation)
            .then_some(generation)
    }

    fn report_unavailable(&self, generation: u64) {
        if self.generation.load(Ordering::Acquire) != generation {
            return;
        }

        self.sequence.fetch_add(1, Ordering::AcqRel);
        self.state.store(GRAPH_RATE_UNAVAILABLE, Ordering::Relaxed);
        self.numerator.store(0, Ordering::Relaxed);
        self.denominator.store(0, Ordering::Relaxed);
        self.consecutive_matches.store(0, Ordering::Relaxed);
        self.sample_generation.store(generation, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }

    fn report(&self, generation: u64, numerator: u32, denominator: u32, expected_rate: u32) {
        if self.generation.load(Ordering::Acquire) != generation {
            return;
        }
        if numerator == 0 || denominator == 0 {
            self.report_unavailable(generation);
            return;
        }

        let previous_generation = self.sample_generation.load(Ordering::Relaxed);
        let previous_state = self.state.load(Ordering::Relaxed);
        let previous_numerator = self.numerator.load(Ordering::Relaxed);
        let previous_denominator = self.denominator.load(Ordering::Relaxed);
        let matches_source = pipewire_graph_rate_matches(numerator, denominator, expected_rate);
        let consecutive_matches = if matches_source {
            if previous_generation == generation
                && previous_state == GRAPH_RATE_MATCHED
                && previous_numerator == numerator
                && previous_denominator == denominator
            {
                self.consecutive_matches
                    .load(Ordering::Relaxed)
                    .saturating_add(1)
            } else {
                1
            }
        } else {
            0
        };

        self.sequence.fetch_add(1, Ordering::AcqRel);
        self.numerator.store(numerator, Ordering::Relaxed);
        self.denominator.store(denominator, Ordering::Relaxed);
        self.consecutive_matches
            .store(consecutive_matches, Ordering::Relaxed);
        self.state.store(
            if matches_source {
                GRAPH_RATE_MATCHED
            } else {
                GRAPH_RATE_MISMATCHED
            },
            Ordering::Relaxed,
        );
        self.sample_generation.store(generation, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }

    fn snapshot(&self, requested: bool) -> PipeWireGraphRateStatus {
        if !requested {
            return PipeWireGraphRateStatus::NotRequested;
        }

        let generation = self.generation.load(Ordering::Acquire);
        let sequence = self.sequence.load(Ordering::Acquire);
        if sequence & 1 != 0 {
            return PipeWireGraphRateStatus::Pending;
        }

        let sample_generation = self.sample_generation.load(Ordering::Relaxed);
        let state = self.state.load(Ordering::Relaxed);
        let numerator = self.numerator.load(Ordering::Relaxed);
        let denominator = self.denominator.load(Ordering::Relaxed);
        let consecutive_matches = self.consecutive_matches.load(Ordering::Relaxed);
        let confirmed_sequence = self.sequence.load(Ordering::Acquire);
        let confirmed_generation = self.generation.load(Ordering::Acquire);
        if sequence != confirmed_sequence
            || confirmed_sequence & 1 != 0
            || generation != confirmed_generation
            || sample_generation != confirmed_generation
        {
            return PipeWireGraphRateStatus::Pending;
        }

        match state {
            GRAPH_RATE_PENDING => PipeWireGraphRateStatus::Pending,
            GRAPH_RATE_UNAVAILABLE => PipeWireGraphRateStatus::Unavailable,
            GRAPH_RATE_MATCHED | GRAPH_RATE_MISMATCHED => {
                let matches_source = state == GRAPH_RATE_MATCHED;
                PipeWireGraphRateStatus::Observed {
                    numerator,
                    denominator,
                    matches_source,
                    stable: matches_source && consecutive_matches >= GRAPH_RATE_STABLE_SAMPLE_COUNT,
                }
            }
            _ => PipeWireGraphRateStatus::Pending,
        }
    }
}

fn pipewire_exclusive_pcm_is_verified(
    status: &AudioOutputStatus,
    spec: PcmSpec,
    native_pcm: bool,
    exclusive_native_pcm_requested: bool,
    graph_rate: PipeWireGraphRateStatus,
) -> bool {
    native_pcm
        && exclusive_native_pcm_requested
        && matches!(
            graph_rate,
            PipeWireGraphRateStatus::Observed {
                matches_source: true,
                stable: true,
                ..
            }
        )
        && status.native_pcm
        && matches!(
            status.state,
            AudioOutputState::Ready | AudioOutputState::Paused
        )
        && status.sample_rate == Some(spec.sample_rate)
        && status.channels == Some(spec.channels)
        && status.sample_format == Some(spec.sample_format)
}

fn pipewire_stream_flags(exclusive_native_pcm_requested: bool) -> pw::stream::StreamFlags {
    let flags = pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS;
    if exclusive_native_pcm_requested {
        flags | pw::stream::StreamFlags::NO_CONVERT | pw::stream::StreamFlags::EXCLUSIVE
    } else {
        flags
    }
}

fn pipewire_channel_positions(spec: PcmSpec) -> Result<[u32; spa::param::audio::MAX_CHANNELS]> {
    let channel_positions = spec.channel_positions().ok_or_else(|| {
        anyhow!(
            "Unsupported or inconsistent PipeWire channel layout: {} channels, mask {:?}",
            spec.channels,
            spec.channel_mask
        )
    })?;
    let mut positions = [0; spa::param::audio::MAX_CHANNELS];
    if channel_positions.len() > positions.len() {
        bail!(
            "PipeWire channel layout exceeds the supported {} positions",
            positions.len()
        );
    }

    for (output, position) in positions.iter_mut().zip(channel_positions) {
        *output = match position {
            PcmChannelPosition::Mono => spa_sys::SPA_AUDIO_CHANNEL_MONO,
            PcmChannelPosition::FrontLeft => spa_sys::SPA_AUDIO_CHANNEL_FL,
            PcmChannelPosition::FrontRight => spa_sys::SPA_AUDIO_CHANNEL_FR,
            PcmChannelPosition::FrontCenter => spa_sys::SPA_AUDIO_CHANNEL_FC,
            PcmChannelPosition::Lfe => spa_sys::SPA_AUDIO_CHANNEL_LFE,
            PcmChannelPosition::RearLeft => spa_sys::SPA_AUDIO_CHANNEL_RL,
            PcmChannelPosition::RearRight => spa_sys::SPA_AUDIO_CHANNEL_RR,
            PcmChannelPosition::FrontLeftCenter => spa_sys::SPA_AUDIO_CHANNEL_FLC,
            PcmChannelPosition::FrontRightCenter => spa_sys::SPA_AUDIO_CHANNEL_FRC,
            PcmChannelPosition::RearCenter => spa_sys::SPA_AUDIO_CHANNEL_RC,
            PcmChannelPosition::SideLeft => spa_sys::SPA_AUDIO_CHANNEL_SL,
            PcmChannelPosition::SideRight => spa_sys::SPA_AUDIO_CHANNEL_SR,
            PcmChannelPosition::TopCenter => spa_sys::SPA_AUDIO_CHANNEL_TC,
            PcmChannelPosition::TopFrontLeft => spa_sys::SPA_AUDIO_CHANNEL_TFL,
            PcmChannelPosition::TopFrontCenter => spa_sys::SPA_AUDIO_CHANNEL_TFC,
            PcmChannelPosition::TopFrontRight => spa_sys::SPA_AUDIO_CHANNEL_TFR,
            PcmChannelPosition::TopRearLeft => spa_sys::SPA_AUDIO_CHANNEL_TRL,
            PcmChannelPosition::TopRearCenter => spa_sys::SPA_AUDIO_CHANNEL_TRC,
            PcmChannelPosition::TopRearRight => spa_sys::SPA_AUDIO_CHANNEL_TRR,
        };
    }

    Ok(positions)
}

type ReadySender = mpsc::SyncSender<Result<(), String>>;
type ReadyState = Arc<Mutex<Option<ReadySender>>>;

enum Command {
    Flush(mpsc::SyncSender<Result<(), String>>),
    Drain(mpsc::SyncSender<Result<(), String>>),
    Resume(mpsc::SyncSender<Result<(), String>>),
    Shutdown,
}

#[derive(Default)]
struct VisualizerDiagnostics {
    input_samples: AtomicU64,
    dropped_samples: AtomicU64,
    callbacks: AtomicU64,
    requested_frames: AtomicU64,
    written_frames: AtomicU64,
    max_available_frames: AtomicU64,
    max_requested_frames: AtomicU64,
    max_written_frames: AtomicU64,
}

struct ProcessData {
    consumer: Consumer<u64>,
    native_sample_format: Option<PcmSampleFormat>,
    paused: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    underruns: Arc<AtomicU64>,
    flush_requested: Arc<AtomicBool>,
    flush_complete: Arc<AtomicBool>,
    visualizer_samples: Producer<f32>,
    visualizer_reset: Arc<AtomicBool>,
    visualizer_diagnostics: Arc<VisualizerDiagnostics>,
    graph_rate: Arc<GraphRateMonitor>,
    expected_graph_rate: u32,
    exclusive_native_pcm_requested: bool,
}

pub struct PipeWireOutput {
    config: AudioOutputConfig,
    session: Option<PipeWireSession>,
    volume: f32,
    status: AudioOutputStatus,
    visualizer_sink: VisualizerSink,
    exclusive_native_fallback: bool,
    exclusive_native_fallback_spec: Option<PcmSpec>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PipeWireVerificationLogState {
    exclusive_pcm_verified: bool,
    hardware_path_verified: bool,
    graph_rate: PipeWireGraphRateStatus,
}

struct PipeWireSession {
    producer: Producer<u64>,
    ring_capacity_samples: usize,
    native_pcm: bool,
    exclusive_native_pcm_requested: bool,
    sender: pw::channel::Sender<Command>,
    worker: Option<JoinHandle<()>>,
    visualizer_worker: Option<JoinHandle<()>>,
    visualizer_stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    underruns: Arc<AtomicU64>,
    flush_requested: Arc<AtomicBool>,
    flush_complete: Arc<AtomicBool>,
    status: Arc<Mutex<AudioOutputStatus>>,
    spec: PcmSpec,
    graph_rate: Arc<GraphRateMonitor>,
    hardware_path: Arc<PipeWireHardwarePathMonitor>,
    verification_log: Mutex<Option<PipeWireVerificationLogState>>,
    drained: bool,
}

impl PipeWireOutput {
    pub fn new(config: AudioOutputConfig) -> Result<Self> {
        config.validate()?;

        let volume = if config.native_pcm {
            1.0
        } else {
            config.volume
        };
        Ok(Self {
            status: AudioOutputStatus {
                backend: AudioBackendKind::PipeWire,
                volume,
                native_pcm_requested: config.native_pcm,
                ..AudioOutputStatus::default()
            },
            volume,
            config,
            session: None,
            visualizer_sink: Arc::new(std::array::from_fn(|_| AtomicU32::new(0.0_f32.to_bits()))),
            exclusive_native_fallback: false,
            exclusive_native_fallback_spec: None,
        })
    }

    fn record_error(&mut self, error: &anyhow::Error) {
        let message = format!("{error:#}");
        self.status.state = AudioOutputState::Failed;
        self.status.error = Some(message.clone());
        if let Some(session) = self.session.as_ref() {
            let mut status = session
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            status.state = AudioOutputState::Failed;
            status.error = Some(message);
        }
    }

    fn ensure_session(&mut self, spec: PcmSpec) -> Result<()> {
        if self.exclusive_native_fallback_spec != Some(spec) {
            self.exclusive_native_fallback_spec = Some(spec);
            self.exclusive_native_fallback = false;
        }

        if let Some(session) = self.session.as_ref() {
            let state = session.status().state;
            if session.spec == spec
                && session.exclusive_native_pcm_requested
                && should_fallback_after_exclusive_session(state, session.drained)
            {
                self.exclusive_native_fallback = true;
            }
        }

        let exclusive_native_pcm_requested =
            should_attempt_pipewire_exclusive_native_pcm(self.config.native_pcm)
                && !self.exclusive_native_fallback;
        if self.session.as_ref().is_some_and(|session| {
            session.spec == spec
                && session.native_pcm == self.config.native_pcm
                && session.exclusive_native_pcm_requested == exclusive_native_pcm_requested
                && can_reuse_pipewire_session(session.status().state, session.drained)
        }) {
            return Ok(());
        }

        if let Some(mut previous) = self.session.take() {
            let previous_state = previous.status().state;
            if !previous.drained
                && !matches!(
                    previous_state,
                    AudioOutputState::Failed | AudioOutputState::Disconnected
                )
            {
                previous.drain()?;
            }
            previous.shutdown();
        }

        let session = match PipeWireSession::new(
            spec,
            self.config.device.clone(),
            self.volume,
            self.config.native_pcm,
            exclusive_native_pcm_requested,
            Arc::clone(&self.visualizer_sink),
        ) {
            Ok(session) => session,
            Err(error) if exclusive_native_pcm_requested => {
                tracing::warn!(
                    %error,
                    sample_rate = spec.sample_rate,
                    channels = spec.channels,
                    "PipeWire could not provide exclusive Native PCM output; falling back to regular Native PCM"
                );
                self.exclusive_native_fallback = true;
                PipeWireSession::new(
                    spec,
                    self.config.device.clone(),
                    self.volume,
                    self.config.native_pcm,
                    false,
                    Arc::clone(&self.visualizer_sink),
                )
                .context("Failed to initialize PipeWire Native PCM fallback")?
            }
            Err(error) => return Err(error),
        };
        self.status = session.status();
        self.session = Some(session);
        Ok(())
    }
}

impl AudioOutput for PipeWireOutput {
    fn write(&mut self, block: PcmBlock) -> Result<()> {
        if let Err(error) = self.ensure_session(block.spec()) {
            self.record_error(&error);
            return Err(error);
        }

        let result = self
            .session
            .as_mut()
            .context("PipeWire session was not initialized")?
            .write(&block);
        if let Err(error) = result {
            let exclusive_session = self
                .session
                .as_ref()
                .is_some_and(|session| session.exclusive_native_pcm_requested);
            if !exclusive_session {
                let state = self
                    .session
                    .as_ref()
                    .map_or(AudioOutputState::Failed, |session| session.status().state);
                if should_reconnect_pipewire_after_write_error(state) {
                    tracing::warn!(
                        %error,
                        state = ?state,
                        sample_rate = block.spec().sample_rate,
                        channels = block.spec().channels,
                        "PipeWire output became unavailable during playback; recreating the stream"
                    );
                    if let Err(reconnect_error) = self.ensure_session(block.spec()) {
                        let combined_error = anyhow::anyhow!(
                            "PipeWire write failed: {error:#}; reconnect failed: {reconnect_error:#}"
                        );
                        self.record_error(&combined_error);
                        return Err(combined_error);
                    }
                    tracing::warn!(
                        in_flight_frames = block.frames(),
                        sample_rate = block.spec().sample_rate,
                        channels = block.spec().channels,
                        "PipeWire stream reconnected; discarded the in-flight PCM block instead of replaying potentially queued samples"
                    );
                    return Ok(());
                }
                self.record_error(&error);
                return Err(error);
            }

            let state = self
                .session
                .as_ref()
                .map_or(AudioOutputState::Failed, |session| session.status().state);
            if !should_fallback_after_exclusive_session(state, false) {
                self.record_error(&error);
                return Err(error);
            }

            tracing::warn!(
                %error,
                state = ?state,
                sample_rate = block.spec().sample_rate,
                channels = block.spec().channels,
                in_flight_frames = block.frames(),
                "PipeWire exclusive output was interrupted; switching to Native PCM and discarding the in-flight block"
            );
            self.exclusive_native_fallback = true;
            if let Some(mut session) = self.session.take() {
                session.shutdown();
            }
            if let Err(fallback_error) = self.ensure_session(block.spec()) {
                self.record_error(&fallback_error);
                return Err(fallback_error.context("Failed to switch to PipeWire Native PCM"));
            }
            return Ok(());
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        if let Some(session) = self.session.as_ref() {
            session.paused.store(true, Ordering::Release);
            self.status = session.status();
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        let result = (|| {
            let restart_spec = self.session.as_ref().and_then(|session| {
                (!can_reuse_pipewire_session(session.status().state, session.drained))
                    .then_some(session.spec)
            });
            if let Some(spec) = restart_spec {
                self.ensure_session(spec)?;
            }

            if let Some(session) = self.session.as_mut() {
                session.resume()?;
                self.status = session.status();
            }
            Ok(())
        })();
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn flush(&mut self) -> Result<()> {
        let result = if let Some(session) = self.session.as_mut() {
            let result = session.flush();
            if result.is_ok() {
                self.status = session.status();
            }
            result
        } else {
            Ok(())
        };
        if result.is_ok() {
            self.exclusive_native_fallback = false;
            self.exclusive_native_fallback_spec = None;
        }
        if let Err(error) = &result {
            self.record_error(error);
        }
        result
    }

    fn drain(&mut self) -> Result<()> {
        let result = if let Some(session) = self.session.as_mut() {
            let result = session.drain();
            if result.is_ok() {
                self.status = session.status();
            }
            result
        } else {
            Ok(())
        };
        if result.is_ok() {
            self.exclusive_native_fallback = false;
            self.exclusive_native_fallback_spec = None;
        }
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

        self.volume = volume;
        if let Some(session) = self.session.as_ref() {
            session.volume.store(volume.to_bits(), Ordering::Release);
        }
        self.status.volume = volume;
        Ok(())
    }

    fn status(&self) -> AudioOutputStatus {
        self.session.as_ref().map_or_else(
            || self.status.clone(),
            |session| {
                let mut status = session.status();
                status.volume = self.volume;
                status
            },
        )
    }

    fn visualizer_levels(&self) -> [f32; VISUALIZER_BANDS] {
        std::array::from_fn(|index| {
            f32::from_bits(self.visualizer_sink[index].load(Ordering::Relaxed))
        })
    }

    fn set_visualizer_sink(&mut self, sink: VisualizerSink) -> bool {
        self.visualizer_sink = sink;
        true
    }
}

impl PipeWireSession {
    fn new(
        spec: PcmSpec,
        device: Option<String>,
        initial_volume: f32,
        native_pcm: bool,
        exclusive_native_pcm_requested: bool,
        visualizer_levels: VisualizerSink,
    ) -> Result<Self> {
        let ring_capacity_samples = RING_CAPACITY_FRAMES
            .checked_mul(spec.channels)
            .context("PipeWire PCM queue capacity overflow")?;
        let (producer, consumer) = RingBuffer::<u64>::new(ring_capacity_samples);
        let (visualizer_producer, visualizer_consumer) =
            RingBuffer::<f32>::new(VISUALIZER_RING_CAPACITY);
        let paused = Arc::new(AtomicBool::new(false));
        let graph_rate = Arc::new(GraphRateMonitor::default());
        let hardware_path = Arc::new(PipeWireHardwarePathMonitor::default());
        let volume = Arc::new(AtomicU32::new(initial_volume.to_bits()));
        let underruns = Arc::new(AtomicU64::new(0));
        let flush_requested = Arc::new(AtomicBool::new(false));
        let flush_complete = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(AudioOutputStatus {
            backend: AudioBackendKind::PipeWire,
            state: AudioOutputState::Connecting,
            device: device.clone(),
            sample_rate: None,
            channels: None,
            source_sample_format: Some(spec.sample_format),
            sample_format: None,
            native_pcm_requested: native_pcm,
            volume: initial_volume,
            bit_perfect: false,
            ..AudioOutputStatus::default()
        }));

        let (sender, receiver) = pw::channel::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let ready: ReadyState = Arc::new(Mutex::new(Some(ready_tx)));
        let visualizer_reset = Arc::new(AtomicBool::new(false));
        let visualizer_stop = Arc::new(AtomicBool::new(false));
        let visualizer_diagnostics = Arc::new(VisualizerDiagnostics::default());
        let worker_visualizer_levels = Arc::clone(&visualizer_levels);
        let worker_visualizer_reset = Arc::clone(&visualizer_reset);
        let worker_visualizer_stop = Arc::clone(&visualizer_stop);
        let worker_visualizer_diagnostics = Arc::clone(&visualizer_diagnostics);
        let visualizer_worker = thread::Builder::new()
            .name("neyva-visualizer".to_owned())
            .spawn(move || {
                run_visualizer_worker(
                    visualizer_consumer,
                    worker_visualizer_levels,
                    spec.sample_rate,
                    worker_visualizer_reset,
                    worker_visualizer_stop,
                    worker_visualizer_diagnostics,
                );
            })
            .context("Failed to start the visualizer analysis thread")?;
        let worker_status = Arc::clone(&status);
        let worker_ready = Arc::clone(&ready);
        let worker_paused = Arc::clone(&paused);
        let worker_graph_rate = Arc::clone(&graph_rate);
        let worker_hardware_path = Arc::clone(&hardware_path);
        let worker_volume = Arc::clone(&volume);
        let worker_underruns = Arc::clone(&underruns);
        let worker_flush_requested = Arc::clone(&flush_requested);
        let worker_flush_complete = Arc::clone(&flush_complete);
        let pipewire_visualizer_reset = Arc::clone(&visualizer_reset);
        let pipewire_visualizer_stop = Arc::clone(&visualizer_stop);
        let pipewire_visualizer_diagnostics = Arc::clone(&visualizer_diagnostics);

        let worker = match thread::Builder::new()
            .name("neyva-pipewire".to_owned())
            .spawn(move || {
                let result = run_pipewire(PipeWireWorker {
                    spec,
                    device,
                    consumer,
                    native_sample_format: native_pcm.then_some(spec.sample_format),
                    exclusive_native_pcm_requested,
                    graph_rate: worker_graph_rate,
                    hardware_path: worker_hardware_path,
                    paused: worker_paused,
                    volume: worker_volume,
                    underruns: worker_underruns,
                    flush_requested: worker_flush_requested,
                    flush_complete: worker_flush_complete,
                    status: Arc::clone(&worker_status),
                    visualizer_samples: visualizer_producer,
                    visualizer_reset: pipewire_visualizer_reset,
                    visualizer_diagnostics: pipewire_visualizer_diagnostics,
                    receiver,
                    ready: Arc::clone(&worker_ready),
                });
                pipewire_visualizer_stop.store(true, Ordering::Release);

                if let Err(error) = result {
                    let message = format!("{error:#}");
                    if let Ok(mut status) = worker_status.lock() {
                        status.state = AudioOutputState::Failed;
                        status.error = Some(message.clone());
                    }
                    if let Some(sender) = worker_ready
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ = sender.send(Err(message));
                    }
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                visualizer_stop.store(true, Ordering::Release);
                let _ = visualizer_worker.join();
                return Err(error).context("Failed to start the PipeWire output thread");
            }
        };

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = sender.send(Command::Shutdown);
                let _ = worker.join();
                let _ = visualizer_worker.join();
                bail!("Failed to initialize PipeWire output: {error}");
            }
            Err(error) => {
                let _ = sender.send(Command::Shutdown);
                let _ = worker.join();
                let _ = visualizer_worker.join();
                return Err(anyhow!("Timed out initializing PipeWire output: {error}"));
            }
        }

        let queue_capacity_ms = RING_CAPACITY_FRAMES as f64 / f64::from(spec.sample_rate) * 1_000.0;
        let requested_latency_ms =
            PIPEWIRE_TARGET_LATENCY_FRAMES as f64 / f64::from(spec.sample_rate) * 1_000.0;
        tracing::info!(
            sample_rate = spec.sample_rate,
            channels = spec.channels,
            queue_capacity_frames = RING_CAPACITY_FRAMES,
            queue_capacity_ms,
            requested_latency_frames = PIPEWIRE_TARGET_LATENCY_FRAMES,
            requested_latency_ms,
            native_pcm_requested = native_pcm,
            exclusive_native_pcm_requested,
            "PipeWire playback buffer configured"
        );

        Ok(Self {
            producer,
            ring_capacity_samples,
            sender,
            worker: Some(worker),
            visualizer_worker: Some(visualizer_worker),
            visualizer_stop,
            paused,
            volume,
            underruns,
            flush_requested,
            flush_complete,
            status,
            spec,
            native_pcm,
            exclusive_native_pcm_requested,
            graph_rate,
            hardware_path,
            verification_log: Mutex::new(None),
            drained: false,
        })
    }

    fn push_sample(&mut self, mut pending: u64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.producer.push(pending) {
                Ok(()) => return Ok(()),
                Err(rtrb::PushError::Full(value)) => {
                    pending = value;
                    if Instant::now() >= deadline {
                        bail!("PipeWire output queue remained full for three seconds");
                    }
                    let status = self.status();
                    if status.state == AudioOutputState::Failed {
                        bail!(
                            "PipeWire output failed: {}",
                            status.error.unwrap_or_else(|| "unknown error".to_owned())
                        );
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    fn write(&mut self, block: &PcmBlock) -> Result<()> {
        if self.drained {
            bail!("PipeWire session has been drained and must be restarted");
        }
        let status = self.status();
        if matches!(
            status.state,
            AudioOutputState::Failed | AudioOutputState::Disconnected
        ) {
            bail!(
                "PipeWire output is unavailable: {}",
                status
                    .error
                    .unwrap_or_else(|| "stream disconnected".to_owned())
            );
        }

        if self.native_pcm {
            let bytes_per_sample = self.spec.sample_format.bytes_per_sample();
            let expected_bytes = block
                .frames()
                .checked_mul(self.spec.channels)
                .and_then(|samples| samples.checked_mul(bytes_per_sample))
                .context("PipeWire native PCM block size overflow")?;
            if block.raw_samples().len() != expected_bytes {
                bail!(
                    "Native PCM byte count does not match the negotiated PipeWire format: expected {expected_bytes}, got {}",
                    block.raw_samples().len()
                );
            }

            for sample in block.raw_samples().chunks_exact(bytes_per_sample) {
                let mut native_bytes = [0_u8; 8];
                native_bytes[..bytes_per_sample].copy_from_slice(sample);
                self.push_sample(u64::from_ne_bytes(native_bytes))?;
            }
        } else {
            for sample in block.samples() {
                self.push_sample(u64::from(sample.to_bits()))?;
            }
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.paused.store(false, Ordering::Release);
        if let Err(error) = self.request(Command::Resume) {
            self.paused.store(true, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.drained {
            return Ok(());
        }
        let started = Instant::now();
        self.flush_complete.store(false, Ordering::Release);
        self.flush_requested.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.flush_complete.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                bail!("Timed out clearing the PipeWire PCM queue");
            }
            if self.status().state == AudioOutputState::Failed {
                bail!(
                    "PipeWire output failed: {}",
                    self.status()
                        .error
                        .unwrap_or_else(|| "unknown error".to_owned())
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
        let callback_wait = started.elapsed();
        let control_started = Instant::now();
        let result = self.request(Command::Flush);
        tracing::debug!(
            callback_wait_ms = callback_wait.as_secs_f64() * 1_000.0,
            control_flush_ms = control_started.elapsed().as_secs_f64() * 1_000.0,
            success = result.is_ok(),
            "PipeWire flush diagnostics"
        );
        result
    }

    fn drain(&mut self) -> Result<()> {
        if self.drained {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.producer.slots() != self.ring_capacity_samples {
            if Instant::now() >= deadline {
                bail!("Timed out waiting for PipeWire to consume queued PCM");
            }
            if self.status().state == AudioOutputState::Failed {
                bail!(
                    "PipeWire output failed: {}",
                    self.status()
                        .error
                        .unwrap_or_else(|| "unknown error".to_owned())
                );
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.request(Command::Drain)?;
        self.drained = true;
        Ok(())
    }

    fn request(
        &mut self,
        build: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> Command,
    ) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.sender
            .send(build(reply_tx))
            .map_err(|_| anyhow!("PipeWire control thread has stopped"))?;
        match reply_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => bail!("PipeWire stream operation failed: {error}"),
            Err(error) => Err(anyhow!("Timed out waiting for PipeWire: {error}")),
        }
    }

    fn status(&self) -> AudioOutputStatus {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        status.volume = f32::from_bits(self.volume.load(Ordering::Acquire));
        status.underruns = self.underruns.load(Ordering::Relaxed);
        if !matches!(
            status.state,
            AudioOutputState::Failed | AudioOutputState::Disconnected
        ) && self.paused.load(Ordering::Acquire)
        {
            status.state = AudioOutputState::Paused;
        }
        let graph_rate = self
            .graph_rate
            .snapshot(self.exclusive_native_pcm_requested);
        status.exclusive_pcm_verified = pipewire_exclusive_pcm_is_verified(
            &status,
            self.spec,
            self.native_pcm,
            self.exclusive_native_pcm_requested,
            graph_rate,
        );
        status.pipewire_graph_rate = graph_rate;
        let hardware_path_verified = self.hardware_path.is_verified();
        status.hardware_path_verified = hardware_path_verified;
        status.bit_perfect = pipewire_bit_perfect_is_verified(
            status.exclusive_pcm_verified,
            hardware_path_verified,
            self.spec.source_codec_is_lossless,
        );
        if matches!(
            status.state,
            AudioOutputState::Ready | AudioOutputState::Paused
        ) && status.sample_format.is_some()
        {
            let verification = PipeWireVerificationLogState {
                exclusive_pcm_verified: status.exclusive_pcm_verified,
                hardware_path_verified,
                graph_rate,
            };
            let mut previous = self
                .verification_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *previous != Some(verification) {
                tracing::info!(
                    sample_rate = ?status.sample_rate,
                    channels = ?status.channels,
                    source_sample_format = ?status.source_sample_format,
                    output_sample_format = ?status.sample_format,
                    native_pcm = status.native_pcm,
                    exclusive_native_pcm_requested = self.exclusive_native_pcm_requested,
                    exclusive_pcm_verified = status.exclusive_pcm_verified,
                    hardware_path_verified,
                    bit_perfect = status.bit_perfect,
                    graph_rate = ?graph_rate,
                    "PipeWire verification status"
                );
                *previous = Some(verification);
            }
        }
        status
    }

    fn shutdown(&mut self) {
        let _ = self.sender.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.visualizer_stop.store(true, Ordering::Release);
        if let Some(worker) = self.visualizer_worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for PipeWireSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn clear_negotiated_format(status: &mut AudioOutputStatus) {
    status.sample_rate = None;
    status.channels = None;
    status.sample_format = None;
    status.native_pcm = false;
    status.bit_perfect = false;
    status.exclusive_pcm_verified = false;
    status.hardware_path_verified = false;
    status.pipewire_graph_rate = PipeWireGraphRateStatus::Pending;
    status.error = None;
}

fn report_ready(status: &Arc<Mutex<AudioOutputStatus>>, ready: &ReadyState) {
    let result = {
        let status = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if status.state == AudioOutputState::Failed {
            Some(Err(status
                .error
                .clone()
                .unwrap_or_else(|| "PipeWire stream failed".to_owned())))
        } else if status.state == AudioOutputState::Ready
            && status.sample_rate.is_some()
            && status.channels.is_some()
        {
            Some(Ok(()))
        } else {
            None
        }
    };

    if let Some(result) = result
        && let Some(sender) = ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    {
        let _ = sender.send(result);
    }
}

struct PipeWireWorker {
    spec: PcmSpec,
    device: Option<String>,
    consumer: Consumer<u64>,
    native_sample_format: Option<PcmSampleFormat>,
    paused: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    underruns: Arc<AtomicU64>,
    flush_requested: Arc<AtomicBool>,
    flush_complete: Arc<AtomicBool>,
    status: Arc<Mutex<AudioOutputStatus>>,
    visualizer_samples: Producer<f32>,
    visualizer_reset: Arc<AtomicBool>,
    visualizer_diagnostics: Arc<VisualizerDiagnostics>,
    exclusive_native_pcm_requested: bool,
    graph_rate: Arc<GraphRateMonitor>,
    hardware_path: Arc<PipeWireHardwarePathMonitor>,
    receiver: pw::channel::Receiver<Command>,
    ready: ReadyState,
}

fn run_visualizer_worker(
    mut samples: Consumer<f32>,
    levels: VisualizerSink,
    sample_rate: u32,
    reset_requested: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    diagnostics: Arc<VisualizerDiagnostics>,
) {
    let mut analyzer = VisualizerAnalyzer::new(sample_rate);
    let mut analyzed_samples = 0_u64;
    let mut last_diagnostic = Instant::now();

    loop {
        if reset_requested.swap(false, Ordering::AcqRel) {
            while samples.pop().is_ok() {}
            analyzer.reset();
            for (shared, level) in levels.iter().zip(analyzer.levels()) {
                shared.store(level.to_bits(), Ordering::Relaxed);
            }
        }

        let mut updated = false;
        for _ in 0..VISUALIZER_BATCH_SAMPLES {
            let Ok(sample) = samples.pop() else {
                break;
            };
            analyzer.push_sample(sample);
            analyzed_samples = analyzed_samples.saturating_add(1);
            updated = true;
        }

        if updated {
            for (shared, level) in levels.iter().zip(analyzer.levels()) {
                shared.store(level.to_bits(), Ordering::Relaxed);
            }
        }

        if last_diagnostic.elapsed() >= Duration::from_secs(3) {
            let elapsed_seconds = last_diagnostic.elapsed().as_secs_f64().max(f64::EPSILON);
            let submitted_samples = diagnostics.input_samples.swap(0, Ordering::Relaxed);
            let dropped_samples = diagnostics.dropped_samples.swap(0, Ordering::Relaxed);
            let output_callbacks = diagnostics.callbacks.swap(0, Ordering::Relaxed);
            let requested_frames = diagnostics.requested_frames.swap(0, Ordering::Relaxed);
            let written_frames = diagnostics.written_frames.swap(0, Ordering::Relaxed);
            let max_available_frames = diagnostics.max_available_frames.swap(0, Ordering::Relaxed);
            let max_requested_frames = diagnostics.max_requested_frames.swap(0, Ordering::Relaxed);
            let max_written_frames = diagnostics.max_written_frames.swap(0, Ordering::Relaxed);
            let callback_count = output_callbacks.max(1) as f64;
            let visualizer_peak = levels
                .iter()
                .map(|level| f32::from_bits(level.load(Ordering::Relaxed)))
                .fold(0.0_f32, f32::max);
            tracing::debug!(
                analyzed_samples = analyzed_samples,
                submitted_samples = submitted_samples,
                dropped_samples = dropped_samples,
                analyzed_samples_per_second = analyzed_samples as f64 / elapsed_seconds,
                submitted_samples_per_second = submitted_samples as f64 / elapsed_seconds,
                output_callbacks,
                requested_frames_per_callback = requested_frames as f64 / callback_count,
                written_frames_per_callback = written_frames as f64 / callback_count,
                max_available_frames,
                max_requested_frames,
                max_written_frames,
                visualizer_peak = visualizer_peak,
                "PipeWire visualizer diagnostics"
            );
            analyzed_samples = 0;
            last_diagnostic = Instant::now();
        }

        if stop_requested.load(Ordering::Acquire) {
            break;
        }

        if !updated {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn pipewire_audio_format(format: PcmSampleFormat) -> spa::param::audio::AudioFormat {
    use spa::param::audio::AudioFormat;

    if cfg!(target_endian = "little") {
        match format {
            PcmSampleFormat::S8 => AudioFormat::S8,
            PcmSampleFormat::U8 => AudioFormat::U8,
            PcmSampleFormat::S16 => AudioFormat::S16LE,
            PcmSampleFormat::U16 => AudioFormat::U16LE,
            PcmSampleFormat::S24 => AudioFormat::S24LE,
            PcmSampleFormat::U24 => AudioFormat::U24LE,
            PcmSampleFormat::S32 => AudioFormat::S32LE,
            PcmSampleFormat::U32 => AudioFormat::U32LE,
            PcmSampleFormat::F32 => AudioFormat::F32LE,
            PcmSampleFormat::F64 => AudioFormat::F64LE,
        }
    } else {
        match format {
            PcmSampleFormat::S8 => AudioFormat::S8,
            PcmSampleFormat::U8 => AudioFormat::U8,
            PcmSampleFormat::S16 => AudioFormat::S16BE,
            PcmSampleFormat::U16 => AudioFormat::U16BE,
            PcmSampleFormat::S24 => AudioFormat::S24BE,
            PcmSampleFormat::U24 => AudioFormat::U24BE,
            PcmSampleFormat::S32 => AudioFormat::S32BE,
            PcmSampleFormat::U32 => AudioFormat::U32BE,
            PcmSampleFormat::F32 => AudioFormat::F32BE,
            PcmSampleFormat::F64 => AudioFormat::F64BE,
        }
    }
}

fn pipewire_sample_format(format: spa::param::audio::AudioFormat) -> Option<PcmSampleFormat> {
    use spa::param::audio::AudioFormat;

    match format {
        AudioFormat::S8 => Some(PcmSampleFormat::S8),
        AudioFormat::U8 => Some(PcmSampleFormat::U8),
        AudioFormat::S16LE | AudioFormat::S16BE => Some(PcmSampleFormat::S16),
        AudioFormat::U16LE | AudioFormat::U16BE => Some(PcmSampleFormat::U16),
        AudioFormat::S24LE | AudioFormat::S24BE => Some(PcmSampleFormat::S24),
        AudioFormat::U24LE | AudioFormat::U24BE => Some(PcmSampleFormat::U24),
        AudioFormat::S32LE | AudioFormat::S32BE => Some(PcmSampleFormat::S32),
        AudioFormat::U32LE | AudioFormat::U32BE => Some(PcmSampleFormat::U32),
        AudioFormat::F32LE | AudioFormat::F32BE => Some(PcmSampleFormat::F32),
        AudioFormat::F64LE | AudioFormat::F64BE => Some(PcmSampleFormat::F64),
        _ => None,
    }
}

fn native_silence_sample(format: PcmSampleFormat) -> u64 {
    let mut bytes = [0_u8; 8];
    match format {
        PcmSampleFormat::U8 => bytes[0] = 0x80,
        PcmSampleFormat::U16 => bytes[..2].copy_from_slice(&0x8000_u16.to_ne_bytes()),
        PcmSampleFormat::U24 => {
            if cfg!(target_endian = "little") {
                bytes[..3].copy_from_slice(&[0x00, 0x00, 0x80]);
            } else {
                bytes[..3].copy_from_slice(&[0x80, 0x00, 0x00]);
            }
        }
        PcmSampleFormat::U32 => bytes[..4].copy_from_slice(&0x8000_0000_u32.to_ne_bytes()),
        PcmSampleFormat::S8
        | PcmSampleFormat::S16
        | PcmSampleFormat::S24
        | PcmSampleFormat::S32
        | PcmSampleFormat::F32
        | PcmSampleFormat::F64 => {}
    }
    u64::from_ne_bytes(bytes)
}

fn native_sample_to_f32(format: PcmSampleFormat, bytes: &[u8]) -> f32 {
    match format {
        PcmSampleFormat::S8 => i8::from_ne_bytes([bytes[0]]) as f32 / 128.0,
        PcmSampleFormat::U8 => (bytes[0] as f32 - 128.0) / 128.0,
        PcmSampleFormat::S16 => i16::from_ne_bytes([bytes[0], bytes[1]]) as f32 / 32_768.0,
        PcmSampleFormat::U16 => {
            (u16::from_ne_bytes([bytes[0], bytes[1]]) as f32 - 32_768.0) / 32_768.0
        }
        PcmSampleFormat::S24 => {
            let value = if cfg!(target_endian = "little") {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
            } else {
                u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
            };
            ((value << 8) as i32 >> 8) as f32 / 8_388_608.0
        }
        PcmSampleFormat::U24 => {
            let value = if cfg!(target_endian = "little") {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
            } else {
                u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
            };
            value as f32 / 8_388_608.0 - 1.0
        }
        PcmSampleFormat::S32 => {
            (i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64 / 2_147_483_648.0)
                as f32
        }
        PcmSampleFormat::U32 => {
            (u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64 / 2_147_483_648.0
                - 1.0) as f32
        }
        PcmSampleFormat::F32 => f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        PcmSampleFormat::F64 => f64::from_ne_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]) as f32,
    }
}

fn requested_output_frames(requested_frames: u64, available_frames: usize) -> usize {
    usize::try_from(requested_frames)
        .ok()
        .filter(|frames| *frames > 0)
        .map_or(available_frames, |frames| frames.min(available_frames))
}

fn run_pipewire(worker: PipeWireWorker) -> Result<()> {
    let PipeWireWorker {
        spec,
        device,
        consumer,
        native_sample_format,
        exclusive_native_pcm_requested,
        hardware_path,
        paused,
        volume,
        underruns,
        flush_requested,
        flush_complete,
        status,
        visualizer_samples,
        visualizer_reset,
        visualizer_diagnostics,
        graph_rate,
        receiver,
        ready,
    } = worker;
    let channel_positions = pipewire_channel_positions(spec)?;
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let mut properties = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::AUDIO_CHANNELS => spec.channels.to_string(),
    };
    if let Some(device_name) = device.as_deref() {
        properties.insert("target.object", device_name);
    }
    properties.insert(
        "node.latency",
        format!("{PIPEWIRE_TARGET_LATENCY_FRAMES}/{}", spec.sample_rate),
    );
    if exclusive_native_pcm_requested {
        properties.insert("node.rate", format!("1/{}", spec.sample_rate));
        properties.insert("node.lock-rate", "true");
    }
    let stream = pw::stream::StreamRc::new(core.clone(), "Neyva Playback", properties)?;
    let command_stream = stream.clone();
    let channels = spec.channels;

    let drained = Arc::new(Mutex::new(None::<mpsc::SyncSender<Result<(), String>>>));
    let registry_state = Rc::new(RefCell::new(PipeWireRegistryState::default()));
    let hardware_stream_node_id = Arc::new(AtomicU32::new(0));
    let process_data = ProcessData {
        consumer,
        native_sample_format,
        paused,
        volume,
        underruns,
        flush_requested,
        flush_complete,
        visualizer_samples,
        visualizer_reset,
        visualizer_diagnostics,
        graph_rate: Arc::clone(&graph_rate),
        expected_graph_rate: spec.sample_rate,
        exclusive_native_pcm_requested,
    };

    let _listener = stream
        .add_local_listener_with_user_data(process_data)
        .state_changed({
            let status = Arc::clone(&status);
            let ready = Arc::clone(&ready);
            let graph_rate = Arc::clone(&graph_rate);
            let registry_state = Rc::clone(&registry_state);
            let hardware_stream_node_id = Arc::clone(&hardware_stream_node_id);
            let hardware_path = Arc::clone(&hardware_path);
            move |stream, _, previous, new| {
                let node_id = stream.node_id();
                let node_id = if node_id == 0 || node_id == u32::MAX {
                    0
                } else {
                    node_id
                };
                hardware_stream_node_id.store(node_id, Ordering::Release);
                if let Ok(registry_state) = registry_state.try_borrow() {
                    update_pipewire_hardware_path(
                        &registry_state,
                        node_id,
                        &hardware_path,
                    );
                }
                if matches!(new, pw::stream::StreamState::Streaming) {
                    graph_rate.start_streaming();
                } else {
                    graph_rate.stop_streaming();
                }
                tracing::debug!(
                    previous_state = ?previous,
                    state = ?new,
                    "PipeWire stream state changed"
                );
                {
                    let mut status = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if status.state != AudioOutputState::Failed {
                        match new {
                            pw::stream::StreamState::Unconnected => {
                                status.state = AudioOutputState::Disconnected;
                                clear_negotiated_format(&mut status);
                            }
                            pw::stream::StreamState::Connecting => {
                                status.state = AudioOutputState::Connecting;
                                clear_negotiated_format(&mut status);
                            }
                            pw::stream::StreamState::Paused => {
                                status.state = AudioOutputState::Paused;
                            }
                            pw::stream::StreamState::Streaming => {
                                status.state = AudioOutputState::Ready;
                            }
                            pw::stream::StreamState::Error(error) => {
                                status.state = AudioOutputState::Failed;
                                status.error = Some(error);
                            }
                        }
                    }
                }
                report_ready(&status, &ready);
            }
        })
        .param_changed({
            let status = Arc::clone(&status);
            let ready = Arc::clone(&ready);
            let graph_rate = Arc::clone(&graph_rate);
            let expected_channel_positions = channel_positions;
            move |_, _, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                graph_rate.invalidate();
                {
                    let mut status = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if status.state != AudioOutputState::Failed {
                        clear_negotiated_format(&mut status);
                    }
                }
                let Some(param) = param else {
                    return;
                };

                let mut actual = spa::param::audio::AudioInfoRaw::new();
                {
                    let mut status = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match actual.parse(param) {
                        Ok(_) => {
                            let sample_rate = actual.rate();
                            let channels = actual.channels() as usize;
                            let format = actual.format();
                            status.sample_rate = Some(sample_rate);
                            status.channels = Some(channels);
                            let expected_format = native_sample_format
                                .map(pipewire_audio_format)
                                .unwrap_or(spa::param::audio::AudioFormat::F32LE);
                            status.sample_format = pipewire_sample_format(format);
                            status.bit_perfect = false;
                            let actual_positions = actual.position();
                            let channel_positions_match = channels == spec.channels
                                && channels <= expected_channel_positions.len()
                                && actual_positions[..channels]
                                    == expected_channel_positions[..channels];
                            if sample_rate != spec.sample_rate
                                || channels != spec.channels
                                || format != expected_format
                                || !channel_positions_match
                            {
                                status.native_pcm = false;
                                status.state = AudioOutputState::Failed;
                                status.error = Some(format!(
                                    "PipeWire negotiated {sample_rate} Hz/{channels} channels/{format:?} positions {:?}; requested {} Hz/{} channels/{expected_format:?} positions {:?}",
                                    &actual_positions[..channels.min(actual_positions.len())],
                                    spec.sample_rate,
                                    spec.channels,
                                    &expected_channel_positions[..spec.channels]
                                ));
                            } else {
                                status.native_pcm = native_sample_format.is_some();
                                status.bit_perfect = false;
                            }
                        }
                        Err(error) => {
                            status.state = AudioOutputState::Failed;
                            status.error =
                                Some(format!("Could not parse PipeWire audio format: {error:?}"));
                        }
                    }
                }
                report_ready(&status, &ready);
            }
        })
        .process(move |stream, data| {
            if data.exclusive_native_pcm_requested
                && let Some(generation) = data.graph_rate.streaming_generation()
            {
                match stream.time() {
                    Ok(time) => {
                        let rate = time.as_raw().rate;
                        data.graph_rate.report(
                            generation,
                            rate.num,
                            rate.denom,
                            data.expected_graph_rate,
                        );
                    }
                    Err(_) => data.graph_rate.report_unavailable(generation),
                }
            }

            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested_frames = buffer.requested();
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data_buffer = &mut datas[0];
            let Some(slice) = data_buffer.data() else {
                return;
            };
            let bytes_per_sample = data
                .native_sample_format
                .map(PcmSampleFormat::bytes_per_sample)
                .unwrap_or(std::mem::size_of::<f32>());
            let stride = bytes_per_sample * channels;
            let available_frames = slice.len() / stride;
            let frames = requested_output_frames(requested_frames, available_frames);
            data.visualizer_diagnostics
                .callbacks
                .fetch_add(1, Ordering::Relaxed);
            data.visualizer_diagnostics
                .requested_frames
                .fetch_add(requested_frames, Ordering::Relaxed);
            data.visualizer_diagnostics
                .written_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
            data.visualizer_diagnostics
                .max_available_frames
                .fetch_max(available_frames as u64, Ordering::Relaxed);
            data.visualizer_diagnostics
                .max_requested_frames
                .fetch_max(requested_frames, Ordering::Relaxed);
            data.visualizer_diagnostics
                .max_written_frames
                .fetch_max(frames as u64, Ordering::Relaxed);
            let mut missed = false;
            let mut dropped_visualizer_samples = 0_u64;
            let gain = f32::from_bits(data.volume.load(Ordering::Relaxed));

            if data.flush_requested.swap(false, Ordering::AcqRel) {
                while data.consumer.pop().is_ok() {}
                data.visualizer_reset.store(true, Ordering::Release);
                data.flush_complete.store(true, Ordering::Release);
            }

            for frame in 0..frames {
                let mut frame_mono = 0.0_f32;
                for channel in 0..channels {
                    let offset = frame * stride + channel * bytes_per_sample;
                    if let Some(format) = data.native_sample_format {
                        let silence = native_silence_sample(format);
                        let native_sample = if data.paused.load(Ordering::Acquire) {
                            silence
                        } else {
                            match data.consumer.pop() {
                                Ok(sample) => sample,
                                Err(_) => {
                                    missed = true;
                                    silence
                                }
                            }
                        };
                        let sample_bytes = native_sample.to_ne_bytes();
                        let target = &mut slice[offset..offset + bytes_per_sample];
                        target.copy_from_slice(&sample_bytes[..bytes_per_sample]);
                        frame_mono += native_sample_to_f32(format, target);
                    } else {
                        let raw_sample = if data.paused.load(Ordering::Acquire) {
                            0
                        } else {
                            match data.consumer.pop() {
                                Ok(sample) => sample,
                                Err(_) => {
                                    missed = true;
                                    0
                                }
                            }
                        };
                        let mut sample = f32::from_bits(raw_sample as u32);
                        if gain != 1.0 && sample != 0.0 {
                            sample *= gain;
                        }
                        frame_mono += sample;
                        slice[offset..offset + 4].copy_from_slice(&sample.to_le_bytes());
                    }
                }
                if data.visualizer_samples.push(frame_mono / channels as f32).is_err() {
                    dropped_visualizer_samples = dropped_visualizer_samples.saturating_add(1);
                }
            }

            data.visualizer_diagnostics
                .input_samples
                .fetch_add(frames as u64, Ordering::Relaxed);
            if dropped_visualizer_samples > 0 {
                data.visualizer_diagnostics
                    .dropped_samples
                    .fetch_add(dropped_visualizer_samples, Ordering::Relaxed);
            }

            if missed {
                data.underruns.fetch_add(1, Ordering::Relaxed);
            }
            let chunk = data_buffer.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as _;
            *chunk.size_mut() = (frames * stride) as _;
        })
        .drained({
            let drained = Arc::clone(&drained);
            move |_, _| {
                if let Some(reply) = drained
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    let _ = reply.send(Ok(()));
                }
            }
        })
        .register()?;

    let output_format = native_sample_format
        .map(pipewire_audio_format)
        .unwrap_or(spa::param::audio::AudioFormat::F32LE);
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(output_format);
    audio_info.set_rate(spec.sample_rate);
    audio_info.set_channels(spec.channels as u32);
    audio_info.set_position(channel_positions);

    let values = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa_sys::SPA_TYPE_OBJECT_Format,
            id: spa_sys::SPA_PARAM_EnumFormat,
            properties: audio_info.into(),
        }),
    )?
    .0
    .into_inner();
    let mut params =
        [Pod::from_bytes(&values).ok_or_else(|| anyhow!("Invalid PipeWire format pod"))?];
    let stream_flags = pipewire_stream_flags(exclusive_native_pcm_requested);
    stream.connect(
        spa::utils::Direction::Output,
        None,
        stream_flags,
        &mut params,
    )?;
    stream.set_active(true)?;

    let (_registry, _registry_listener) = match core.get_registry_rc() {
        Ok(registry) => {
            let registry_for_nodes = registry.clone();
            let state_for_globals = Rc::clone(&registry_state);
            let stream_node_id_for_globals = Arc::clone(&hardware_stream_node_id);
            let stream_node_id_for_removal = Arc::clone(&hardware_stream_node_id);
            let monitor_for_globals = Arc::clone(&hardware_path);
            let monitor_for_removal = Arc::clone(&hardware_path);
            let expected_positions = channel_positions;
            let registry_listener = registry
                .add_listener_local()
                .global({
                    let state = Rc::clone(&state_for_globals);
                    let stream_node_id = stream_node_id_for_globals;
                    move |global| {
                        if global.type_ == pw::types::ObjectType::Node {
                            let Some(global_props) = global.props.as_ref() else {
                                return;
                            };
                            let properties = PropertiesBox::from_dict(global_props);
                            if !is_pipewire_alsa_audio_sink(&properties) {
                                return;
                            }
                            let Ok(node) = registry_for_nodes.bind::<pw::node::Node, _>(global)
                            else {
                                return;
                            };
                            let node_status = Arc::new(PipeWireHardwareNodeStatus::default());
                            let callback_status = Arc::clone(&node_status);
                            let callback_monitor = Arc::clone(&monitor_for_globals);
                            let callback_stream_node_id = Arc::clone(&stream_node_id);
                            let callback_state = Rc::downgrade(&state);
                            let listener = node
                                .add_listener_local()
                                .param(move |_, param_type, _, _, param| {
                                    if param_type == spa::param::ParamType::PortConfig {
                                        callback_status.passthrough.store(
                                            param.is_some_and(pipewire_port_config_is_passthrough),
                                            Ordering::Release,
                                        );
                                        if let Some(state) = callback_state.upgrade()
                                            && let Ok(state) = state.try_borrow()
                                        {
                                            update_pipewire_hardware_path(
                                                &state,
                                                callback_stream_node_id.load(Ordering::Acquire),
                                                &callback_monitor,
                                            );
                                        }
                                    }
                                })
                                .register();
                            node.subscribe_params(&[spa::param::ParamType::PortConfig]);
                            node.enum_params(
                                1,
                                Some(spa::param::ParamType::PortConfig),
                                0,
                                u32::MAX,
                            );
                            if let Ok(mut state) = state.try_borrow_mut() {
                                state.nodes.insert(
                                    global.id,
                                    PipeWireNodeWatch {
                                        _node: node,
                                        _listener: listener,
                                        status: node_status,
                                    },
                                );
                                update_pipewire_hardware_path(
                                    &state,
                                    stream_node_id.load(Ordering::Acquire),
                                    &monitor_for_globals,
                                );
                            }
                        } else if global.type_ == pw::types::ObjectType::Port {
                            let Some(global_props) = global.props.as_ref() else {
                                return;
                            };
                            let properties = PropertiesBox::from_dict(global_props);
                            let Some(node_id) = properties
                                .get("node.id")
                                .and_then(|value| value.parse::<u32>().ok())
                            else {
                                return;
                            };
                            let is_input = properties.get("port.direction") == Some("in");
                            if !is_input {
                                return;
                            }
                            let Ok(port) = registry_for_nodes.bind::<pw::port::Port, _>(global)
                            else {
                                return;
                            };
                            let port_status = Arc::new(PipeWireHardwarePortStatus {
                                node_id,
                                is_input,
                                format_matches: AtomicBool::new(false),
                            });
                            let callback_status = Arc::clone(&port_status);
                            let callback_monitor = Arc::clone(&monitor_for_globals);
                            let callback_stream_node_id = Arc::clone(&stream_node_id);
                            let callback_state = Rc::downgrade(&state);
                            let listener = port
                                .add_listener_local()
                                .param(move |_, param_type, _, _, param| {
                                    if param_type == spa::param::ParamType::Format {
                                        callback_status.format_matches.store(
                                            param.is_some_and(|param| {
                                                pipewire_port_format_matches(
                                                    param,
                                                    spec,
                                                    &expected_positions,
                                                )
                                            }),
                                            Ordering::Release,
                                        );
                                        if let Some(state) = callback_state.upgrade()
                                            && let Ok(state) = state.try_borrow()
                                        {
                                            update_pipewire_hardware_path(
                                                &state,
                                                callback_stream_node_id.load(Ordering::Acquire),
                                                &callback_monitor,
                                            );
                                        }
                                    }
                                })
                                .register();
                            port.subscribe_params(&[spa::param::ParamType::Format]);
                            port.enum_params(3, Some(spa::param::ParamType::Format), 0, u32::MAX);
                            if let Ok(mut state) = state.try_borrow_mut() {
                                state.ports.insert(
                                    global.id,
                                    PipeWirePortWatch {
                                        _port: port,
                                        _listener: listener,
                                        status: port_status,
                                    },
                                );
                                update_pipewire_hardware_path(
                                    &state,
                                    stream_node_id.load(Ordering::Acquire),
                                    &monitor_for_globals,
                                );
                            }
                        } else if global.type_ == pw::types::ObjectType::Link {
                            let Some(global_props) = global.props.as_ref() else {
                                return;
                            };
                            let properties = PropertiesBox::from_dict(global_props);
                            let output_node = properties
                                .get("link.output.node")
                                .and_then(|value| value.parse::<u32>().ok());
                            let input_node = properties
                                .get("link.input.node")
                                .and_then(|value| value.parse::<u32>().ok());
                            if let (Some(output_node), Some(input_node)) = (output_node, input_node)
                                && let Ok(mut state) = state.try_borrow_mut()
                            {
                                state.links.insert(global.id, (output_node, input_node));
                                update_pipewire_hardware_path(
                                    &state,
                                    stream_node_id.load(Ordering::Acquire),
                                    &monitor_for_globals,
                                );
                            }
                        }
                    }
                })
                .global_remove({
                    let state = Rc::clone(&state_for_globals);
                    let monitor = monitor_for_removal;
                    let stream_node_id = stream_node_id_for_removal;
                    move |id| {
                        if let Ok(mut state) = state.try_borrow_mut() {
                            state.nodes.remove(&id);
                            state.ports.remove(&id);
                            state.links.remove(&id);
                            state.ports.retain(|_, port| port.status.node_id != id);
                            state.links.retain(|_, (output_node, input_node)| {
                                *output_node != id && *input_node != id
                            });
                            update_pipewire_hardware_path(
                                &state,
                                stream_node_id.load(Ordering::Acquire),
                                &monitor,
                            );
                        }
                    }
                })
                .register();
            (Some(registry), Some(registry_listener))
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "PipeWire hardware-path verification is unavailable"
            );
            (None, None)
        }
    };

    let worker_loop = mainloop.clone();
    let drain_state = Arc::clone(&drained);
    let _receiver = receiver.attach(mainloop.loop_(), move |command| match command {
        Command::Flush(reply) => {
            let result = command_stream
                .flush(false)
                .map_err(|error| error.to_string());
            let _ = reply.send(result);
        }
        Command::Drain(reply) => {
            *drain_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reply);
            if let Err(error) = command_stream.flush(true)
                && let Some(reply) = drain_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            {
                let _ = reply.send(Err(error.to_string()));
            }
        }
        Command::Resume(reply) => {
            let result = command_stream
                .set_active(true)
                .map_err(|error| error.to_string());
            let _ = reply.send(result);
        }
        Command::Shutdown => worker_loop.quit(),
    });

    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        AudioOutputState, GraphRateMonitor, PipeWireHardwarePortStatus, RING_CAPACITY_FRAMES,
        RingBuffer, VISUALIZER_RING_CAPACITY, VisualizerSink, can_reuse_pipewire_session,
        clear_negotiated_format, pipewire_audio_format, pipewire_bit_perfect_is_verified,
        pipewire_channel_positions, pipewire_exclusive_hardware_sink_target,
        pipewire_exclusive_pcm_is_verified, pipewire_graph_rate_matches,
        pipewire_port_config_values_are_passthrough, pipewire_port_format_matches,
        pipewire_sink_has_single_matching_input_port, pipewire_stream_flags,
        requested_output_frames, run_visualizer_worker,
        should_attempt_pipewire_exclusive_native_pcm, should_fallback_after_exclusive_session,
        should_reconnect_pipewire_after_write_error,
    };
    use crate::audio::{
        AudioOutputStatus, PcmSampleFormat, PcmSpec, PipeWireGraphRateStatus, VISUALIZER_BANDS,
    };
    use libspa_sys as spa_sys;
    use pipewire as pw;
    use pw::spa;

    fn peak(levels: &VisualizerSink) -> f32 {
        levels
            .iter()
            .map(|level| f32::from_bits(level.load(Ordering::Relaxed)))
            .fold(0.0_f32, f32::max)
    }

    #[test]
    fn pcm_ring_buffer_keeps_playback_latency_bounded() {
        let stereo_samples = RING_CAPACITY_FRAMES * 2;
        let queued_audio = Duration::from_secs_f64(RING_CAPACITY_FRAMES as f64 / 44_100.0);

        assert_eq!(stereo_samples, 32_768);
        assert!(queued_audio >= Duration::from_millis(370));
        assert!(queued_audio <= Duration::from_millis(380));
    }

    fn pcm_spec(channels: usize, channel_mask: Option<u64>) -> PcmSpec {
        PcmSpec {
            sample_rate: 48_000,
            channels,
            channel_mask,
            sample_format: PcmSampleFormat::S16,
            source_codec_is_lossless: true,
        }
    }

    #[test]
    fn maps_mono_and_stereo_layouts_without_a_source_mask() {
        let mono = pipewire_channel_positions(pcm_spec(1, None)).unwrap();
        assert_eq!(mono[0], spa_sys::SPA_AUDIO_CHANNEL_MONO);

        let stereo = pipewire_channel_positions(pcm_spec(2, None)).unwrap();
        assert_eq!(
            &stereo[..2],
            &[spa_sys::SPA_AUDIO_CHANNEL_FL, spa_sys::SPA_AUDIO_CHANNEL_FR,]
        );
    }

    #[test]
    fn maps_5_1_channels_in_source_interleave_order() {
        let positions = pipewire_channel_positions(pcm_spec(6, Some(0x003f)))
            .expect("5.1 channel mask should be supported");

        assert_eq!(
            &positions[..6],
            &[
                spa_sys::SPA_AUDIO_CHANNEL_FL,
                spa_sys::SPA_AUDIO_CHANNEL_FR,
                spa_sys::SPA_AUDIO_CHANNEL_FC,
                spa_sys::SPA_AUDIO_CHANNEL_LFE,
                spa_sys::SPA_AUDIO_CHANNEL_RL,
                spa_sys::SPA_AUDIO_CHANNEL_RR,
            ]
        );
    }

    #[test]
    fn maps_5_1_side_channels_in_source_interleave_order() {
        let positions = pipewire_channel_positions(pcm_spec(6, Some(0x060f)))
            .expect("5.1 side channel mask should be supported");

        assert_eq!(
            &positions[..6],
            &[
                spa_sys::SPA_AUDIO_CHANNEL_FL,
                spa_sys::SPA_AUDIO_CHANNEL_FR,
                spa_sys::SPA_AUDIO_CHANNEL_FC,
                spa_sys::SPA_AUDIO_CHANNEL_LFE,
                spa_sys::SPA_AUDIO_CHANNEL_SL,
                spa_sys::SPA_AUDIO_CHANNEL_SR,
            ]
        );
    }

    #[test]
    fn maps_7_1_channels_in_source_interleave_order() {
        let positions = pipewire_channel_positions(pcm_spec(8, Some(0x063f)))
            .expect("7.1 channel mask should be supported");

        assert_eq!(
            &positions[..8],
            &[
                spa_sys::SPA_AUDIO_CHANNEL_FL,
                spa_sys::SPA_AUDIO_CHANNEL_FR,
                spa_sys::SPA_AUDIO_CHANNEL_FC,
                spa_sys::SPA_AUDIO_CHANNEL_LFE,
                spa_sys::SPA_AUDIO_CHANNEL_RL,
                spa_sys::SPA_AUDIO_CHANNEL_RR,
                spa_sys::SPA_AUDIO_CHANNEL_SL,
                spa_sys::SPA_AUDIO_CHANNEL_SR,
            ]
        );
    }

    #[test]
    fn maps_remaining_standard_wave_channel_positions_to_spa() {
        let positions = pipewire_channel_positions(pcm_spec(18, Some(0x0003_ffff)))
            .expect("all standard WAVE channel positions should be supported");

        assert_eq!(
            &positions[..18],
            &[
                spa_sys::SPA_AUDIO_CHANNEL_FL,
                spa_sys::SPA_AUDIO_CHANNEL_FR,
                spa_sys::SPA_AUDIO_CHANNEL_FC,
                spa_sys::SPA_AUDIO_CHANNEL_LFE,
                spa_sys::SPA_AUDIO_CHANNEL_RL,
                spa_sys::SPA_AUDIO_CHANNEL_RR,
                spa_sys::SPA_AUDIO_CHANNEL_FLC,
                spa_sys::SPA_AUDIO_CHANNEL_FRC,
                spa_sys::SPA_AUDIO_CHANNEL_RC,
                spa_sys::SPA_AUDIO_CHANNEL_SL,
                spa_sys::SPA_AUDIO_CHANNEL_SR,
                spa_sys::SPA_AUDIO_CHANNEL_TC,
                spa_sys::SPA_AUDIO_CHANNEL_TFL,
                spa_sys::SPA_AUDIO_CHANNEL_TFC,
                spa_sys::SPA_AUDIO_CHANNEL_TFR,
                spa_sys::SPA_AUDIO_CHANNEL_TRL,
                spa_sys::SPA_AUDIO_CHANNEL_TRC,
                spa_sys::SPA_AUDIO_CHANNEL_TRR,
            ]
        );
    }

    #[test]
    fn rejects_multichannel_audio_without_an_explicit_layout() {
        assert!(pipewire_channel_positions(pcm_spec(6, None)).is_err());
    }

    #[test]
    fn rejects_channel_masks_with_unknown_or_mismatched_positions() {
        assert!(pipewire_channel_positions(pcm_spec(6, Some(0x8000_003f))).is_err());
        assert!(pipewire_channel_positions(pcm_spec(8, Some(0x003f))).is_err());
    }

    #[test]
    fn exclusive_native_pcm_requires_native_pcm_mode() {
        assert!(should_attempt_pipewire_exclusive_native_pcm(true));
        assert!(!should_attempt_pipewire_exclusive_native_pcm(false));
    }

    #[test]
    fn pipewire_bit_perfect_requires_verified_exclusive_pcm_hardware_path_and_lossless_source() {
        assert!(pipewire_bit_perfect_is_verified(true, true, true));
        assert!(!pipewire_bit_perfect_is_verified(false, true, true));
        assert!(!pipewire_bit_perfect_is_verified(true, false, true));
        assert!(!pipewire_bit_perfect_is_verified(false, false, true));
        assert!(!pipewire_bit_perfect_is_verified(true, true, false));
    }

    #[test]
    fn pipewire_port_config_verification_requires_input_passthrough() {
        assert!(pipewire_port_config_values_are_passthrough(
            Some(spa_sys::SPA_DIRECTION_INPUT),
            Some(spa_sys::SPA_PARAM_PORT_CONFIG_MODE_passthrough),
        ));
        assert!(!pipewire_port_config_values_are_passthrough(
            Some(spa_sys::SPA_DIRECTION_OUTPUT),
            Some(spa_sys::SPA_PARAM_PORT_CONFIG_MODE_passthrough),
        ));
        assert!(!pipewire_port_config_values_are_passthrough(
            Some(spa_sys::SPA_DIRECTION_INPUT),
            Some(spa_sys::SPA_PARAM_PORT_CONFIG_MODE_dsp),
        ));
        assert!(!pipewire_port_config_values_are_passthrough(None, None));
    }

    #[test]
    fn pipewire_hardware_format_verification_requires_exact_pcm_format_and_layout() {
        use pipewire::spa::pod::serialize::PodSerializer;
        use pipewire::spa::pod::{Object, Pod, Value};

        let spec = pcm_spec(2, None);
        let positions = pipewire_channel_positions(spec).unwrap();
        let mut audio_info = spa::param::audio::AudioInfoRaw::new();
        audio_info.set_format(pipewire_audio_format(spec.sample_format));
        audio_info.set_rate(spec.sample_rate);
        audio_info.set_channels(spec.channels as u32);
        audio_info.set_position(positions);

        let value = Value::Object(Object {
            type_: spa_sys::SPA_TYPE_OBJECT_Format,
            id: spa_sys::SPA_PARAM_Format,
            properties: audio_info.into(),
        });
        let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
            .unwrap()
            .0
            .into_inner();
        let pod = Pod::from_bytes(&bytes).unwrap();

        assert!(pipewire_port_format_matches(pod, spec, &positions));

        let mismatched_rate = PcmSpec {
            sample_rate: 44_100,
            ..spec
        };
        assert!(!pipewire_port_format_matches(
            pod,
            mismatched_rate,
            &positions
        ));

        let mismatched_format = PcmSpec {
            sample_format: PcmSampleFormat::S32,
            ..spec
        };
        assert!(!pipewire_port_format_matches(
            pod,
            mismatched_format,
            &positions
        ));

        let mismatched_positions = [spa_sys::SPA_AUDIO_CHANNEL_FR, spa_sys::SPA_AUDIO_CHANNEL_FL];
        assert!(!pipewire_port_format_matches(
            pod,
            spec,
            &mismatched_positions
        ));
    }

    #[test]
    fn pipewire_hardware_path_requires_one_matching_input_port() {
        let matching = PipeWireHardwarePortStatus {
            node_id: 42,
            is_input: true,
            format_matches: AtomicBool::new(true),
        };
        assert!(pipewire_sink_has_single_matching_input_port(
            [&matching].into_iter(),
            42
        ));

        let mismatched = PipeWireHardwarePortStatus {
            node_id: 42,
            is_input: true,
            format_matches: AtomicBool::new(false),
        };
        assert!(!pipewire_sink_has_single_matching_input_port(
            [&mismatched].into_iter(),
            42
        ));

        let unrelated = PipeWireHardwarePortStatus {
            node_id: 43,
            is_input: true,
            format_matches: AtomicBool::new(true),
        };
        assert!(pipewire_sink_has_single_matching_input_port(
            [&matching, &unrelated].into_iter(),
            42
        ));
        assert!(pipewire_sink_has_single_matching_input_port(
            [&matching, &unrelated].into_iter(),
            43
        ));

        let second_input = PipeWireHardwarePortStatus {
            node_id: 42,
            is_input: true,
            format_matches: AtomicBool::new(true),
        };
        assert!(!pipewire_sink_has_single_matching_input_port(
            [&matching, &second_input].into_iter(),
            42
        ));
    }

    #[test]
    fn pipewire_hardware_path_requires_one_direct_sink_and_no_other_streams() {
        let mut links = HashMap::new();
        links.insert(1, (10, 42));
        links.insert(2, (10, 42));

        assert_eq!(
            pipewire_exclusive_hardware_sink_target(&links, 10),
            Some(42)
        );
        assert_eq!(pipewire_exclusive_hardware_sink_target(&links, 0), None);

        links.insert(3, (11, 42));
        assert_eq!(pipewire_exclusive_hardware_sink_target(&links, 10), None);

        links.remove(&3);
        links.insert(4, (10, 43));
        assert_eq!(pipewire_exclusive_hardware_sink_target(&links, 10), None);
    }

    #[test]
    fn pipewire_graph_rate_verification_requires_the_exact_source_rate() {
        assert!(pipewire_graph_rate_matches(1, 44_100, 44_100));
        assert!(pipewire_graph_rate_matches(2, 96_000, 48_000));
        assert!(!pipewire_graph_rate_matches(1, 48_000, 44_100));
        assert!(!pipewire_graph_rate_matches(0, 48_000, 48_000));
        assert!(!pipewire_graph_rate_matches(1, 0, 48_000));
    }

    #[test]
    fn pipewire_exclusive_pcm_requires_every_negotiated_condition() {
        let spec = pcm_spec(2, None);
        let status = AudioOutputStatus {
            state: AudioOutputState::Ready,
            sample_rate: Some(spec.sample_rate),
            channels: Some(spec.channels),
            sample_format: Some(spec.sample_format),
            native_pcm: true,
            ..AudioOutputStatus::default()
        };
        let matching_graph_rate = PipeWireGraphRateStatus::Observed {
            numerator: 1,
            denominator: spec.sample_rate,
            matches_source: true,
            stable: true,
        };

        assert!(pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            true,
            true,
            matching_graph_rate
        ));
        assert!(!pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            true,
            true,
            PipeWireGraphRateStatus::Pending
        ));
        assert!(!pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            true,
            true,
            PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: spec.sample_rate,
                matches_source: true,
                stable: false,
            }
        ));
        assert!(!pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            true,
            true,
            PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: 48_000,
                matches_source: false,
                stable: false,
            }
        ));
        assert!(!pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            true,
            false,
            matching_graph_rate
        ));
        assert!(!pipewire_exclusive_pcm_is_verified(
            &status,
            spec,
            false,
            true,
            matching_graph_rate
        ));

        let mut mismatched = status.clone();
        mismatched.sample_rate = Some(44_100);
        assert!(!pipewire_exclusive_pcm_is_verified(
            &mismatched,
            spec,
            true,
            true,
            matching_graph_rate
        ));

        let mut mismatched = status.clone();
        mismatched.sample_format = Some(PcmSampleFormat::F32);
        assert!(!pipewire_exclusive_pcm_is_verified(
            &mismatched,
            spec,
            true,
            true,
            matching_graph_rate
        ));

        let lossy_spec = PcmSpec {
            source_codec_is_lossless: false,
            ..spec
        };
        assert!(pipewire_exclusive_pcm_is_verified(
            &status,
            lossy_spec,
            true,
            true,
            matching_graph_rate
        ));
        assert!(!pipewire_bit_perfect_is_verified(
            true,
            true,
            lossy_spec.source_codec_is_lossless
        ));
    }

    #[test]
    fn clearing_negotiated_format_prevents_stale_output_status() {
        let mut status = AudioOutputStatus {
            state: AudioOutputState::Ready,
            sample_rate: Some(48_000),
            channels: Some(2),
            sample_format: Some(PcmSampleFormat::S16),
            native_pcm_requested: true,
            native_pcm: true,
            bit_perfect: true,
            exclusive_pcm_verified: true,
            hardware_path_verified: true,
            error: Some("stale error".to_owned()),
            ..AudioOutputStatus::default()
        };

        clear_negotiated_format(&mut status);

        assert_eq!(status.state, AudioOutputState::Ready);
        assert_eq!(status.sample_rate, None);
        assert_eq!(status.channels, None);
        assert_eq!(status.sample_format, None);
        assert!(status.native_pcm_requested);
        assert!(!status.native_pcm);
        assert!(!status.bit_perfect);
        assert!(!status.exclusive_pcm_verified);
        assert!(!status.hardware_path_verified);
        assert_eq!(status.pipewire_graph_rate, PipeWireGraphRateStatus::Pending);
        assert_eq!(status.error, None);
    }

    #[test]
    fn graph_rate_monitor_requires_three_consecutive_matching_samples() {
        let monitor = GraphRateMonitor::default();
        assert_eq!(monitor.snapshot(true), PipeWireGraphRateStatus::Pending);
        assert_eq!(
            monitor.snapshot(false),
            PipeWireGraphRateStatus::NotRequested
        );

        let generation = monitor.generation();
        monitor.report(generation, 1, 44_100, 44_100);
        assert_eq!(
            monitor.snapshot(true),
            PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: 44_100,
                matches_source: true,
                stable: false,
            }
        );

        monitor.report(generation, 1, 44_100, 44_100);
        assert!(matches!(
            monitor.snapshot(true),
            PipeWireGraphRateStatus::Observed {
                matches_source: true,
                stable: false,
                ..
            }
        ));

        monitor.report(generation, 1, 44_100, 44_100);
        assert_eq!(
            monitor.snapshot(true),
            PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: 44_100,
                matches_source: true,
                stable: true,
            }
        );
    }

    #[test]
    fn graph_rate_monitor_discards_samples_from_previous_stream_generations() {
        let monitor = GraphRateMonitor::default();
        let previous_generation = monitor.generation();
        for _ in 0..3 {
            monitor.report(previous_generation, 1, 44_100, 44_100);
        }
        assert!(matches!(
            monitor.snapshot(true),
            PipeWireGraphRateStatus::Observed {
                matches_source: true,
                stable: true,
                ..
            }
        ));

        monitor.invalidate();
        assert_eq!(monitor.snapshot(true), PipeWireGraphRateStatus::Pending);
        monitor.report(previous_generation, 1, 44_100, 44_100);
        assert_eq!(monitor.snapshot(true), PipeWireGraphRateStatus::Pending);

        let current_generation = monitor.generation();
        monitor.report_unavailable(current_generation);
        assert_eq!(monitor.snapshot(true), PipeWireGraphRateStatus::Unavailable);

        monitor.invalidate();
        assert_eq!(monitor.snapshot(true), PipeWireGraphRateStatus::Pending);
    }

    #[test]
    fn pipewire_normal_pcm_allows_format_conversion() {
        let flags = pipewire_stream_flags(false);

        assert!(!flags.contains(pw::stream::StreamFlags::NO_CONVERT));
        assert!(!flags.contains(pw::stream::StreamFlags::EXCLUSIVE));
    }

    #[test]
    fn pipewire_exclusive_native_pcm_requests_no_convert_mode() {
        let flags = pipewire_stream_flags(true);

        assert!(flags.contains(pw::stream::StreamFlags::NO_CONVERT));
        assert!(flags.contains(pw::stream::StreamFlags::EXCLUSIVE));
    }

    #[test]
    fn pipewire_session_reuse_requires_a_healthy_undrained_stream() {
        assert!(can_reuse_pipewire_session(AudioOutputState::Ready, false));
        assert!(can_reuse_pipewire_session(AudioOutputState::Paused, false));
        assert!(!can_reuse_pipewire_session(AudioOutputState::Ready, true));
        assert!(!can_reuse_pipewire_session(AudioOutputState::Paused, true));
        assert!(!can_reuse_pipewire_session(AudioOutputState::Failed, false));
        assert!(!can_reuse_pipewire_session(
            AudioOutputState::Disconnected,
            false
        ));
    }

    #[test]
    fn pipewire_runtime_reconnect_is_limited_to_failed_or_disconnected_streams() {
        assert!(should_reconnect_pipewire_after_write_error(
            AudioOutputState::Failed
        ));
        assert!(should_reconnect_pipewire_after_write_error(
            AudioOutputState::Disconnected
        ));
        assert!(!should_reconnect_pipewire_after_write_error(
            AudioOutputState::Ready
        ));
        assert!(!should_reconnect_pipewire_after_write_error(
            AudioOutputState::Paused
        ));
        assert!(!should_reconnect_pipewire_after_write_error(
            AudioOutputState::Connecting
        ));
        assert!(!should_reconnect_pipewire_after_write_error(
            AudioOutputState::Idle
        ));
    }

    #[test]
    fn drained_exclusive_session_retries_exclusive_native_pcm() {
        assert!(!should_fallback_after_exclusive_session(
            AudioOutputState::Ready,
            true
        ));
        assert!(!should_fallback_after_exclusive_session(
            AudioOutputState::Paused,
            true
        ));
    }

    #[test]
    fn interrupted_exclusive_session_falls_back_to_native_pcm() {
        assert!(should_fallback_after_exclusive_session(
            AudioOutputState::Failed,
            false
        ));
        assert!(should_fallback_after_exclusive_session(
            AudioOutputState::Disconnected,
            false
        ));
        assert!(!should_fallback_after_exclusive_session(
            AudioOutputState::Ready,
            false
        ));
        assert!(!should_fallback_after_exclusive_session(
            AudioOutputState::Paused,
            false
        ));
    }

    #[test]
    fn pipewire_output_format_detection_recognizes_integer_and_float_formats() {
        use super::pipewire_sample_format;
        use crate::audio::PcmSampleFormat;
        use pipewire::spa::param::audio::AudioFormat;

        assert_eq!(
            pipewire_sample_format(AudioFormat::S24LE),
            Some(PcmSampleFormat::S24)
        );
        assert_eq!(
            pipewire_sample_format(AudioFormat::S24BE),
            Some(PcmSampleFormat::S24)
        );
        assert_eq!(
            pipewire_sample_format(AudioFormat::F64LE),
            Some(PcmSampleFormat::F64)
        );
        assert_eq!(
            pipewire_sample_format(AudioFormat::F32BE),
            Some(PcmSampleFormat::F32)
        );
    }

    #[test]
    fn native_pipewire_formats_cover_all_decoded_sample_types() {
        use super::pipewire_audio_format;
        use crate::audio::PcmSampleFormat;

        let formats = [
            PcmSampleFormat::U8,
            PcmSampleFormat::U16,
            PcmSampleFormat::U24,
            PcmSampleFormat::U32,
            PcmSampleFormat::S8,
            PcmSampleFormat::S16,
            PcmSampleFormat::S24,
            PcmSampleFormat::S32,
            PcmSampleFormat::F32,
            PcmSampleFormat::F64,
        ];
        for format in formats {
            let _ = pipewire_audio_format(format);
        }
    }

    #[test]
    fn native_visualizer_conversion_handles_signed_24_and_32_bit_samples() {
        use super::native_sample_to_f32;
        use crate::audio::PcmSampleFormat;

        let s24_bytes = if cfg!(target_endian = "little") {
            [0, 0, 0x40]
        } else {
            [0x40, 0, 0]
        };
        let s32_bytes = 0x4000_0000_i32.to_ne_bytes();

        assert!((native_sample_to_f32(PcmSampleFormat::S24, &s24_bytes) - 0.5).abs() < 0.0001);
        assert!((native_sample_to_f32(PcmSampleFormat::S32, &s32_bytes) - 0.5).abs() < 0.0001);
    }

    #[test]
    fn pipewire_output_uses_requested_frames_and_respects_buffer_capacity() {
        assert_eq!(requested_output_frames(512, 16_384), 512);
        assert_eq!(requested_output_frames(32_768, 16_384), 16_384);
        assert_eq!(requested_output_frames(0, 16_384), 16_384);
    }

    #[test]
    fn visualizer_worker_publishes_levels_and_resets_without_blocking_audio() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(VISUALIZER_RING_CAPACITY);
        let levels: VisualizerSink =
            std::sync::Arc::new(std::array::from_fn(|_| AtomicU32::new(0.0_f32.to_bits())));
        let reset = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_levels = std::sync::Arc::clone(&levels);
        let worker_reset = std::sync::Arc::clone(&reset);
        let worker_stop = std::sync::Arc::clone(&stop);
        let worker_diagnostics = std::sync::Arc::new(super::VisualizerDiagnostics::default());
        let worker = thread::spawn(move || {
            run_visualizer_worker(
                consumer,
                worker_levels,
                48_000,
                worker_reset,
                worker_stop,
                worker_diagnostics,
            );
        });

        let push_deadline = Instant::now() + Duration::from_secs(1);
        for frame in 0..1_600 {
            let time = frame as f32 / 48_000.0;
            let mut pending = (TAU * 1_000.0 * time).sin() * 0.8;
            loop {
                match producer.push(pending) {
                    Ok(()) => break,
                    Err(rtrb::PushError::Full(sample)) => {
                        pending = sample;
                        assert!(
                            Instant::now() < push_deadline,
                            "visualizer worker did not drain its ring buffer"
                        );
                        thread::yield_now();
                    }
                }
            }
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        while peak(&levels) <= 0.5 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(peak(&levels) > 0.5);

        reset.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(1);
        while peak(&levels) != 0.0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(peak(&levels), 0.0);

        stop.store(true, Ordering::Release);
        worker
            .join()
            .expect("visualizer worker should stop cleanly");
        assert_eq!(levels.len(), VISUALIZER_BANDS);
    }
}
