use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chromaprint::{Algorithm, Fingerprinter};
use serde::{Deserialize, Serialize};

use crate::audio::TrackDecoder;
use crate::database::ScannedTrack;

const ACOUSTID_CLIENT_KEY: &str = "02SDaRQlAH";
const ACOUSTID_LOOKUP_URL: &str = "https://api.acoustid.org/v2/lookup";
const USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "/",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);
const REQUEST_INTERVAL: Duration = Duration::from_millis(400);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const RETRY_DEFAULT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const MIN_AUDIO_DURATION: Duration = Duration::from_secs(5);
const MAX_AUDIO_DURATION: Duration = Duration::from_secs(2 * 60 * 60);
const MIN_MATCH_SCORE: f64 = 0.85;
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IdentifiedMetadata {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    release_year: Option<i32>,
}

#[derive(Default)]
struct RequestGate {
    last_request: Option<Instant>,
    retry_after: Option<Instant>,
}

#[derive(Deserialize)]
struct LookupResponse {
    status: String,
    #[serde(default)]
    results: Vec<LookupResult>,
}

#[derive(Deserialize)]
struct LookupResult {
    score: f64,
    #[serde(default)]
    recordings: Vec<Recording>,
}

#[derive(Deserialize)]
struct Recording {
    title: Option<String>,
    #[serde(default)]
    artists: Vec<RecordingArtist>,
    #[serde(default)]
    releasegroups: Vec<ReleaseGroup>,
}

#[derive(Deserialize)]
struct RecordingArtist {
    name: String,
    joinphrase: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseGroup {
    title: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    firstreleasedate: Option<String>,
}

static CLIENT: OnceLock<ureq::Agent> = OnceLock::new();
static REQUEST_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});

fn client() -> &'static ureq::Agent {
    CLIENT.get_or_init(|| {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent(USER_AGENT)
            .build();
        ureq::Agent::new_with_config(config)
    })
}

