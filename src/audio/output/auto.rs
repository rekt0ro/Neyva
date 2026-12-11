use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};

use super::output::{
    AudioBackendKind, AudioOutput, AudioOutputConfig, AudioOutputState, SystemAudioSink,
    VisualizerSink, resolve_system_sink,
};
use super::output_pipewire::PipeWireOutput;
use super::{PcmBlock, PcmSpec};

const OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn is_alsa_route(route: &SystemAudioSink) -> bool {
    route.device_api.as_deref() == Some("alsa")
        || route.node_name.starts_with("alsa_output")
        || route.alsa_device.is_some()
        || route.alsa_card.is_some()
}

fn should_hold_alsa_route(
    backend: AudioBackendKind,
    native_pcm: bool,
    route: Option<&SystemAudioSink>,
) -> bool {
    backend == AudioBackendKind::AlsaDirect && native_pcm && route.is_some_and(is_alsa_route)
}

fn should_use_direct_alsa_output(
    native_pcm: bool,
    use_pipewire: bool,
    route: Option<&SystemAudioSink>,
) -> bool {
    native_pcm && !use_pipewire && route.is_some_and(|route| route.alsa_device.is_some())
}

fn should_fallback_to_pipewire_after_alsa_error(
    backend: AudioBackendKind,
    native_pcm: bool,
    state: AudioOutputState,
) -> bool {
    backend == AudioBackendKind::AlsaDirect
        && native_pcm
        && matches!(
            state,
            AudioOutputState::Failed | AudioOutputState::Disconnected
        )
}

fn should_update_monitored_route(
    current: Option<&SystemAudioSink>,
    next: Option<&SystemAudioSink>,
    hold_alsa_route: bool,
) -> bool {
    if !hold_alsa_route {
        return true;
    }

    match (current, next) {
        (Some(_), None) => false,
        (Some(current), Some(next)) if is_alsa_route(next) => {
            same_alsa_hardware_route_changed(Some(current), Some(next))
                && !(current.active_route.is_some() && next.active_route.is_none())
        }
        (Some(_), Some(_)) => false,
        _ => true,
    }
}

fn same_alsa_hardware(current: &SystemAudioSink, next: &SystemAudioSink) -> bool {
    match (current.alsa_device.as_deref(), next.alsa_device.as_deref()) {
        (Some(current_device), Some(next_device)) => current_device == next_device,
        _ => current.alsa_card.is_some() && current.alsa_card == next.alsa_card,
    }
}

fn same_alsa_hardware_route_changed(
    previous: Option<&SystemAudioSink>,
    next: Option<&SystemAudioSink>,
) -> bool {
    let (Some(previous), Some(next)) = (previous, next) else {
        return false;
    };

    same_alsa_hardware(previous, next)
        && (previous.node_name != next.node_name || previous.active_route != next.active_route)
}

pub struct AutoOutput {
    config: AudioOutputConfig,
    fixed_sink: Option<String>,
    route: Arc<Mutex<Option<SystemAudioSink>>>,
    hold_alsa_route: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    monitor: Option<JoinHandle<()>>,
    output: Option<Box<dyn AudioOutput>>,
    active_route: Option<SystemAudioSink>,
    pipewire_only_route: Option<SystemAudioSink>,
    active_spec: Option<PcmSpec>,
    visualizer_sink: Option<VisualizerSink>,
    volume: f32,
}

