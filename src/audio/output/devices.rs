use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputDevice {
    pub id: String,
    pub label: String,
    pub alsa_device: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemAudioSink {
    pub node_name: String,
    pub description: String,
    pub device_api: Option<String>,
    pub alsa_device: Option<String>,
    pub alsa_card: Option<u32>,
    pub active_route: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SinkObject {
    id: String,
    name: String,
    is_default: bool,
}

const WPCTL_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const AUDIO_DEVICE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(6);

fn run_command_with_timeout(command: &mut Command, timeout: Duration) -> Option<String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _reader = match thread::Builder::new()
        .name("neyva-wpctl-output".to_owned())
        .spawn(move || {
            let mut stdout = stdout;
            let mut output = String::new();
            let result = stdout.read_to_string(&mut output).ok().map(|_| output);
            let _ = sender.send(result);
        }) {
        Ok(reader) => reader,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    if !status.success() {
        return None;
    }

    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

fn run_wpctl_until(arguments: &[&str], deadline: Instant) -> Option<String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }

    let mut command = Command::new("wpctl");
    command.args(arguments);
    run_command_with_timeout(&mut command, remaining.min(WPCTL_COMMAND_TIMEOUT))
}

fn parse_object_id(value: &str) -> Option<String> {
    value
        .trim()
        .trim_start_matches('*')
        .trim_end_matches('.')
        .parse::<u32>()
        .ok()
        .map(|id| id.to_string())
}

fn parse_sink_list(output: &str) -> Vec<SinkObject> {
    let mut sinks = Vec::new();
    for line in output.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.is_empty() {
            continue;
        }
        let (id_index, is_default) = if fields[0] == "*" {
            (1, true)
        } else {
            (0, fields.contains(&"*"))
        };
        let Some(id) = fields
            .get(id_index)
            .and_then(|value| parse_object_id(value))
        else {
            continue;
        };
        let Some(name) = fields.get(id_index + 1) else {
            continue;
        };
        if name.starts_with("Audio/") || name.eq_ignore_ascii_case("name") {
            continue;
        }
        sinks.push(SinkObject {
            id,
            name: (*name).to_owned(),
            is_default,
        });
    }
    sinks
}

fn parse_status_sink_list(output: &str) -> Vec<SinkObject> {
    let mut in_sinks = false;
    let mut sinks = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed == "Sinks:" {
            in_sinks = true;
            continue;
        }
        if !in_sinks {
            continue;
        }
        if [
            "Sources:",
            "Filters:",
            "Streams:",
            "Devices:",
            "Video",
            "Settings:",
        ]
        .contains(&trimmed)
        {
            break;
        }
        let fields = trimmed.split_whitespace().collect::<Vec<_>>();
        if fields.is_empty() {
            continue;
        }
        let (id_index, is_default) = if fields[0] == "*" {
            (1, true)
        } else {
            (0, fields[0].starts_with('*'))
        };
        let Some(id) = fields
            .get(id_index)
            .and_then(|value| parse_object_id(value))
        else {
            continue;
        };
        let Some(name) = fields.get(id_index + 1) else {
            continue;
        };
        sinks.push(SinkObject {
            id,
            name: (*name).to_owned(),
            is_default,
        });
    }
    sinks
}

fn property(output: &str, key: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (name, value) = line.trim().split_once('=')?;
        let name = name.trim().trim_start_matches('*').trim();
        (name == key).then(|| {
            value
                .trim()
                .trim_matches('"')
                .trim_matches(char::from(39))
                .to_owned()
        })
    })
}

fn numeric_alsa_card(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok()
}

fn direct_alsa_card_number(output: &str) -> Option<u32> {
    property(output, "api.alsa.pcm.card")
        .or_else(|| property(output, "api.alsa.card"))
        .or_else(|| property(output, "alsa.card"))
        .and_then(|value| numeric_alsa_card(&value))
        .or_else(|| {
            property(output, "api.alsa.path").and_then(|path| {
                path.strip_prefix("hw:")?
                    .split(',')
                    .next()
                    .and_then(numeric_alsa_card)
            })
        })
}

