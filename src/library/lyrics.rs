use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

const BASE_URL: &str = "https://lrclib.net/api";
const AMLL_BASE_URL: &str = "https://api.amll.dev/v1";
const USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "/",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);
const REQUEST_INTERVAL: Duration = Duration::from_millis(700);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const SYNCED_CACHE_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);
const PLAIN_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const AMLL_CACHE_TTL: Duration = SYNCED_CACHE_TTL;
const AMLL_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const AMLL_UNAVAILABLE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const SYNCED_CACHE_NAMESPACE: &str = "lyrics-synced";
const PLAIN_CACHE_NAMESPACE: &str = "lyrics-plain";
const NEGATIVE_CACHE_NAMESPACE: &str = "lyrics-negative";
const AMLL_CACHE_NAMESPACE: &str = "lyrics-amll";
const AMLL_UNAVAILABLE_CACHE_NAMESPACE: &str = "lyrics-amll-unavailable";

#[derive(Default)]
struct RequestGate {
    last_request: Option<Instant>,
    retry_after: Option<Instant>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsResponse {
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    duration: Option<f64>,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
    lyricsfile: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FetchedLyrics {
    pub(crate) text: String,
    pub(crate) synchronized: bool,
    #[serde(default)]
    pub(crate) ttml: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TimedLyricsLine {
    pub(crate) start: Duration,
    pub(crate) end: Option<Duration>,
    pub(crate) text: String,
}

impl LyricsResponse {
    fn into_lyrics(self) -> Option<FetchedLyrics> {
        let lyricsfile_plain = self
            .lyricsfile
            .as_deref()
            .and_then(parse_lrclib_lyricsfile_plain);
        if let Some(lyricsfile) = self.lyricsfile.as_deref()
            && let Some(lines) = parse_lrclib_lyricsfile(lyricsfile)
        {
            return Some(FetchedLyrics {
                text: timed_lyrics_to_lrc(&lines),
                synchronized: true,
                ttml: Some(ttml_from_timed_lines(&lines)),
            });
        }
        if let Some(text) = self
            .synced_lyrics
            .filter(|lyrics| !lyrics.trim().is_empty())
        {
            return Some(FetchedLyrics {
                text,
                synchronized: true,
                ttml: None,
            });
        }
        self.plain_lyrics
            .filter(|lyrics| !lyrics.trim().is_empty())
            .or(lyricsfile_plain)
            .map(|text| FetchedLyrics {
                text,
                synchronized: false,
                ttml: None,
            })
    }

    fn has_lyrics(&self) -> bool {
        self.synced_lyrics
            .as_deref()
            .is_some_and(|lyrics| !lyrics.trim().is_empty())
            || self
                .plain_lyrics
                .as_deref()
                .is_some_and(|lyrics| !lyrics.trim().is_empty())
            || self.lyricsfile.as_deref().is_some_and(|lyrics| {
                parse_lrclib_lyricsfile(lyrics).is_some()
                    || parse_lrclib_lyricsfile_plain(lyrics).is_some()
            })
    }

    fn has_synced_lyrics(&self) -> bool {
        self.synced_lyrics
            .as_deref()
            .is_some_and(|lyrics| !lyrics.trim().is_empty())
            || self
                .lyricsfile
                .as_deref()
                .is_some_and(|lyrics| parse_lrclib_lyricsfile(lyrics).is_some())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestError {
    NotFound,
    Unavailable,
}

static CLIENT: OnceLock<ureq::Agent> = OnceLock::new();
static LRCLIB_REQUEST_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static AMLL_REQUEST_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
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

fn encode_query_component(value: &str) -> String {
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

fn build_lookup_url(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_ms: Option<i64>,
) -> String {
    let mut query = format!(
        "track_name={}&artist_name={}",
        encode_query_component(track_name),
        encode_query_component(artist_name)
    );

    if let Some(album_name) = album_name.map(str::trim).filter(|album| !album.is_empty()) {
        query.push_str("&album_name=");
        query.push_str(&encode_query_component(album_name));
    }

    if let Some(duration_ms) = duration_ms.filter(|duration| *duration > 0) {
        let duration_seconds = duration_ms.saturating_add(500) / 1_000;
        if (1..=3_600).contains(&duration_seconds) {
            query.push_str("&duration=");
            query.push_str(&duration_seconds.to_string());
        }
    }

    format!("{BASE_URL}/get?{query}")
}

fn build_search_url(track_name: &str, artist_name: &str) -> String {
    format!(
        "{BASE_URL}/search?track_name={}&artist_name={}",
        encode_query_component(track_name),
        encode_query_component(artist_name)
    )
}

fn request_json<T: DeserializeOwned>(
    url: &str,
    gate: &mut RequestGate,
    service: &'static str,
) -> Result<T, RequestError> {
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
    let mut response = match client().get(url).call() {
        Ok(response) => response,
        Err(error) => {
            gate.last_request = Some(Instant::now());
            tracing::debug!(service, %error, "Could not fetch online lyrics");
            return Err(RequestError::Unavailable);
        }
    };
    gate.last_request = Some(Instant::now());
    let status = response.status().as_u16();
    if status == 429 || status == 503 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(30)
            .min(600);
        gate.retry_after = Instant::now().checked_add(Duration::from_secs(retry_after));
        tracing::debug!(
            service,
            status,
            retry_after,
            "Lyrics service requested a lookup cooldown"
        );
        return Err(RequestError::Unavailable);
    }
    if status == 404 {
        return Err(RequestError::NotFound);
    }
    if status != 200 {
        tracing::debug!(
            service,
            status,
            "Lyrics service returned a non-success response"
        );
        return Err(RequestError::Unavailable);
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_json::<T>()
        .map_err(|error| {
            tracing::debug!(service, %error, "Could not parse the lyrics service response");
            RequestError::Unavailable
        })
}

#[derive(Deserialize)]
struct LrclibLyricsfile {
    #[serde(default)]
    lines: Vec<LrclibLyricsfileLine>,
    plain: Option<String>,
}

#[derive(Deserialize)]
struct LrclibLyricsfileLine {
    text: Option<String>,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
}

fn parse_lrclib_lyricsfile_plain(contents: &str) -> Option<String> {
    if contents.len() as u64 > MAX_RESPONSE_BYTES {
        return None;
    }

    let document: LrclibLyricsfile = yaml_serde::from_str(contents).ok()?;
    let text = document.plain?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn parse_lrclib_lyricsfile(contents: &str) -> Option<Vec<TimedLyricsLine>> {
    if contents.len() as u64 > MAX_RESPONSE_BYTES {
        return None;
    }

    let document: LrclibLyricsfile = yaml_serde::from_str(contents).ok()?;
    let mut lines = document
        .lines
        .into_iter()
        .map(|line| {
            let start_ms = line.start_ms?;
            if line.end_ms.is_some_and(|end_ms| end_ms < start_ms) {
                return None;
            }
            let start = Duration::from_millis(start_ms);
            let text = line.text?.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                return None;
            }
            let end = line.end_ms.map(Duration::from_millis);
            Some(TimedLyricsLine { start, end, text })
        })
        .collect::<Option<Vec<_>>>()?;

    if lines.is_empty() {
        return None;
    }
    lines.sort_by_key(|line| line.start);
    Some(lines)
}

fn parse_ttml_time(value: &str) -> Option<Duration> {
    let value = value.trim();
    let seconds = if let Some(milliseconds) = value.strip_suffix("ms") {
        milliseconds.parse::<f64>().ok()? / 1_000.0
    } else if let Some(seconds) = value.strip_suffix('s') {
        seconds.parse::<f64>().ok()?
    } else {
        let parts = value.split(':').collect::<Vec<_>>();
        match parts.as_slice() {
            [seconds] => seconds.parse::<f64>().ok()?,
            [minutes, seconds] => {
                let minutes = minutes.parse::<u64>().ok()?;
                let seconds = seconds.parse::<f64>().ok()?;
                if seconds >= 60.0 {
                    return None;
                }
                minutes as f64 * 60.0 + seconds
            }
            [hours, minutes, seconds] => {
                let hours = hours.parse::<u64>().ok()?;
                let minutes = minutes.parse::<u64>().ok()?;
                let seconds = seconds.parse::<f64>().ok()?;
                if minutes >= 60 || seconds >= 60.0 {
                    return None;
                }
                hours as f64 * 3_600.0 + minutes as f64 * 60.0 + seconds
            }
            _ => return None,
        }
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

fn ttml_local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

#[derive(Default)]
struct TtmlLineBuilder {
    start: Option<Duration>,
    end: Option<Duration>,
    span_start: Option<Duration>,
    span_end: Option<Duration>,
    text: String,
}

impl TtmlLineBuilder {
    fn add_span_timing(&mut self, start: Option<Duration>, end: Option<Duration>) {
        if let Some(start) = start {
            self.span_start = Some(self.span_start.map_or(start, |current| current.min(start)));
        }
        if let Some(end) = end {
            self.span_end = Some(self.span_end.map_or(end, |current| current.max(end)));
        }
    }

    fn finish(self) -> Option<TimedLyricsLine> {
        let start = self.start.or(self.span_start)?;
        let text = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return None;
        }
        let end = self.end.or(self.span_end).filter(|end| *end >= start);
        Some(TimedLyricsLine { start, end, text })
    }
}

fn ttml_is_auxiliary_span(element: &BytesStart<'_>) -> bool {
    element.attributes().flatten().any(|attribute| {
        ttml_local_name(attribute.key.as_ref()) == "role"
            && matches!(attribute.value.as_ref(), "x-translation" | "x-roman")
    })
}

fn ttml_timing_from_attributes(element: &BytesStart<'_>) -> (Option<Duration>, Option<Duration>) {
    let mut start = None;
    let mut end = None;
    for attribute in element.attributes().flatten() {
        let key = ttml_local_name(attribute.key.as_ref());
        let value = attribute.value.as_ref();
        match key {
            "begin" => start = parse_ttml_time(value),
            "end" => end = parse_ttml_time(value),
            _ => {}
        }
    }
    (start, end)
}

fn decode_ttml_reference(reference: &str) -> Option<char> {
    match reference {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "apos" => Some('\''),
        "quot" => Some('"'),
        _ if reference.starts_with("#x") || reference.starts_with("#X") => {
            char::from_u32(u32::from_str_radix(&reference[2..], 16).ok()?)
        }
        _ if reference.starts_with('#') => char::from_u32(reference[1..].parse::<u32>().ok()?),
        _ => None,
    }
}

pub(crate) fn parse_ttml(contents: &str) -> Option<Vec<TimedLyricsLine>> {
    if contents.trim().is_empty() || contents.len() as u64 > MAX_RESPONSE_BYTES {
        return None;
    }
    let mut reader = Reader::from_str(contents);
    reader.config_mut().trim_text(false);
    let mut xml_version = XmlVersion::default();
    let mut current: Option<TtmlLineBuilder> = None;
    let mut ignored_depth = 0usize;
    let mut lines = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Decl(declaration)) => {
                if let Ok(version) = declaration.xml_version() {
                    xml_version = version;
                }
            }
            Ok(Event::Start(element)) => {
                if ignored_depth > 0 {
                    ignored_depth += 1;
                    continue;
                }
                let element_name = element.name();
                let name = ttml_local_name(element_name.as_ref());
                if name == "p" {
                    if current.is_some() {
                        return None;
                    }
                    let (start, end) = ttml_timing_from_attributes(&element);
                    current = Some(TtmlLineBuilder {
                        start,
                        end,
                        ..TtmlLineBuilder::default()
                    });
                } else if name == "span" {
                    if ttml_is_auxiliary_span(&element) {
                        ignored_depth = 1;
                    } else if let Some(line) = current.as_mut() {
                        let timing = ttml_timing_from_attributes(&element);
                        line.add_span_timing(timing.0, timing.1);
                    }
                }
            }
            Ok(Event::Empty(element)) if ignored_depth == 0 => {
                let element_name = element.name();
                let name = ttml_local_name(element_name.as_ref());
                if name == "p" {
                    let (start, end) = ttml_timing_from_attributes(&element);
                    if let Some(line) = (TtmlLineBuilder {
                        start,
                        end,
                        ..TtmlLineBuilder::default()
                    })
                    .finish()
                    {
                        lines.push(line);
                    }
                } else if name == "span"
                    && !ttml_is_auxiliary_span(&element)
                    && let Some(line) = current.as_mut()
                {
                    let timing = ttml_timing_from_attributes(&element);
                    line.add_span_timing(timing.0, timing.1);
                }
            }
            Ok(Event::Text(event)) if ignored_depth == 0 => {
                if let Some(line) = current.as_mut() {
                    line.text.push_str(&event.xml_content(xml_version));
                }
            }
            Ok(Event::CData(event)) if ignored_depth == 0 => {
                if let Some(line) = current.as_mut() {
                    line.text.push_str(&event.xml_content(xml_version));
                }
            }
            Ok(Event::GeneralRef(event)) if ignored_depth == 0 => {
                if let Some(line) = current.as_mut() {
                    let reference = event.as_ref();
                    line.text.push(decode_ttml_reference(reference)?);
                }
            }
            Ok(Event::End(_)) if ignored_depth > 0 => {
                ignored_depth -= 1;
            }
            Ok(Event::End(element)) if ttml_local_name(element.name().as_ref()) == "p" => {
                if let Some(builder) = current.take() {
                    let start = builder.start.or(builder.span_start);
                    let end = builder.end.or(builder.span_end);
                    if !builder.text.trim().is_empty()
                        && (start.is_none()
                            || end.is_some_and(|end| start.is_some_and(|start| end < start)))
                    {
                        return None;
                    }
                    if let Some(line) = builder.finish() {
                        lines.push(line);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => return None,
        }
    }

    if current.is_some() || ignored_depth > 0 {
        return None;
    }

    lines.sort_by_key(|line| line.start);
    (!lines.is_empty()).then_some(lines)
}

pub(crate) fn ttml_has_complete_timing(contents: &str) -> bool {
    parse_ttml(contents).is_some_and(|lines| {
        !lines.is_empty()
            && lines
                .iter()
                .all(|line| line.end.is_some_and(|end| end > line.start))
    })
}

fn format_ttml_time(time: Duration) -> String {
    let total_millis = time.as_millis();
    let hours = total_millis / 3_600_000;
    let minutes = (total_millis / 60_000) % 60;
    let seconds = (total_millis / 1_000) % 60;
    let milliseconds = total_millis % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{milliseconds:03}")
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn ttml_from_timed_lines(lines: &[TimedLyricsLine]) -> String {
    let mut ttml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    ttml.push_str(r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>"#);
    for line in lines {
        ttml.push_str("<p begin=\"");
        ttml.push_str(&format_ttml_time(line.start));
        ttml.push('"');
        if let Some(end) = line.end {
            ttml.push_str(" end=\"");
            ttml.push_str(&format_ttml_time(end));
            ttml.push('"');
        }
        ttml.push('>');
        ttml.push_str(&xml_escape(&line.text));
        ttml.push_str("</p>");
    }
    ttml.push_str("</div></body></tt>");
    ttml
}

fn timed_lyrics_to_lrc(lines: &[TimedLyricsLine]) -> String {
    lines
        .iter()
        .map(|line| {
            let milliseconds = line.start.as_millis();
            format!(
                "[{:02}:{:02}.{:03}]{}",
                milliseconds / 60_000,
                (milliseconds / 1_000) % 60,
                milliseconds % 1_000,
                line.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_amll_search_url(track_name: &str, artist_name: &str, album_name: Option<&str>) -> String {
    let mut query = format!(
        "musicName={}&artistName={}",
        encode_query_component(track_name),
        encode_query_component(artist_name)
    );
    if let Some(album) = album_name.map(str::trim).filter(|album| !album.is_empty()) {
        query.push_str("&albumName=");
        query.push_str(&encode_query_component(album));
    }
    query.push_str("&pageSize=50");
    format!("{AMLL_BASE_URL}/lyrics/search?{query}")
}

fn build_amll_get_url(id: u64) -> String {
    format!("{AMLL_BASE_URL}/lyrics/get?id={id}")
}

#[derive(Deserialize)]
struct AmllApiResponse<T> {
    status: u16,
    data: T,
}

#[derive(Deserialize)]
struct AmllSearchData {
    #[serde(default)]
    items: Vec<AmllSong>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AmllSong {
    id: u64,
    #[serde(default)]
    music_names: Vec<String>,
    #[serde(default)]
    artist_names: Vec<String>,
    #[serde(default)]
    album_names: Vec<String>,
}

#[derive(Deserialize)]
struct AmllSongWithLyrics {
    lyrics: Option<String>,
}

fn amll_artist_matches(candidate_artists: &[String], target_artist: &str) -> bool {
    let target = normalize_match_name(target_artist);
    if candidate_artists
        .iter()
        .any(|artist| normalize_match_name(artist) == target)
    {
        return true;
    }

    let target_parts = target_artist
        .split([',', ';', '&'])
        .map(normalize_match_name)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    target_parts.len() > 1
        && target_parts.iter().all(|part| {
            candidate_artists
                .iter()
                .any(|artist| normalize_match_name(artist) == *part)
        })
}

fn select_amll_result<'a>(
    records: &'a [AmllSong],
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
) -> Option<&'a AmllSong> {
    let track_key = normalize_match_name(track_name);
    let album_key = album_name
        .map(normalize_match_name)
        .filter(|album| !album.is_empty());

    records.iter().find(|record| {
        record
            .music_names
            .iter()
            .any(|name| normalize_match_name(name) == track_key)
            && amll_artist_matches(&record.artist_names, artist_name)
            && album_key.as_deref().is_none_or(|album| {
                record
                    .album_names
                    .iter()
                    .any(|name| normalize_match_name(name) == album)
            })
    })
}

fn amll_cache_key(track_name: &str, artist_name: &str, album_name: Option<&str>) -> String {
    format!(
        "{}|{}|{}",
        normalize_match_name(track_name),
        normalize_match_name(artist_name),
        album_name.map(normalize_match_name).unwrap_or_default()
    )
}

fn cache_amll_result(key: &str, ttml: Option<&String>) {
    if let Err(error) = crate::library::remote_cache::write(AMLL_CACHE_NAMESPACE, key, ttml) {
        tracing::debug!(%error, "Could not persist AMLL lyrics lookup result");
    }
}

fn fetch_amll_lyrics_locked(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    gate: &mut RequestGate,
) -> Result<Option<String>, RequestError> {
    let search_url = build_amll_search_url(track_name, artist_name, album_name);
    let search = request_json::<AmllApiResponse<AmllSearchData>>(&search_url, gate, "AMLL")?;
    if search.status != 200 {
        return Err(RequestError::Unavailable);
    }
    let Some(candidate) =
        select_amll_result(&search.data.items, track_name, artist_name, album_name)
    else {
        return Ok(None);
    };

    let get_url = build_amll_get_url(candidate.id);
    let response = request_json::<AmllApiResponse<AmllSongWithLyrics>>(&get_url, gate, "AMLL")?;
    if response.status != 200 {
        return Err(RequestError::Unavailable);
    }
    let Some(ttml) = response
        .data
        .lyrics
        .filter(|lyrics| !lyrics.trim().is_empty())
    else {
        return Ok(None);
    };
    if !ttml_has_complete_timing(&ttml) {
        tracing::debug!("AMLL returned lyrics without complete line timing");
        return Ok(None);
    }
    Ok(Some(ttml))
}

pub(crate) fn fetch_amll_lyrics(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    _duration_ms: Option<i64>,
) -> Option<FetchedLyrics> {
    let track_name = track_name.trim();
    let artist_name = artist_name.trim();
    if track_name.is_empty() || artist_name.is_empty() {
        return None;
    }
    let key = amll_cache_key(track_name, artist_name, album_name);
    if let Some(cached) = crate::library::remote_cache::read::<String>(
        AMLL_CACHE_NAMESPACE,
        &key,
        AMLL_CACHE_TTL,
        AMLL_NEGATIVE_CACHE_TTL,
    ) {
        return cached.and_then(amll_ttml_to_fetched);
    }
    if crate::library::remote_cache::read::<bool>(
        AMLL_UNAVAILABLE_CACHE_NAMESPACE,
        &key,
        AMLL_UNAVAILABLE_CACHE_TTL,
        AMLL_UNAVAILABLE_CACHE_TTL,
    )
    .is_some()
    {
        return None;
    }

    let mut gate = AMLL_REQUEST_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = crate::library::remote_cache::read::<String>(
        AMLL_CACHE_NAMESPACE,
        &key,
        AMLL_CACHE_TTL,
        AMLL_NEGATIVE_CACHE_TTL,
    ) {
        return cached.and_then(amll_ttml_to_fetched);
    }
    if crate::library::remote_cache::read::<bool>(
        AMLL_UNAVAILABLE_CACHE_NAMESPACE,
        &key,
        AMLL_UNAVAILABLE_CACHE_TTL,
        AMLL_UNAVAILABLE_CACHE_TTL,
    )
    .is_some()
    {
        return None;
    }

    match fetch_amll_lyrics_locked(track_name, artist_name, album_name, &mut gate) {
        Ok(Some(ttml)) => {
            cache_amll_result(&key, Some(&ttml));
            amll_ttml_to_fetched(ttml)
        }
        Ok(None) | Err(RequestError::NotFound) => {
            cache_amll_result(&key, None);
            None
        }
        Err(RequestError::Unavailable) => {
            if let Err(error) = crate::library::remote_cache::write(
                AMLL_UNAVAILABLE_CACHE_NAMESPACE,
                &key,
                Some(&true),
            ) {
                tracing::debug!(%error, "Could not cache a temporary AMLL lookup failure");
            }
            None
        }
    }
}

fn amll_ttml_to_fetched(ttml: String) -> Option<FetchedLyrics> {
    let lines = parse_ttml(&ttml)?;
    if lines.is_empty()
        || lines
            .iter()
            .any(|line| line.end.is_none_or(|end| end <= line.start))
    {
        return None;
    }
    Some(FetchedLyrics {
        text: timed_lyrics_to_lrc(&lines),
        synchronized: true,
        ttml: Some(ttml),
    })
}

fn normalize_match_name(value: &str) -> String {
    let normalized = value
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_lrc_metadata_line(line: &str) -> bool {
    let Some(tag) = line.trim().strip_prefix('[') else {
        return false;
    };
    let Some((key, _)) = tag.split_once(':') else {
        return false;
    };
    matches!(
        key.to_ascii_lowercase().as_str(),
        "ar" | "al"
            | "ti"
            | "au"
            | "length"
            | "by"
            | "re"
            | "ve"
            | "offset"
            | "kana"
            | "la"
            | "id"
            | "tool"
            | "sign"
    )
}

fn strip_lrc_timestamps(line: &str) -> &str {
    let mut remaining = line.trim();
    while let Some(after_open) = remaining.strip_prefix('[') {
        let Some((timestamp, after_timestamp)) = after_open.split_once(']') else {
            break;
        };
        if !timestamp.contains(':')
            || !timestamp
                .chars()
                .all(|character| character.is_ascii_digit() || matches!(character, ':' | '.' | ','))
        {
            break;
        }
        remaining = after_timestamp.trim_start();
    }
    remaining
}

fn normalize_lyrics_line(value: &str) -> String {
    value
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|character| !matches!(*character as u32, 0x0027 | 0x2018 | 0x2019 | 0x02bc))
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalized_lyrics_lines(value: &str) -> Vec<String> {
    value
        .lines()
        .map(strip_lrc_timestamps)
        .filter(|line| !line.trim().is_empty() && !is_lrc_metadata_line(line))
        .map(normalize_lyrics_line)
        .collect()
}

pub(crate) fn lyrics_text_matches(left: &str, right: &str) -> bool {
    let left = normalized_lyrics_lines(left);
    !left.is_empty() && left == normalized_lyrics_lines(right)
}

fn overlay_ttml_text(base_text: &str, ttml: &str) -> Option<String> {
    let base_lines = base_text
        .lines()
        .map(strip_lrc_timestamps)
        .filter(|line| !line.trim().is_empty() && !is_lrc_metadata_line(line))
        .collect::<Vec<_>>();
    let mut timed_lines = parse_ttml(ttml)?;
    if base_lines.len() != timed_lines.len() {
        return None;
    }

    for (base, timed) in base_lines.into_iter().zip(&mut timed_lines) {
        if normalize_lyrics_line(base) != normalize_lyrics_line(&timed.text) {
            return None;
        }
        timed.text = base.trim().to_owned();
    }

    Some(timed_lyrics_to_lrc(&timed_lines))
}

fn record_album_mismatch(record: &LyricsResponse, album_key: Option<&str>) -> bool {
    album_key.is_some_and(|album| {
        record
            .album_name
            .as_deref()
            .is_none_or(|name| normalize_match_name(name) != album)
    })
}

fn record_duration_difference(record: &LyricsResponse, target_duration: Option<f64>) -> f64 {
    match (record.duration, target_duration) {
        (Some(actual), Some(target)) => (actual - target).abs(),
        _ => f64::MAX,
    }
}

fn select_search_result<'a>(
    records: &'a [LyricsResponse],
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_ms: Option<i64>,
) -> Option<&'a LyricsResponse> {
    let track_key = normalize_match_name(track_name);
    let artist_key = normalize_match_name(artist_name);
    let album_key = album_name
        .map(normalize_match_name)
        .filter(|album| !album.is_empty());
    let target_duration = duration_ms
        .filter(|duration| *duration > 0)
        .map(|duration| duration as f64 / 1_000.0);

    records
        .iter()
        .filter(|record| {
            record.has_lyrics()
                && record
                    .track_name
                    .as_deref()
                    .is_some_and(|name| normalize_match_name(name) == track_key)
                && record
                    .artist_name
                    .as_deref()
                    .is_some_and(|name| normalize_match_name(name) == artist_key)
        })
        .min_by(|left, right| {
            right
                .has_synced_lyrics()
                .cmp(&left.has_synced_lyrics())
                .then_with(|| {
                    record_album_mismatch(left, album_key.as_deref())
                        .cmp(&record_album_mismatch(right, album_key.as_deref()))
                })
                .then_with(|| {
                    record_duration_difference(left, target_duration)
                        .total_cmp(&record_duration_difference(right, target_duration))
                })
        })
}

fn fetch_lyrics_from_service(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_ms: Option<i64>,
    gate: &mut RequestGate,
) -> Result<Option<FetchedLyrics>, RequestError> {
    let lookup_url = build_lookup_url(track_name, artist_name, album_name, duration_ms);
    let mut plain_fallback = None;

    match request_json::<LyricsResponse>(&lookup_url, gate, "LRCLIB") {
        Ok(record) => {
            if let Some(lyrics) = record.into_lyrics() {
                if lyrics.synchronized {
                    return Ok(Some(lyrics));
                }
                plain_fallback = Some(lyrics);
            }
        }
        Err(RequestError::NotFound) => {}
        Err(RequestError::Unavailable) => return Err(RequestError::Unavailable),
    }

    let search_url = build_search_url(track_name, artist_name);
    let records = match request_json::<Vec<LyricsResponse>>(&search_url, gate, "LRCLIB") {
        Ok(records) => records,
        Err(RequestError::NotFound) => return Ok(plain_fallback),
        Err(RequestError::Unavailable) => {
            return plain_fallback.map(Some).ok_or(RequestError::Unavailable);
        }
    };

    Ok(
        select_search_result(&records, track_name, artist_name, album_name, duration_ms)
            .cloned()
            .and_then(LyricsResponse::into_lyrics)
            .or(plain_fallback),
    )
}

fn read_cached_lrclib_lyrics(url: &str, force_search: bool) -> Option<Option<FetchedLyrics>> {
    if let Some(Some(lyrics)) = crate::library::remote_cache::read::<FetchedLyrics>(
        SYNCED_CACHE_NAMESPACE,
        url,
        SYNCED_CACHE_TTL,
        NEGATIVE_CACHE_TTL,
    ) && lyrics.synchronized
    {
        return Some(Some(lyrics));
    }

    if !force_search {
        if let Some(Some(lyrics)) = crate::library::remote_cache::read::<FetchedLyrics>(
            PLAIN_CACHE_NAMESPACE,
            url,
            PLAIN_CACHE_TTL,
            NEGATIVE_CACHE_TTL,
        ) && !lyrics.synchronized
        {
            return Some(Some(lyrics));
        }

        if crate::library::remote_cache::read::<bool>(
            NEGATIVE_CACHE_NAMESPACE,
            url,
            Duration::ZERO,
            NEGATIVE_CACHE_TTL,
        )
        .is_some()
        {
            return Some(None);
        }
    }

    None
}

pub(crate) fn fetch_lyrics<F>(
    track_name: &str,
    artist_name: &str,
    album_name: Option<&str>,
    duration_ms: Option<i64>,
    force_search: bool,
    mut on_primary_lyrics: F,
) -> Option<FetchedLyrics>
where
    F: FnMut(&FetchedLyrics),
{
    let track_name = track_name.trim();
    let artist_name = artist_name.trim();
    if track_name.is_empty() || artist_name.is_empty() {
        return None;
    }

    let url = build_lookup_url(track_name, artist_name, album_name, duration_ms);
    let cached_synced = read_cached_lrclib_lyrics(&url, force_search).flatten();

    if let Some(lyrics) = cached_synced.as_ref()
        && lyrics.ttml.as_deref().is_some_and(ttml_has_complete_timing)
    {
        on_primary_lyrics(lyrics);
        return cached_synced;
    }

    let base_lyrics = if cached_synced.is_some() {
        cached_synced
    } else {
        let mut gate = LRCLIB_REQUEST_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match read_cached_lrclib_lyrics(&url, force_search) {
            Some(cached) => cached,
            None => match fetch_lyrics_from_service(
                track_name,
                artist_name,
                album_name,
                duration_ms,
                &mut gate,
            ) {
                Ok(Some(lyrics)) if lyrics.synchronized => {
                    if let Err(error) = crate::library::remote_cache::write(
                        SYNCED_CACHE_NAMESPACE,
                        &url,
                        Some(&lyrics),
                    ) {
                        tracing::debug!(%error, "Could not persist synchronized LRCLIB lyrics");
                    }
                    Some(lyrics)
                }
                Ok(Some(lyrics)) => {
                    if let Err(error) = crate::library::remote_cache::write(
                        PLAIN_CACHE_NAMESPACE,
                        &url,
                        Some(&lyrics),
                    ) {
                        tracing::debug!(%error, "Could not persist plain LRCLIB lyrics");
                    }
                    Some(lyrics)
                }
                Ok(None) | Err(RequestError::NotFound) => {
                    if let Err(error) = crate::library::remote_cache::write::<bool>(
                        NEGATIVE_CACHE_NAMESPACE,
                        &url,
                        None,
                    ) {
                        tracing::debug!(%error, "Could not persist a missing LRCLIB lookup");
                    }
                    None
                }
                Err(RequestError::Unavailable) => None,
            },
        }
    };

    if let Some(lyrics) = base_lyrics.as_ref() {
        on_primary_lyrics(lyrics);
    }

    if let Some(lyrics) = base_lyrics.as_ref()
        && lyrics.synchronized
        && lyrics.ttml.as_deref().is_some_and(ttml_has_complete_timing)
    {
        return base_lyrics;
    }

    if let Some(enriched) = fetch_amll_lyrics(track_name, artist_name, album_name, duration_ms) {
        let merged_text = match (base_lyrics.as_ref(), enriched.ttml.as_deref()) {
            (Some(primary), Some(ttml)) => overlay_ttml_text(&primary.text, ttml),
            (None, _) => Some(enriched.text.clone()),
            (_, None) => None,
        };
        if let Some(text) = merged_text {
            let enriched = FetchedLyrics {
                text,
                synchronized: true,
                ttml: enriched.ttml,
            };
            if let Err(error) =
                crate::library::remote_cache::write(SYNCED_CACHE_NAMESPACE, &url, Some(&enriched))
            {
                tracing::debug!(%error, "Could not persist enriched synchronized lyrics");
            }
            return Some(enriched);
        }

        tracing::debug!(
            track = track_name,
            artist = artist_name,
            "Rejected AMLL timing because its line text did not match LRCLIB"
        );
    }

    base_lyrics
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        AmllSong, FetchedLyrics, LyricsResponse, build_amll_get_url, build_amll_search_url,
        build_lookup_url, build_search_url, encode_query_component, lyrics_text_matches,
        overlay_ttml_text, parse_lrclib_lyricsfile, parse_ttml, select_amll_result,
        select_search_result, ttml_has_complete_timing,
    };

    #[test]
    fn encodes_query_components_without_changing_track_metadata() {
        assert_eq!(encode_query_component("Artist + One"), "Artist%20%2B%20One");
        assert_eq!(
            build_lookup_url(
                "Song Name",
                "Artist + One",
                Some("Album & More"),
                Some(213_500)
            ),
            "https://lrclib.net/api/get?track_name=Song%20Name&artist_name=Artist%20%2B%20One&album_name=Album%20%26%20More&duration=214"
        );
    }

    #[test]
    fn builds_a_search_url_without_requiring_an_album_or_duration() {
        assert_eq!(
            build_search_url("Song Name", "Artist + One"),
            "https://lrclib.net/api/search?track_name=Song%20Name&artist_name=Artist%20%2B%20One"
        );
    }

    #[test]
    fn prefers_synchronized_lyrics_and_accepts_plain_lyrics() -> Result<(), serde_json::Error> {
        let synchronized: LyricsResponse = serde_json::from_str(
            r#"{"plainLyrics":"Plain verse","syncedLyrics":"[00:01.00]Timed line"}"#,
        )?;
        assert_eq!(
            synchronized.into_lyrics(),
            Some(FetchedLyrics {
                text: "[00:01.00]Timed line".to_owned(),
                synchronized: true,
                ttml: None,
            })
        );

        let plain: LyricsResponse =
            serde_json::from_str(r#"{"plainLyrics":"Plain verse","syncedLyrics":null}"#)?;
        assert_eq!(
            plain.into_lyrics(),
            Some(FetchedLyrics {
                text: "Plain verse".to_owned(),
                synchronized: false,
                ttml: None,
            })
        );

        let invalid_lyricsfile: LyricsResponse = serde_json::from_str(
            r#"{"lyricsfile":"lines: [invalid","syncedLyrics":"[00:02.00]Fallback line"}"#,
        )?;
        assert_eq!(
            invalid_lyricsfile.into_lyrics(),
            Some(FetchedLyrics {
                text: "[00:02.00]Fallback line".to_owned(),
                synchronized: true,
                ttml: None,
            })
        );

        let empty: LyricsResponse =
            serde_json::from_str(r#"{"plainLyrics":"  ","syncedLyrics":null}"#)?;
        assert!(empty.into_lyrics().is_none());
        Ok(())
    }

    #[test]
    fn lyric_search_prefers_synchronized_matches_before_album_and_duration() {
        let records: Vec<LyricsResponse> = serde_json::from_str(
            r#"[
                {
                    "trackName":"Song Name",
                    "artistName":"Artist One",
                    "albumName":"Other Album",
                    "duration":240,
                    "plainLyrics":"Live version",
                    "syncedLyrics":"[00:01.00]Live line"
                },
                {
                    "trackName":"Song Name",
                    "artistName":"Artist One",
                    "albumName":"Target Album",
                    "duration":214,
                    "plainLyrics":"Studio version",
                    "syncedLyrics":null
                },
                {
                    "trackName":"Song Name",
                    "artistName":"Different Artist",
                    "albumName":"Target Album",
                    "duration":214,
                    "plainLyrics":"Wrong artist",
                    "syncedLyrics":null
                }
            ]"#,
        )
        .expect("search records should parse");

        let selected = select_search_result(
            &records,
            "Song Name",
            "Artist One",
            Some("Target Album"),
            Some(213_500),
        )
        .expect("the exact album should match");
        assert_eq!(
            selected.clone().into_lyrics(),
            Some(FetchedLyrics {
                text: "[00:01.00]Live line".to_owned(),
                synchronized: true,
                ttml: None,
            })
        );
    }

    #[test]
    fn lyric_search_rejects_results_for_different_tracks_or_artists() {
        let records: Vec<LyricsResponse> = serde_json::from_str(
            r#"[
                {
                    "trackName":"Song Name (Live)",
                    "artistName":"Artist One",
                    "plainLyrics":"Different version"
                },
                {
                    "trackName":"Song Name",
                    "artistName":"Different Artist",
                    "plainLyrics":"Wrong artist"
                }
            ]"#,
        )
        .expect("search records should parse");

        assert!(select_search_result(&records, "Song Name", "Artist One", None, None).is_none());
    }

    #[test]
    fn parses_lrclib_lyricsfile_with_explicit_line_end_times() {
        let contents = r#"version: "1.0"
metadata:
  title: Example
lines:
  - text: "First & foremost"
    start_ms: 290
    end_ms: 3840
    words:
      - text: "First "
        start_ms: 290
  - text: 'Second line'
    start_ms: 3840
    end_ms: 9010
"#;
        let lines = parse_lrclib_lyricsfile(contents).expect("lyricsfile should parse");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start, Duration::from_millis(290));
        assert_eq!(lines[0].end, Some(Duration::from_millis(3_840)));
        assert_eq!(lines[0].text, "First & foremost");
        assert_eq!(lines[1].end, Some(Duration::from_millis(9_010)));
    }

    #[test]
    fn rejects_lyricsfile_end_times_before_their_start() {
        let contents = r#"lines:
  - text: "Invalid range"
    start_ms: 2000
    end_ms: 1000
"#;
        assert!(parse_lrclib_lyricsfile(contents).is_none());
    }

    #[test]
    fn reads_plain_only_lyricsfile() -> Result<(), serde_json::Error> {
        let response: LyricsResponse = serde_json::from_str(
            r#"{"lyricsfile":"version: '1.0'\nplain: |\n  Lyricsfile plain text","plainLyrics":null,"syncedLyrics":null}"#,
        )?;
        let lyrics = response
            .into_lyrics()
            .expect("plain Lyricsfile should be preserved");
        assert!(!lyrics.synchronized);
        assert_eq!(lyrics.text, "Lyricsfile plain text");
        Ok(())
    }

    #[test]
    fn rejects_incomplete_lyricsfile_lines_instead_of_silently_dropping_them() {
        let contents = r#"version: "1.0"
lines:
  - text: "First line"
    start_ms: 1000
    end_ms: 2000
  - text: "Missing start"
"#;
        assert!(parse_lrclib_lyricsfile(contents).is_none());
    }

    #[test]
    fn lyricsfile_supports_yaml_block_scalars_and_lines_without_end_times() {
        let contents = r#"version: "1.0"
lines:
  - text: |
      First line
      continued text
    start_ms: 1000
    end_ms: 2500
  - text: 'Second line'
    start_ms: 2500
plain: |
  First line
  Second line
"#;
        let lines = parse_lrclib_lyricsfile(contents).expect("valid YAML lyricsfile should parse");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "First line continued text");
        assert_eq!(lines[0].end, Some(Duration::from_millis(2_500)));
        assert_eq!(lines[1].text, "Second line");
        assert_eq!(lines[1].end, None);
    }

    #[test]
    fn lyric_matching_ignores_lrc_metadata_tags() {
        assert!(lyrics_text_matches(
            "[ar:Example Artist]\n[ti:Example Song]\n[00:01.00]First line",
            "[00:01.00]First line"
        ));
    }

    #[test]
    fn lyric_matching_rejects_different_line_breaks() {
        assert!(!lyrics_text_matches(
            "First line\nSecond line",
            "First line Second line"
        ));
    }

    #[test]
    fn ttml_timing_overlay_preserves_primary_lyric_text() {
        let ttml = r#"<tt><body><div>
            <p begin="00:01.000" end="00:02.000">DONT STOP BELIEVIN</p>
        </div></body></tt>"#;
        let overlaid = overlay_ttml_text("[00:01.20]Don't stop, believin'!", ttml)
            .expect("matching line text should accept timing");
        assert!(overlaid.contains("Don't stop, believin'!"));
        assert!(!overlaid.contains("DONT STOP BELIEVIN"));
    }

    #[test]
    fn ttml_timing_overlay_rejects_different_line_segmentation() {
        let ttml = r#"<tt><body><div>
            <p begin="00:01.000" end="00:02.000">First line Second line</p>
        </div></body></tt>"#;
        assert!(overlay_ttml_text("First line\nSecond line", ttml).is_none());
    }

    #[test]
    fn lyrics_text_matching_ignores_lrc_timestamps_case_and_punctuation() {
        assert!(lyrics_text_matches(
            "[00:01.00]Don't stop, believin'!",
            "dont stop believin"
        ));
        assert!(lyrics_text_matches("Don’t stop", "dont stop"));
        assert!(!lyrics_text_matches(
            "[00:01.00]Different version",
            "[00:01.00]Different song"
        ));
        assert!(!lyrics_text_matches("", " "));
    }

    #[test]
    fn lrclib_response_prefers_lyricsfile_line_end_times() -> Result<(), serde_json::Error> {
        let response: LyricsResponse = serde_json::from_str(
            r#"{"lyricsfile":"version: \"1.0\"\nlines:\n  - text: \"Timed line\"\n    start_ms: 1000\n    end_ms: 2500\n"}"#,
        )?;
        let fetched = response
            .into_lyrics()
            .expect("lyricsfile should provide synced lyrics");
        assert!(fetched.synchronized);
        let ttml = fetched
            .ttml
            .expect("line end timing should be retained as TTML");
        let lines = parse_ttml(&ttml).expect("converted TTML should parse");
        assert_eq!(lines[0].start, Duration::from_secs(1));
        assert_eq!(lines[0].end, Some(Duration::from_millis(2_500)));
        Ok(())
    }

    #[test]
    fn parses_ttml_line_boundaries_and_word_level_text() {
        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
            <p begin="00:00:00.290" end="00:00:03.840"><span begin="00:00:00.290" end="00:00:01.000">First </span><span begin="00:00:01.000" end="00:00:03.840">line &amp; more</span></p>
            <p begin="00:00:03.840" end="00:00:09.010">Second line</p>
        </div></body></tt>"#;
        let lines = parse_ttml(ttml).expect("TTML should parse");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start, Duration::from_millis(290));
        assert_eq!(lines[0].end, Some(Duration::from_millis(3_840)));
        assert_eq!(lines[0].text, "First line & more");
        assert_eq!(lines[1].end, Some(Duration::from_millis(9_010)));
        assert!(ttml_has_complete_timing(ttml));
    }

    #[test]
    fn ttml_parser_ignores_translation_and_romanization_spans() {
        let ttml = r#"<tt xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><body><div>
            <p begin="00:01.000" end="00:03.000">
                <span begin="00:01.000" end="00:02.000">Original line</span>
                <span ttm:role="x-translation">Translated line</span>
                <span ttm:role="x-roman">Romanized line</span>
            </p>
        </div></body></tt>"#;
        let lines = parse_ttml(ttml).expect("TTML should parse");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].text.contains("Original line"));
        assert!(!lines[0].text.contains("Translated line"));
        assert!(!lines[0].text.contains("Romanized line"));
    }

    #[test]
    fn ttml_parser_decodes_cdata_entities_and_preserves_background_vocals() {
        let ttml = r#"<tt><body><div>
            <p begin="00:01.000" end="00:04.000"><![CDATA[Wait ]]>&amp; <span ttm:role="x-bg" begin="00:03.000" end="00:04.000">(stay)</span> &#x1F60A;</p>
        </div></body></tt>"#;
        let lines = parse_ttml(ttml).expect("CDATA and XML entities should parse");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].text.contains("Wait &"));
        assert!(lines[0].text.contains("(stay)"));
        assert!(lines[0].text.contains("😊"));
    }

    #[test]
    fn ttml_rejects_nonempty_lines_without_any_start_time() {
        let ttml = r#"<tt><body><div>
            <p begin="00:01.000" end="00:02.000">Timed line</p>
            <p>Untimed line</p>
        </div></body></tt>"#;
        assert!(parse_ttml(ttml).is_none());
    }

    #[test]
    fn ttml_without_explicit_ends_is_not_considered_complete() {
        let ttml = r#"<tt><body><div><p begin="00:00:01.000">A line</p></div></body></tt>"#;
        assert!(!ttml_has_complete_timing(ttml));
    }

    #[test]
    fn builds_exact_amll_search_and_get_urls() {
        assert_eq!(
            build_amll_search_url("Song Name", "Artist + One", Some("Album & More")),
            "https://api.amll.dev/v1/lyrics/search?musicName=Song%20Name&artistName=Artist%20%2B%20One&albumName=Album%20%26%20More&pageSize=50"
        );
        assert_eq!(
            build_amll_get_url(269710089745311),
            "https://api.amll.dev/v1/lyrics/get?id=269710089745311"
        );
    }

    #[test]
    fn amll_matching_rejects_different_tracks_artists_and_albums() {
        let records = vec![
            AmllSong {
                id: 1,
                music_names: vec!["Song Name (Live)".to_owned()],
                artist_names: vec!["Artist One".to_owned()],
                album_names: vec!["Target Album".to_owned()],
            },
            AmllSong {
                id: 2,
                music_names: vec!["Song Name".to_owned()],
                artist_names: vec!["Different Artist".to_owned()],
                album_names: vec!["Target Album".to_owned()],
            },
            AmllSong {
                id: 3,
                music_names: vec!["Song Name".to_owned()],
                artist_names: vec!["Artist One".to_owned()],
                album_names: vec!["Other Album".to_owned()],
            },
            AmllSong {
                id: 4,
                music_names: vec!["Song Name".to_owned()],
                artist_names: vec!["Artist One".to_owned()],
                album_names: vec!["Target Album".to_owned()],
            },
            AmllSong {
                id: 5,
                music_names: vec!["Song Name".to_owned()],
                artist_names: vec!["Artist One".to_owned()],
                album_names: Vec::new(),
            },
            AmllSong {
                id: 6,
                music_names: vec!["Song Name".to_owned()],
                artist_names: vec!["Artist One".to_owned(), "Artist Two".to_owned()],
                album_names: vec!["Target Album".to_owned()],
            },
        ];
        let selected =
            select_amll_result(&records, "Song Name", "Artist One", Some("Target Album"))
                .expect("exact recording metadata should match");
        assert_eq!(selected.id, 4);
        assert!(
            select_amll_result(
                &records,
                "Song Name",
                "Different Artist",
                Some("Missing Album")
            )
            .is_none()
        );
        assert!(
            select_amll_result(&records, "Song Name", "Artist One", Some("Target Album"))
                .is_some_and(|record| record.id == 4)
        );
        assert_eq!(
            select_amll_result(
                &records,
                "Song Name",
                "Artist One & Artist Two",
                Some("Target Album")
            )
            .map(|record| record.id),
            Some(6)
        );
    }
}