impl AutoOutput {
    pub fn new(config: AudioOutputConfig, fixed_sink: Option<String>) -> Result<Self> {
        let initial_route = resolve_system_sink(fixed_sink.as_deref());
        let route = Arc::new(Mutex::new(initial_route.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let monitor_route = Arc::clone(&route);
        let initial_hold_alsa_route =
            should_hold_alsa_route(config.backend, config.native_pcm, initial_route.as_ref());
        let hold_alsa_route = Arc::new(AtomicBool::new(initial_hold_alsa_route));
        let monitor_hold_alsa_route = Arc::clone(&hold_alsa_route);
        let monitor_stop = Arc::clone(&stop);
        let monitor_sink = fixed_sink.clone();
        let monitor = thread::Builder::new()
            .name("neyva-output-monitor".to_owned())
            .spawn(move || {
                while !monitor_stop.load(Ordering::Acquire) {
                    let next = resolve_system_sink(monitor_sink.as_deref());
                    if let Ok(mut current) = monitor_route.lock()
                        && should_update_monitored_route(
                            current.as_ref(),
                            next.as_ref(),
                            monitor_hold_alsa_route.load(Ordering::Acquire),
                        )
                    {
                        *current = next;
                    }
                    thread::sleep(OUTPUT_POLL_INTERVAL);
                }
            })?;

        let volume = if config.native_pcm {
            1.0
        } else {
            config.volume
        };
        Ok(Self {
            config,
            fixed_sink,
            route,
            hold_alsa_route,
            stop,
            monitor: Some(monitor),
            output: None,
            active_route: None,
            pipewire_only_route: None,
            active_spec: None,
            visualizer_sink: None,
            volume,
        })
    }

    fn route_snapshot(&self) -> Option<SystemAudioSink> {
        self.route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn create_output(
        &self,
        route: Option<&SystemAudioSink>,
        spec: PcmSpec,
    ) -> Result<Box<dyn AudioOutput>> {
        let force_pipewire = self
            .pipewire_only_route
            .as_ref()
            .is_some_and(|forced_route| Some(forced_route) == route);
        let use_pipewire = !self.config.native_pcm || force_pipewire;

        if let Some(alsa_device) = route
            .filter(|route| {
                should_use_direct_alsa_output(self.config.native_pcm, use_pipewire, Some(*route))
            })
            .and_then(|route| route.alsa_device.as_deref())
        {
            let mut alsa_config = self.config.clone();
            if alsa_config.mixer_control.trim().is_empty() {
                alsa_config.mixer_control = "Master".to_owned();
            }
            alsa_config.backend = AudioBackendKind::AlsaDirect;
            alsa_config.device = Some(alsa_device.to_owned());
            alsa_config.volume = self.volume;

            match super::output_alsa::AlsaDirectOutput::new_with_card(
                alsa_config,
                route.and_then(|route| route.alsa_card),
            ) {
                Ok(mut output) => match output.prepare(spec) {
                    Ok(()) => {
                        if let Some(sink) = self.visualizer_sink.as_ref() {
                            output.set_visualizer_sink(Arc::clone(sink));
                        }
                        tracing::info!(
                            system_output = %route.map_or("unknown", |route| route.description.as_str()),
                            device = %alsa_device,
                            sample_rate = spec.sample_rate,
                            channels = spec.channels,
                            bit_perfect = output.status().bit_perfect,
                            "Auto output selected direct ALSA"
                        );
                        return Ok(Box::new(output));
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            system_output = %route.map_or("unknown", |route| route.description.as_str()),
                            "Direct ALSA is unavailable for the system output; falling back to PipeWire"
                        );
                    }
                },
                Err(error) => {
                    tracing::warn!(
                        %error,
                        system_output = %route.map_or("unknown", |route| route.description.as_str()),
                        "Could not open the system output through direct ALSA; falling back to PipeWire"
                    );
                }
            }
        } else if force_pipewire {
            tracing::info!(
                system_output = %route.map_or("unknown", |route| route.description.as_str()),
                "System output route changed on the same ALSA device; using PipeWire to honor the selected port"
            );
        } else if !self.config.native_pcm {
            tracing::info!(
                system_output = %route.map_or_else(
                    || self.fixed_sink.as_deref().unwrap_or("system default").to_owned(),
                    |route| route.description.clone()
                ),
                "Native PCM is disabled; using PipeWire system routing to preserve desktop audio controls"
            );
        }

        if !self.config.native_pcm
            && self
                .fixed_sink
                .as_deref()
                .is_some_and(|device| device.starts_with("hw:"))
            && route.is_none()
        {
            anyhow::bail!(
                "The saved ALSA device {} is not available through the PipeWire system audio graph",
                self.fixed_sink.as_deref().unwrap_or_default()
            );
        }

        let output_config = pipewire_config(&self.config, route, self.fixed_sink.as_deref());
        let mut output = PipeWireOutput::new(output_config)?;
        if let Some(sink) = self.visualizer_sink.as_ref() {
            output.set_visualizer_sink(Arc::clone(sink));
        }
        if !self.config.native_pcm {
            output.set_volume(self.volume)?;
        }
        tracing::info!(
            system_output = %route.map_or_else(
                || self.fixed_sink.as_deref().unwrap_or("system default").to_owned(),
                |route| route.description.clone()
            ),
            "Auto output selected PipeWire routing"
        );
        Ok(Box::new(output))
    }

    fn fallback_to_pipewire_after_alsa_error(
        &mut self,
        spec: PcmSpec,
        operation: &'static str,
        in_flight_frames: Option<usize>,
        error: anyhow::Error,
    ) -> Result<()> {
        let Some(output_status) = self.output.as_ref().map(|output| output.status()) else {
            return Err(error);
        };
        if !should_fallback_to_pipewire_after_alsa_error(
            output_status.backend,
            self.config.native_pcm,
            output_status.state,
        ) {
            return Err(error);
        }

        let route = self.active_route.clone();
        self.pipewire_only_route = route.clone();
        drop(self.output.take());

        let mut output = match self.create_output(route.as_ref(), spec) {
            Ok(output) => output,
            Err(fallback_error) => {
                return Err(anyhow::anyhow!(
                    "Direct ALSA {operation} failed: {error:#}; PipeWire fallback failed: {fallback_error:#}"
                ));
            }
        };
        if let Some(sink) = self.visualizer_sink.as_ref() {
            output.set_visualizer_sink(Arc::clone(sink));
        }
        self.output = Some(output);
        self.active_spec = Some(spec);

        tracing::warn!(
            operation = operation,
            error = %error,
            system_output = %route.as_ref().map_or("unknown", |route| route.description.as_str()),
            in_flight_frames = ?in_flight_frames,
            "Direct ALSA runtime output failed; switched to PipeWire"
        );
        Ok(())
    }

    fn ensure_route(&mut self, spec: PcmSpec) -> Result<()> {
        let route = self.route_snapshot();
        if self.output.is_some() && route == self.active_route && self.active_spec == Some(spec) {
            return Ok(());
        }

        tracing::info!(
            previous_backend = ?self.output.as_ref().map(|output| output.status().backend),
            previous_route = ?self.active_route,
            next_route = ?route,
            previous_spec = ?self.active_spec,
            next_spec = ?spec,
            "Reconfiguring automatic audio output"
        );

        if same_alsa_hardware_route_changed(self.active_route.as_ref(), route.as_ref()) {
            self.pipewire_only_route = route.clone();
        } else if self.pipewire_only_route.as_ref() != route.as_ref() {
            self.pipewire_only_route = None;
        }

        let should_hold_alsa_route =
            should_hold_alsa_route(self.config.backend, self.config.native_pcm, route.as_ref());
        self.hold_alsa_route
            .store(should_hold_alsa_route, Ordering::Release);

        if let Some(mut previous_output) = self.output.take() {
            if let Err(error) = previous_output.drain() {
                tracing::debug!(%error, "Could not drain the previous output during automatic device switching");
            }
            drop(previous_output);
        }

        let mut output = self.create_output(route.as_ref(), spec)?;
        if let Some(sink) = self.visualizer_sink.as_ref() {
            output.set_visualizer_sink(Arc::clone(sink));
        }
        self.output = Some(output);
        self.active_route = route;
        self.active_spec = Some(spec);
        Ok(())
    }
}

impl AudioOutput for AutoOutput {
    fn write(&mut self, block: PcmBlock) -> Result<()> {
        let spec = block.spec();
        let in_flight_frames = block.frames();
        self.ensure_route(spec)?;
        let result = self
            .output
            .as_mut()
            .context("Automatic audio output was not initialized")?
            .write(block);
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.fallback_to_pipewire_after_alsa_error(
                spec,
                "write",
                Some(in_flight_frames),
                error,
            ),
        }
    }

    fn pause(&mut self) -> Result<()> {
        let result = match self.output.as_mut() {
            Some(output) => output.pause(),
            None => Ok(()),
        };
        if let Err(error) = result {
            let Some(spec) = self.active_spec else {
                return Err(error);
            };
            self.fallback_to_pipewire_after_alsa_error(spec, "pause", None, error)?;
            return self
                .output
                .as_mut()
                .context("PipeWire fallback output was not initialized")?
                .pause();
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if let Some(spec) = self.active_spec {
            self.ensure_route(spec)?;
        }
        let result = match self.output.as_mut() {
            Some(output) => output.resume(),
            None => Ok(()),
        };
        if let Err(error) = result {
            let Some(spec) = self.active_spec else {
                return Err(error);
            };
            self.fallback_to_pipewire_after_alsa_error(spec, "resume", None, error)?;
            return self
                .output
                .as_mut()
                .context("PipeWire fallback output was not initialized")?
                .resume();
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let result = match self.output.as_mut() {
            Some(output) => output.flush(),
            None => Ok(()),
        };
        if let Err(error) = result {
            let Some(spec) = self.active_spec else {
                return Err(error);
            };
            self.fallback_to_pipewire_after_alsa_error(spec, "flush", None, error)?;
            return self
                .output
                .as_mut()
                .context("PipeWire fallback output was not initialized")?
                .flush();
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        match self.output.as_mut() {
            Some(output) => output.drain(),
            None => Ok(()),
        }
    }

    fn set_volume(&mut self, volume: f32) -> Result<()> {
        self.volume = if self.config.native_pcm { 1.0 } else { volume };
        match self.output.as_mut() {
            Some(output) => output.set_volume(self.volume),
            None => Ok(()),
        }
    }

    fn status(&self) -> super::output::AudioOutputStatus {
        self.output.as_ref().map_or_else(
            || super::output::AudioOutputStatus {
                backend: self.config.backend,
                native_pcm_requested: self.config.native_pcm,
                volume: self.volume,
                ..super::output::AudioOutputStatus::default()
            },
            |output| output.status(),
        )
    }

    fn playback_delay(&self) -> Duration {
        self.output
            .as_ref()
            .map_or(Duration::ZERO, |output| output.playback_delay())
    }

    fn visualizer_levels(&self) -> [f32; super::VISUALIZER_BANDS] {
        self.output
            .as_ref()
            .map_or([0.0; super::VISUALIZER_BANDS], |output| {
                output.visualizer_levels()
            })
    }

    fn set_visualizer_sink(&mut self, sink: VisualizerSink) -> bool {
        self.visualizer_sink = Some(Arc::clone(&sink));
        match self.output.as_mut() {
            Some(output) => output.set_visualizer_sink(sink),
            None => true,
        }
    }
}

impl Drop for AutoOutput {
    fn drop(&mut self) {
        self.hold_alsa_route.store(false, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        if let Some(monitor) = self.monitor.take() {
            let _ = monitor.join();
        }
    }
}

fn pipewire_config(
    config: &AudioOutputConfig,
    route: Option<&SystemAudioSink>,
    fixed_sink: Option<&str>,
) -> AudioOutputConfig {
    let mut output = config.clone();
    output.backend = AudioBackendKind::PipeWire;
    output.device = route
        .map(|route| route.node_name.clone())
        .or_else(|| fixed_sink.map(str::to_owned));
    output
}

#[cfg(test)]
mod tests {
    use super::{
        AudioBackendKind, AudioOutputState, SystemAudioSink, same_alsa_hardware_route_changed,
        should_fallback_to_pipewire_after_alsa_error, should_hold_alsa_route,
        should_update_monitored_route, should_use_direct_alsa_output,
    };

    fn sink_with_hardware(
        node_name: &str,
        route: Option<&str>,
        alsa_device: Option<&str>,
        alsa_card: Option<u32>,
    ) -> SystemAudioSink {
        SystemAudioSink {
            node_name: node_name.to_owned(),
            description: node_name.to_owned(),
            device_api: Some(if node_name.starts_with("bluez") {
                "bluez5".to_owned()
            } else {
                "alsa".to_owned()
            }),
            alsa_device: alsa_device.map(str::to_owned),
            alsa_card,
            active_route: route.map(str::to_owned),
        }
    }

    fn sink(node_name: &str, route: Option<&str>, alsa_device: &str) -> SystemAudioSink {
        let alsa_card = alsa_device
            .strip_prefix("hw:")
            .and_then(|device| device.split(',').next())
            .and_then(|card| card.parse().ok());
        sink_with_hardware(node_name, route, Some(alsa_device), alsa_card)
    }

    #[test]
    fn keeps_the_cached_route_when_wireplumber_temporarily_hides_a_reserved_device() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");
        let incomplete = SystemAudioSink {
            node_name: speakers.node_name.clone(),
            description: "Built-in Audio".to_owned(),
            device_api: Some("alsa".to_owned()),
            alsa_device: None,
            alsa_card: None,
            active_route: None,
        };
        let headphones = sink("alsa_output.internal", Some("* 1: headphones"), "hw:0,0");
        let usb_dac = sink("alsa_output.usb", Some("* 0: analog"), "hw:1,0");

        assert!(!should_update_monitored_route(Some(&speakers), None, true));
        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&incomplete),
            true
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&headphones),
            true
        ));
        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&usb_dac),
            true
        ));
        assert!(should_update_monitored_route(Some(&speakers), None, false));
    }

    #[test]
    fn keeps_the_active_alsa_device_when_reservation_changes_the_default_sink() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");
        let usb_dac = sink("alsa_output.usb", Some("* 0: analog"), "hw:2,0");

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&usb_dac),
            true
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&usb_dac),
            false
        ));
    }

    #[test]
    fn detects_an_active_port_change_on_the_same_alsa_device() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");
        let headphones = sink("alsa_output.internal", Some("* 1: headphones"), "hw:0,0");

        assert!(same_alsa_hardware_route_changed(
            Some(&speakers),
            Some(&headphones)
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&headphones),
            true
        ));
    }

    #[test]
    fn keeps_the_active_alsa_card_when_pcm_device_paths_are_unavailable() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 3: line out"), None, Some(0));
        let usb_headset =
            sink_with_hardware("alsa_output.usb", Some("* 1: speakers"), None, Some(2));

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&usb_headset),
            true
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&usb_headset),
            false
        ));
        assert!(!same_alsa_hardware_route_changed(
            Some(&speakers),
            Some(&usb_headset)
        ));
    }

    #[test]
    fn detects_a_port_change_on_the_same_alsa_card_without_pcm_device_paths() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 3: line out"), None, Some(0));
        let headphones = sink_with_hardware(
            "alsa_output.internal",
            Some("* 4: headphones"),
            None,
            Some(0),
        );

        assert!(same_alsa_hardware_route_changed(
            Some(&speakers),
            Some(&headphones)
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&headphones),
            true
        ));
    }

    #[test]
    fn ignores_bluetooth_default_fallback_while_alsa_route_is_locked() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 3: line out"), None, Some(0));
        let bluetooth = sink_with_hardware("bluez_output.headphones", None, None, None);

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&bluetooth),
            true
        ));
        assert!(!same_alsa_hardware_route_changed(
            Some(&speakers),
            Some(&bluetooth)
        ));
    }

    #[test]
    fn runtime_pipewire_fallback_requires_failed_native_alsa_direct_output() {
        assert!(should_fallback_to_pipewire_after_alsa_error(
            AudioBackendKind::AlsaDirect,
            true,
            AudioOutputState::Failed
        ));
        assert!(should_fallback_to_pipewire_after_alsa_error(
            AudioBackendKind::AlsaDirect,
            true,
            AudioOutputState::Disconnected
        ));
        assert!(!should_fallback_to_pipewire_after_alsa_error(
            AudioBackendKind::AlsaDirect,
            true,
            AudioOutputState::Ready
        ));
        assert!(!should_fallback_to_pipewire_after_alsa_error(
            AudioBackendKind::AlsaDirect,
            false,
            AudioOutputState::Failed
        ));
        assert!(!should_fallback_to_pipewire_after_alsa_error(
            AudioBackendKind::PipeWire,
            true,
            AudioOutputState::Failed
        ));
    }

    #[test]
    fn normal_alsa_playback_uses_pipewire_without_holding_the_hardware_route() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");

        assert!(!should_hold_alsa_route(
            AudioBackendKind::AlsaDirect,
            false,
            Some(&speakers)
        ));
        assert!(!should_use_direct_alsa_output(
            false,
            false,
            Some(&speakers)
        ));
    }

    #[test]
    fn direct_alsa_output_requires_native_pcm_and_an_available_hardware_route() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");

        assert!(should_hold_alsa_route(
            AudioBackendKind::AlsaDirect,
            true,
            Some(&speakers)
        ));
        assert!(should_use_direct_alsa_output(true, false, Some(&speakers)));
        assert!(!should_use_direct_alsa_output(true, true, Some(&speakers)));
        assert!(!should_use_direct_alsa_output(true, false, None));
    }

    #[test]
    fn follows_bluetooth_when_it_is_the_selected_route_at_playback_start() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 3: line out"), None, Some(0));
        let bluetooth = sink_with_hardware("bluez_output.headphones", None, None, None);

        assert!(!should_hold_alsa_route(
            AudioBackendKind::AlsaDirect,
            true,
            Some(&bluetooth)
        ));
        assert!(should_update_monitored_route(
            Some(&speakers),
            Some(&bluetooth),
            false
        ));
    }

    #[test]
    fn keeps_the_alsa_route_when_fallback_metadata_loses_the_card_number() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 0: line out"), None, Some(0));
        let usb_headset = SystemAudioSink {
            node_name: "alsa_output.usb".to_owned(),
            description: "USB Headset".to_owned(),
            device_api: Some("alsa".to_owned()),
            alsa_device: None,
            alsa_card: None,
            active_route: Some("* 0: speakers".to_owned()),
        };

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&usb_headset),
            true
        ));
    }

    #[test]
    fn recognizes_an_alsa_route_when_all_device_metadata_is_temporarily_missing() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 0: line out"), None, Some(0));
        let usb_headset = SystemAudioSink {
            node_name: "alsa_output.usb".to_owned(),
            description: "USB Headset".to_owned(),
            device_api: None,
            alsa_device: None,
            alsa_card: None,
            active_route: Some("* 0: speakers".to_owned()),
        };

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&usb_headset),
            true
        ));
    }

    #[test]
    fn keeps_the_alsa_route_locked_when_output_falls_back_to_pipewire() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 0: line out"), None, Some(0));

        assert!(should_hold_alsa_route(
            AudioBackendKind::AlsaDirect,
            true,
            Some(&speakers)
        ));
        assert!(!should_hold_alsa_route(
            AudioBackendKind::PipeWire,
            true,
            Some(&speakers)
        ));
    }

    #[test]
    fn ignores_a_pipewire_virtual_sink_while_alsa_route_is_locked() {
        let speakers =
            sink_with_hardware("alsa_output.internal", Some("* 0: line out"), None, Some(0));
        let effects = SystemAudioSink {
            node_name: "easyeffects_sink".to_owned(),
            description: "EasyEffects".to_owned(),
            device_api: Some("filter-chain".to_owned()),
            alsa_device: None,
            alsa_card: None,
            active_route: None,
        };

        assert!(!should_update_monitored_route(
            Some(&speakers),
            Some(&effects),
            true
        ));
    }

    #[test]
    fn does_not_force_pipewire_when_the_hardware_device_changes() {
        let speakers = sink("alsa_output.internal", Some("* 0: speaker"), "hw:0,0");
        let usb_dac = sink("alsa_output.usb", Some("* 0: analog"), "hw:1,0");

        assert!(!same_alsa_hardware_route_changed(
            Some(&speakers),
            Some(&usb_dac)
        ));
    }
}