fn direct_alsa_device(output: &str) -> Option<String> {
    if property(output, "api.alsa.split.position").is_some() {
        return None;
    }

    let path = property(output, "api.alsa.path");
    let card = property(output, "api.alsa.pcm.card")
        .or_else(|| property(output, "api.alsa.card"))
        .or_else(|| property(output, "alsa.card"));
    let device = property(output, "api.alsa.pcm.device")
        .or_else(|| property(output, "api.alsa.device"))
        .or_else(|| property(output, "alsa.device"));
    let subdevice = property(output, "api.alsa.pcm.subdevice")
        .and_then(|value| value.parse::<u32>().ok())
        .map(|value| value.to_string());

    if let Some(path) = path.filter(|path| path.starts_with("hw:")) {
        let path = if path.contains(',') {
            path
        } else if let Some(device) = device {
            format!("{path},{device}")
        } else if subdevice.is_some() {
            return None;
        } else {
            return Some(path);
        };
        let path_components = path.strip_prefix("hw:")?.split(',').count();
        return Some(if path_components == 2 {
            subdevice.map_or(path.clone(), |subdevice| format!("{path},{subdevice}"))
        } else {
            path
        });
    }

    let card = card?;
    let device = device?;
    Some(match subdevice {
        Some(subdevice) => format!("hw:{card},{device},{subdevice}"),
        None => format!("hw:{card},{device}"),
    })
}

fn parse_active_route(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|line| {
            if line.starts_with('*') && line.contains(':') {
                return true;
            }

            let mut fields = line.split_whitespace();
            matches!(fields.next(), Some("*"))
                && fields
                    .next()
                    .and_then(|id| id.parse::<u32>().ok())
                    .is_some()
                && fields
                    .next()
                    .is_some_and(|direction| matches!(direction, "INPUT" | "OUTPUT"))
        })
        .map(str::to_owned)
}

fn active_route_description(route: &str) -> Option<String> {
    if let Some((_, description)) = route.split_once('(') {
        let description = description
            .split(',')
            .next()?
            .trim()
            .trim_end_matches(')')
            .trim();
        return (!description.is_empty()).then(|| description.to_owned());
    }

    let mut fields = route.split_whitespace();
    if fields.next()? != "*" {
        return None;
    }
    fields.next()?.parse::<u32>().ok()?;
    let direction = fields.next()?;
    if !matches!(direction, "INPUT" | "OUTPUT") {
        return None;
    }

    let description = route
        .split_once(direction)?
        .1
        .trim()
        .split('[')
        .next()?
        .trim();
    (!description.is_empty()).then(|| description.to_owned())
}

fn parse_route_device_description(output: &str) -> Option<String> {
    let header = output.lines().map(str::trim).find(|line| {
        line.starts_with("Routes for node ") || line.starts_with("Routes for device ")
    })?;

    let description = if let Some((_, rest)) = header.split_once("(parent device ") {
        let (_, description) = rest.split_once(": ")?;
        description.strip_suffix("):").unwrap_or(description)
    } else {
        let (_, description) = header.split_once(" (")?;
        description.strip_suffix("):").unwrap_or(description)
    };
    let description = description.trim();
    (!description.is_empty()).then(|| description.to_owned())
}

fn output_device_label(output: &str, node_name: &str, route_output: Option<&str>) -> String {
    let device_description = route_output
        .and_then(parse_route_device_description)
        .or_else(|| property(output, "device.description"))
        .or_else(|| property(output, "node.description"))
        .or_else(|| property(output, "device.nick"))
        .or_else(|| property(output, "node.nick"))
        .unwrap_or_else(|| node_name.to_owned());

    let Some(port_description) = route_output
        .and_then(parse_active_route)
        .and_then(|route| active_route_description(&route))
    else {
        return device_description;
    };

    if port_description.eq_ignore_ascii_case(&device_description) {
        return device_description;
    }

    let prefix = format!("{port_description} - ");
    if device_description
        .to_lowercase()
        .starts_with(&prefix.to_lowercase())
    {
        return device_description;
    }

    format!("{port_description} - {device_description}")
}