fn encode_form_component(value: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn fingerprint_audio(path: &Path) -> Option<(String, u64)> {
    let mut decoder = TrackDecoder::open(path).ok()?;
    let mut fingerprinter = Fingerprinter::new(Algorithm::default());
    let mut started = false;
    let mut stream_spec = None;
    let mut decoded_duration = Duration::ZERO;

    while let Some(block) = decoder.next_block().ok()? {
        let spec = block.spec();
        let channels = u16::try_from(spec.channels).ok()?;
        let current_spec = (spec.sample_rate, channels);

        if let Some(expected_spec) = stream_spec {
            if current_spec != expected_spec {
                return None;
            }
        } else {
            fingerprinter.start(spec.sample_rate, channels).ok()?;
            stream_spec = Some(current_spec);
            started = true;
        }

        let frames = block.frames();
        if frames == 0 {
            continue;
        }
        decoded_duration = decoded_duration.saturating_add(Duration::from_secs_f64(
            frames as f64 / f64::from(spec.sample_rate),
        ));
        if decoded_duration > MAX_AUDIO_DURATION {
            return None;
        }

        let pcm = block
            .samples()
            .iter()
            .map(|sample| ((*sample).clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
            .collect::<Vec<_>>();
        fingerprinter.feed(&pcm).ok()?;
    }

    if !started || decoded_duration < MIN_AUDIO_DURATION {
        return None;
    }
    fingerprinter.finish().ok()?;
    if fingerprinter.fingerprint().is_empty() {
        return None;
    }

    Some((fingerprinter.encode(), decoded_duration.as_secs().max(1)))
}

fn recording_artist(artists: &[RecordingArtist]) -> Option<String> {
    let mut artist = String::new();
    for item in artists {
        let name = item.name.trim();
        if name.is_empty() {
            continue;
        }
        if !artist.is_empty() {
            artist.push_str(item.joinphrase.as_deref().unwrap_or(" & "));
        }
        artist.push_str(name);
    }
    (!artist.is_empty()).then_some(artist)
}

fn parse_release_year(value: Option<&str>) -> Option<i32> {
    let year = value?.get(..4)?.parse::<i32>().ok()?;
    (year >= 0).then_some(year)
}

fn metadata_from_response(response: LookupResponse) -> Option<IdentifiedMetadata> {
    if response.status != "ok" {
        return None;
    }

    let mut results = response.results;
    results.sort_by(|left, right| right.score.total_cmp(&left.score));
    for result in results {
        if result.score < MIN_MATCH_SCORE {
            break;
        }
        for recording in result.recordings {
            let title = recording
                .title
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            let artist = recording_artist(&recording.artists);
            let release_group = recording
                .releasegroups
                .iter()
                .find(|release| {
                    release
                        .kind
                        .as_deref()
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("album"))
                })
                .or_else(|| recording.releasegroups.first());
            let album = release_group
                .and_then(|release| release.title.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let release_year = release_group
                .and_then(|release| parse_release_year(release.firstreleasedate.as_deref()));

            if title.is_some() || artist.is_some() || album.is_some() {
                return Some(IdentifiedMetadata {
                    title,
                    artist,
                    album,
                    release_year,
                });
            }
        }
    }
    None
}

fn lookup_fingerprint(
    fingerprint: &str,
    duration_seconds: u64,
) -> Result<Option<IdentifiedMetadata>, ()> {
    let body = format!(
        "client={}&duration={duration_seconds}&fingerprint={}&meta={}",
        encode_form_component(ACOUSTID_CLIENT_KEY),
        encode_form_component(fingerprint),
        encode_form_component("recordings releasegroups")
    );
    let mut gate = REQUEST_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    let request_wait = gate
        .last_request
        .map(|last| REQUEST_INTERVAL.saturating_sub(now.saturating_duration_since(last)))
        .unwrap_or_default();
    let retry_wait = gate
        .retry_after
        .map(|retry_after| retry_after.saturating_duration_since(now))
        .unwrap_or_default();
    let wait = request_wait.max(retry_wait);
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }

    gate.last_request = Some(Instant::now());
    let mut response = match client()
        .post(ACOUSTID_LOOKUP_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .send(body.as_bytes())
    {
        Ok(response) => response,
        Err(error) => {
            tracing::debug!(%error, "AcoustID fingerprint lookup failed");
            return Err(());
        }
    };

    let status = response.status().as_u16();
    if status == 429 || status == 503 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(RETRY_DEFAULT)
            .min(Duration::from_secs(600));
        gate.retry_after = Instant::now().checked_add(retry_after);
        tracing::debug!(status, ?retry_after, "AcoustID requested a lookup cooldown");
        return Err(());
    }
    if status != 200 {
        tracing::debug!(status, "AcoustID returned a non-success response");
        return Err(());
    }

    let response = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_json::<LookupResponse>()
        .map_err(|error| {
            tracing::debug!(%error, "Could not parse the AcoustID lookup response");
        })?;
    if response.status != "ok" {
        tracing::debug!(status = %response.status, "AcoustID rejected the fingerprint lookup");
        return Err(());
    }

    Ok(metadata_from_response(response))
}

fn lookup_cached(path: &Path, track: &ScannedTrack) -> Option<IdentifiedMetadata> {
    let persistent_key = format!(
        "{}\0{}\0{}",
        path.to_string_lossy(),
        track.file_size_bytes,
        track
            .modified_at_unix_ns
            .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    );
    if let Some(metadata) = crate::library::remote_cache::read(
        "identification",
        &persistent_key,
        POSITIVE_CACHE_TTL,
        NEGATIVE_CACHE_TTL,
    ) {
        return metadata;
    }

    let (fingerprint, duration) = fingerprint_audio(path)?;
    let fingerprint_cache_key = format!("{duration}\\0{fingerprint}");
    if let Some(metadata) = crate::library::remote_cache::read(
        "identification-fingerprint",
        &fingerprint_cache_key,
        POSITIVE_CACHE_TTL,
        NEGATIVE_CACHE_TTL,
    ) {
        if let Err(error) = crate::library::remote_cache::write(
            "identification",
            &persistent_key,
            metadata.as_ref(),
        ) {
            tracing::debug!(%error, "Could not refresh the AcoustID file cache");
        }
        return metadata;
    }

    match lookup_fingerprint(&fingerprint, duration) {
        Ok(metadata) => {
            for (namespace, cache_key) in [
                ("identification", persistent_key.as_str()),
                ("identification-fingerprint", fingerprint_cache_key.as_str()),
            ] {
                if let Err(error) =
                    crate::library::remote_cache::write(namespace, cache_key, metadata.as_ref())
                {
                    tracing::debug!(%error, namespace, "Could not persist the AcoustID lookup cache");
                }
            }
            metadata
        }
        Err(()) => None,
    }
}

pub(crate) fn enrich_missing_metadata(path: &Path, track: &mut ScannedTrack) -> bool {
    let filename_title = path
        .file_stem()
        .and_then(|value| value.to_str())
        .map(str::trim);
    let title_is_fallback = track.title.trim().is_empty()
        || filename_title.is_some_and(|filename| filename.eq_ignore_ascii_case(track.title.trim()));
    if track.artist.is_some() && track.album.is_some() && !title_is_fallback {
        return false;
    }

    let Some(identified) = lookup_cached(path, track) else {
        return false;
    };
    let mut changed = false;

    if track.artist.is_none()
        && let Some(artist) = identified.artist
    {
        track.artist = Some(artist);
        changed = true;
    }
    if track.album_artist.is_none() {
        track.album_artist = track.artist.clone();
        changed |= track.album_artist.is_some();
    }
    if track.album.is_none()
        && let Some(album) = identified.album
    {
        track.album = Some(album);
        changed = true;
    }
    if track.release_year.is_none()
        && let Some(year) = identified.release_year
    {
        track.release_year = Some(year);
        changed = true;
    }

    if title_is_fallback && let Some(title) = identified.title {
        track.title = title;
        changed = true;
    }

    if changed {
        tracing::info!(
            path = %path.display(),
            "Filled missing track metadata using AcoustID"
        );
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::{LookupResponse, metadata_from_response};

    #[test]
    fn selects_high_confidence_recording_and_album_metadata() -> anyhow::Result<()> {
        let response: LookupResponse = serde_json::from_str(
            r#"{
                "status": "ok",
                "results": [{
                    "score": 0.98,
                    "recordings": [{
                        "id": "recording-id",
                        "title": "Recognized Song",
                        "artists": [{"id": "artist-id", "name": "Example Artist"}],
                        "releasegroups": [{
                            "id": "release-group-id",
                            "type": "Album",
                            "title": "Example Album",
                            "firstreleasedate": "1998-04-12"
                        }]
                    }]
                }]
            }"#,
        )?;
        let metadata = metadata_from_response(response).expect("high-confidence result");
        assert_eq!(metadata.title.as_deref(), Some("Recognized Song"));
        assert_eq!(metadata.artist.as_deref(), Some("Example Artist"));
        assert_eq!(metadata.album.as_deref(), Some("Example Album"));
        assert_eq!(metadata.release_year, Some(1998));
        Ok(())
    }

    #[test]
    fn rejects_low_confidence_recording_matches() -> anyhow::Result<()> {
        let response: LookupResponse = serde_json::from_str(
            r#"{
                "status": "ok",
                "results": [{
                    "score": 0.72,
                    "recordings": [{
                        "title": "Possible Song",
                        "artists": [{"name": "Possible Artist"}]
                    }]
                }]
            }"#,
        )?;
        assert!(metadata_from_response(response).is_none());
        Ok(())
    }
}