fn route_output(id: &str, deadline: Instant) -> Option<String> {
    run_wpctl_until(&["get-route", id], deadline)
}

fn inspect_sink(sink: &SinkObject, deadline: Instant) -> Option<SystemAudioSink> {
    let output = run_wpctl_until(&["inspect", "--associated", &sink.id], deadline)?;
    let node_name = property(&output, "node.name").unwrap_or_else(|| sink.name.clone());
    let route_output = route_output(&sink.id, deadline);
    let active_route = route_output.as_deref().and_then(parse_active_route);
    let description = output_device_label(&output, &node_name, route_output.as_deref());
    let device_api = property(&output, "device.api");
    let is_bluetooth = node_name.starts_with("bluez")
        || device_api.as_deref() == Some("bluez5")
        || property(&output, "device.form-factor")
            .is_some_and(|value| value.eq_ignore_ascii_case("bluetooth"));
    let alsa_device = (!is_bluetooth)
        .then(|| direct_alsa_device(&output))
        .flatten();
    let alsa_card = (!is_bluetooth)
        .then(|| direct_alsa_card_number(&output))
        .flatten();

    Some(SystemAudioSink {
        node_name,
        description,
        device_api,
        alsa_device,
        alsa_card,
        active_route,
    })
}

fn sink_objects(deadline: Instant) -> Vec<SinkObject> {
    run_wpctl_until(&["list", "audio", "sinks"], deadline)
        .map(|output| parse_sink_list(&output))
        .filter(|sinks| !sinks.is_empty())
        .or_else(|| {
            run_wpctl_until(&["status", "--name"], deadline)
                .map(|output| parse_status_sink_list(&output))
        })
        .unwrap_or_default()
}

#[cfg(feature = "alsa-direct")]
fn fixed_sink_matches(sink: &SinkObject, info: &SystemAudioSink, fixed_name: &str) -> bool {
    if let Some(requested_card) = fixed_name.strip_prefix("hw:") {
        return info.alsa_device.as_deref() == Some(fixed_name)
            || (!requested_card.contains(',')
                && info
                    .alsa_card
                    .is_some_and(|number| number.to_string() == requested_card));
    }

    sink.name == fixed_name || info.node_name == fixed_name
}

#[cfg(feature = "alsa-direct")]
pub(crate) fn resolve_system_sink(fixed_name: Option<&str>) -> Option<SystemAudioSink> {
    let deadline = Instant::now() + AUDIO_DEVICE_DISCOVERY_TIMEOUT;
    let sinks = sink_objects(deadline);

    if let Some(name) = fixed_name {
        return sinks.iter().find_map(|sink| {
            let info = inspect_sink(sink, deadline)?;
            fixed_sink_matches(sink, &info, name).then_some(info)
        });
    }

    if let Some(selected) = sinks.iter().find(|sink| sink.is_default) {
        return inspect_sink(selected, deadline);
    }

    let output = run_wpctl_until(
        &["inspect", "--associated", "@DEFAULT_AUDIO_SINK@"],
        deadline,
    )?;
    let node_name = property(&output, "node.name")?;
    let route_output = route_output("@DEFAULT_AUDIO_SINK@", deadline);
    let active_route = route_output.as_deref().and_then(parse_active_route);
    let description = output_device_label(&output, &node_name, route_output.as_deref());
    let device_api = property(&output, "device.api");
    let is_bluetooth = node_name.starts_with("bluez")
        || device_api.as_deref() == Some("bluez5")
        || property(&output, "device.form-factor")
            .is_some_and(|value| value.eq_ignore_ascii_case("bluetooth"));
    Some(SystemAudioSink {
        node_name,
        description,
        device_api,
        alsa_device: (!is_bluetooth)
            .then(|| direct_alsa_device(&output))
            .flatten(),
        alsa_card: (!is_bluetooth)
            .then(|| direct_alsa_card_number(&output))
            .flatten(),
        active_route,
    })
}

pub fn available_audio_output_devices() -> Vec<AudioOutputDevice> {
    let deadline = Instant::now() + AUDIO_DEVICE_DISCOVERY_TIMEOUT;
    let mut devices = Vec::new();
    for sink in sink_objects(deadline) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(info) = inspect_sink(&sink, deadline) else {
            continue;
        };
        if devices
            .iter()
            .any(|device: &AudioOutputDevice| device.id == format!("sink:{}", info.node_name))
        {
            continue;
        }
        devices.push(AudioOutputDevice {
            id: format!("sink:{}", info.node_name),
            label: info.description,
            alsa_device: info.alsa_device,
        });
    }
    devices.sort_by_key(|device| device.label.to_lowercase());
    devices
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "alsa-direct")]
    use super::{SinkObject, SystemAudioSink, fixed_sink_matches};
    use super::{
        active_route_description, direct_alsa_card_number, direct_alsa_device, output_device_label,
        parse_active_route, parse_route_device_description, parse_sink_list,
        parse_status_sink_list, property,
    };

    #[cfg(feature = "alsa-direct")]
    #[test]
    fn resolves_a_saved_hardware_device_to_its_system_sink() {
        let sink = SinkObject {
            id: "42".to_owned(),
            name: "alsa_output.internal".to_owned(),
            is_default: false,
        };
        let info = SystemAudioSink {
            node_name: "alsa_output.internal".to_owned(),
            description: "Built-in Audio".to_owned(),
            device_api: Some("alsa".to_owned()),
            alsa_device: Some("hw:1,0".to_owned()),
            alsa_card: Some(1),
            active_route: None,
        };

        assert!(fixed_sink_matches(&sink, &info, "hw:1,0"));
        assert!(fixed_sink_matches(&sink, &info, "hw:1"));
        let other_pcm = SystemAudioSink {
            alsa_device: Some("hw:1,2".to_owned()),
            ..info.clone()
        };
        assert!(!fixed_sink_matches(&sink, &other_pcm, "hw:1,0"));
        assert!(!fixed_sink_matches(&sink, &info, "hw:2,0"));
        assert!(fixed_sink_matches(&sink, &info, "alsa_output.internal"));
    }

    #[test]
    fn parses_wireplumber_sink_listing_and_default_marker() {
        let sinks = parse_sink_list(
            r#"42 alsa_output.pci-0000_00_1f.3.analog-stereo Audio/Sink *
43 bluez_output.headset Audio/Sink
"#,
        );
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].id, "42");
        assert!(sinks[0].is_default);
        assert_eq!(sinks[1].name, "bluez_output.headset");
        assert!(!sinks[1].is_default);
    }

    #[test]
    fn parses_legacy_wireplumber_status_sink_listing() {
        let sinks = parse_status_sink_list(
            r#"Audio
  Sinks:
    * 42. Built-in-Audio [vol: 0.5]
      43. USB-DAC [vol: 1.0]
  Sources:
    * 44. Microphone
"#,
        );
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].id, "42");
        assert!(sinks[0].is_default);
        assert_eq!(sinks[1].name, "USB-DAC");
    }

    #[test]
    fn parses_modern_wireplumber_route_output() {
        let output = r#"Routes for node 54 (parent device 40: WH-CH520):
Active profile index: 2 (Headset)
Reported Route assignments:
  logical device 0
    -> route 0 (profile 2: Headset)
Available route choices:
  * 0 OUTPUT  Headphones [available] prio=9900
    1 OUTPUT  Handsfree [available] prio=9000
"#;
        let route = parse_active_route(output).unwrap();
        assert_eq!(route, "* 0 OUTPUT  Headphones [available] prio=9900");
        assert_eq!(
            active_route_description(&route).as_deref(),
            Some("Headphones")
        );
        assert_eq!(
            parse_route_device_description(output).as_deref(),
            Some("WH-CH520")
        );
    }

    #[test]
    fn formats_output_device_labels_like_gnome_audio_settings() {
        let headphones = r#"device.name = "bluez_card.headset"
"#;
        let headphone_route = r#"Routes for node 54 (parent device 40: WH-CH520):
Available route choices:
  * 0 OUTPUT  Headphones [available] prio=9900
"#;
        assert_eq!(
            output_device_label(headphones, "bluez_output.headset", Some(headphone_route)),
            "Headphones - WH-CH520"
        );

        let built_in_audio = r#"node.name = "alsa_output.pci-0000_00_1f.3.analog-stereo"
"#;
        let line_out_route = r#"Routes for node 42 (parent device 30: Built-in Audio):
Available route choices:
  * 0 OUTPUT  Line Out [available] prio=10000
"#;
        assert_eq!(
            output_device_label(
                built_in_audio,
                "alsa_output.pci-0000_00_1f.3.analog-stereo",
                Some(line_out_route)
            ),
            "Line Out - Built-in Audio"
        );
    }

    #[test]
    fn falls_back_to_device_description_without_an_active_route() {
        let output = r#"device.description = "USB Audio"
node.description = "USB Audio Analog Stereo"
"#;
        assert_eq!(
            output_device_label(output, "alsa_output.usb-device", None),
            "USB Audio"
        );
    }

    #[test]
    fn avoids_duplicating_an_existing_port_prefix() {
        let output = r#"device.description = "Line Out - Built-in Audio"
"#;
        let route = r#"Routes for node 42 (parent device 30: Built-in Audio):
Available route choices:
  * 0 OUTPUT  Line Out [available] prio=10000
"#;
        assert_eq!(
            output_device_label(output, "alsa_output.internal", Some(route)),
            "Line Out - Built-in Audio"
        );
    }

    #[test]
    fn parses_properties_with_wireplumber_inspect_markers() {
        let output = r#"* device.description = "Built-in Audio"
  node.name = "alsa_output.internal"
"#;
        assert_eq!(
            property(output, "device.description").as_deref(),
            Some("Built-in Audio")
        );
        assert_eq!(
            output_device_label(output, "alsa_output.internal", None),
            "Built-in Audio"
        );
    }

    #[test]
    fn maps_pipewire_alsa_properties_to_hardware_pcm() {
        let inspection = r#"node.name = "alsa_output.test.stereo"
node.description = "Built-in Speakers"
api.alsa.path = "hw:1"
api.alsa.pcm.device = "0"
"#;
        assert_eq!(direct_alsa_device(inspection).as_deref(), Some("hw:1,0"));
        assert_eq!(direct_alsa_card_number(inspection), Some(1));
        assert_eq!(
            property(inspection, "node.description").as_deref(),
            Some("Built-in Speakers")
        );
    }

    #[test]
    fn reads_numeric_card_from_api_alsa_card_property() {
        assert_eq!(direct_alsa_card_number(r#"api.alsa.card = "4""#), Some(4));
    }

    #[test]
    fn reads_numeric_card_from_hardware_pcm_path() {
        assert_eq!(
            direct_alsa_card_number(r#"api.alsa.path = "hw:3,1""#),
            Some(3)
        );
        assert_eq!(
            direct_alsa_card_number(r#"api.alsa.path = "hw:CARD=USB,DEV=0""#),
            None
        );
    }

    #[test]
    fn resolves_legacy_alsa_card_and_device_property_names() {
        let output = r#"alsa.card = "3"
alsa.device = "2"
"#;
        assert_eq!(direct_alsa_card_number(output), Some(3));
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:3,2"));
    }

    #[test]
    fn maps_api_alsa_subdevice_with_a_card_only_hardware_path() {
        let output = r#"api.alsa.path = "hw:1"
api.alsa.pcm.device = "0"
api.alsa.pcm.subdevice = "2"
"#;
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:1,0,2"));
    }

    #[test]
    fn maps_api_alsa_subdevice_with_a_complete_card_device_path() {
        let output = r#"api.alsa.path = "hw:2,0"
api.alsa.pcm.subdevice = "1"
"#;
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:2,0,1"));
    }

    #[test]
    fn maps_api_alsa_subdevice_without_an_explicit_hardware_path() {
        let output = r#"api.alsa.card = "3"
api.alsa.pcm.device = "2"
api.alsa.pcm.subdevice = "4"
"#;
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:3,2,4"));
    }

    #[test]
    fn preserves_a_full_hardware_path_without_duplicating_subdevice() {
        let output = r#"api.alsa.path = "hw:1,0,2"
api.alsa.pcm.subdevice = "3"
"#;
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:1,0,2"));
    }

    #[test]
    fn ignores_non_numeric_alsa_subdevice_metadata() {
        let output = r#"api.alsa.path = "hw:1,0"
api.alsa.pcm.subdevice = "default"
"#;
        assert_eq!(direct_alsa_device(output).as_deref(), Some("hw:1,0"));
    }

    #[test]
    fn keeps_full_alsa_path_without_rebuilding_it() {
        let inspection = r#"api.alsa.path = "hw:1,2"
api.alsa.pcm.device = "0"
"#;
        assert_eq!(direct_alsa_device(inspection).as_deref(), Some("hw:1,2"));
    }

    #[test]
    fn requires_both_alsa_card_and_pcm_device_when_path_is_missing() {
        assert_eq!(direct_alsa_device(r#"api.alsa.card = "1""#), None);
        assert_eq!(
            direct_alsa_device(
                r#"api.alsa.card = "1"
api.alsa.pcm.device = "2"
"#
            )
            .as_deref(),
            Some("hw:1,2")
        );
    }

    #[test]
    fn does_not_map_virtual_split_or_non_hardware_sinks_to_direct_alsa() {
        assert_eq!(direct_alsa_device(r#"api.alsa.path = "plughw:1,0""#), None);
        assert_eq!(
            direct_alsa_device(
                r#"api.alsa.path = "hw:1,0"
api.alsa.split.position = "[ FL, FR ]"
"#
            ),
            None
        );
    }

    #[test]
    fn parses_the_active_wireplumber_route() {
        let routes = r#"Routes:
  * 0: analog-output-headphones (Headphones, priority: 9900, available: yes)
    1: analog-output-speaker (Speaker, priority: 10000, available: no)
"#;
        assert_eq!(
            parse_active_route(routes).as_deref(),
            Some("* 0: analog-output-headphones (Headphones, priority: 9900, available: yes)")
        );
    }
}

#[cfg(unix)]
#[cfg(test)]
mod command_timeout_tests {
    use super::run_command_with_timeout;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn command_output_is_collected() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'audio devices'"]);

        assert_eq!(
            run_command_with_timeout(&mut command, Duration::from_secs(1)).as_deref(),
            Some("audio devices")
        );
    }

    #[test]
    fn command_output_larger_than_a_pipe_buffer_is_drained() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%*s' 131072 ''"]);

        let output = run_command_with_timeout(&mut command, Duration::from_secs(1));
        assert_eq!(output.map(|output| output.len()), Some(131_072));
    }

    #[test]
    fn slow_command_is_terminated_after_its_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 5"]);
        let started = Instant::now();

        assert_eq!(
            run_command_with_timeout(&mut command, Duration::from_millis(50)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
