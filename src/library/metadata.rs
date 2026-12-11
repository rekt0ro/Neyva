use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::TrackType;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag};

use crate::database::ScannedTrack;

const DURATION_CACHE_CAPACITY: usize = 32_768;

struct CachedDuration {
    file_size: u64,
    modified: Option<SystemTime>,
    duration: Option<Duration>,
    last_used: u128,
}

#[derive(Default)]
struct DurationCache {
    entries: HashMap<PathBuf, CachedDuration>,
    access_clock: u128,
}

impl DurationCache {
    fn next_access(&mut self) -> u128 {
        self.access_clock = self.access_clock.saturating_add(1);
        self.access_clock
    }

    fn get(
        &mut self,
        path: &Path,
        file_size: u64,
        modified: Option<SystemTime>,
    ) -> Option<Option<Duration>> {
        let last_used = self.next_access();
        let entry = self.entries.get_mut(path)?;
        if entry.file_size != file_size || entry.modified != modified {
            return None;
        }
        entry.last_used = last_used;
        Some(entry.duration)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        file_size: u64,
        modified: Option<SystemTime>,
        duration: Option<Duration>,
    ) {
        let last_used = self.next_access();
        self.entries.insert(
            path,
            CachedDuration {
                file_size,
                modified,
                duration,
                last_used,
            },
        );
        self.trim_to_capacity(DURATION_CACHE_CAPACITY);
    }

    fn trim_to_capacity(&mut self, capacity: usize) {
        while self.entries.len() > capacity {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn duration_cache() -> &'static Mutex<DurationCache> {
    static CACHE: OnceLock<Mutex<DurationCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DurationCache::default()))
}

pub(crate) fn clear_duration_cache() {
    let mut cache = duration_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.entries.clear();
    cache.access_clock = 0;
}

pub(crate) fn read_duration_cached(path: &Path) -> Result<Option<Duration>> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let metadata =
        fs::metadata(path).with_context(|| format!("Failed to inspect {}", path.display()))?;
    let file_size = metadata.len();
    let modified = metadata.modified().ok();

    let cached = duration_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path, file_size, modified);
    if let Some(duration) = cached {
        return Ok(duration);
    }

    let duration = read_duration(path)?;
    let mut cache = duration_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.insert(path.to_path_buf(), file_size, modified, duration);

    Ok(duration)
}

pub(crate) fn read_duration(path: &Path) -> Result<Option<Duration>> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());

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
        .with_context(|| format!("Unsupported or invalid audio file {}", path.display()))?;
    let track = format
        .default_track(TrackType::Audio)
        .context("The media file does not contain an audio track")?;

    Ok(match (track.time_base, track.duration) {
        (Some(time_base), Some(duration)) => time_base
            .calc_duration(duration)
            .map(|time| Duration::from_secs_f64(time.as_secs_f64().max(0.0))),
        _ => None,
    })
}

#[derive(Default)]
struct Tags {
    title: Option<String>,
    artist: Vec<String>,
    album_artist: Vec<String>,
    album: Option<String>,
    genres: Vec<String>,
    disc_number: Option<u32>,
    track_number: Option<u32>,
    release_year: Option<i32>,
}

pub(crate) fn extract(path: &Path) -> Result<ScannedTrack> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let file_metadata = file.metadata()?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(extension);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .with_context(|| format!("Unsupported or invalid audio file {}", path.display()))?;

    let (track_id, time_base, track_duration, audio_parameters) = {
        let track = format
            .default_track(TrackType::Audio)
            .context("The media file does not contain an audio track")?;
        let codec_parameters = track
            .codec_params
            .as_ref()
            .context("The audio track does not expose codec parameters")?;
        let audio_parameters = codec_parameters
            .audio()
            .context("The selected media track is not audio")?
            .clone();
        (track.id, track.time_base, track.duration, audio_parameters)
    };

    let mut tags = Tags::default();
    if let Some(revision) = format.metadata().current() {
        let per_track_tags = revision
            .per_track
            .iter()
            .filter(|metadata| metadata.track_id == u64::from(track_id))
            .flat_map(|metadata| metadata.metadata.tags.iter());
        for tag in revision.media.tags.iter().chain(per_track_tags) {
            let raw_value = tag.raw.value.to_string();
            match tag.std.as_ref() {
                Some(StandardTag::TrackTitle(value)) => tags.title = Some(value.to_string()),
                Some(StandardTag::Artist(value)) => {
                    extend_artist_credits(&mut tags.artist, &value.to_string());
                }
                Some(StandardTag::AlbumArtist(value)) => {
                    extend_artist_credits(&mut tags.album_artist, &value.to_string());
                }
                Some(StandardTag::Album(value)) => tags.album = Some(value.to_string()),
                Some(StandardTag::Genre(value)) => tags.genres.extend(split_genres(value)),
                Some(StandardTag::DiscNumber(value)) => {
                    tags.disc_number = u32::try_from(value.to_owned())
                        .ok()
                        .and_then(positive_number)
                }
                Some(StandardTag::TrackNumber(value)) => {
                    tags.track_number = u32::try_from(value.to_owned())
                        .ok()
                        .and_then(positive_number)
                }
                Some(StandardTag::ReleaseYear(value)) => {
                    tags.release_year = Some(i32::from(value.to_owned()))
                }
                Some(StandardTag::OriginalReleaseYear(value)) => {
                    tags.release_year.get_or_insert(i32::from(value.to_owned()));
                }
                Some(StandardTag::ReleaseDate(value)) => {
                    tags.release_year = tags.release_year.or_else(|| parse_year(value));
                }
                _ => apply_raw_tag(&mut tags, &tag.raw.key, &raw_value),
            }
        }
    }

    let fallback_title = path
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Unknown track")
        .to_owned();
    let duration_ms = match (time_base, track_duration) {
        (Some(time_base), Some(duration)) => time_base
            .calc_duration(duration)
            .map(|duration| (duration.as_secs_f64() * 1_000.0).round() as i64),
        _ => None,
    };
    let modified_at_unix_ns = file_metadata
        .modified()
        .ok()
        .and_then(system_time_to_unix_nanos);

    let artist_credits = if tags.artist.is_empty() {
        tags.album_artist.clone()
    } else {
        tags.artist
    };
    let artist = artist_credits.first().cloned();
    let additional_artists = artist_credits.into_iter().skip(1).collect();

    Ok(ScannedTrack {
        path: path.to_path_buf(),
        title: tags
            .title
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(fallback_title),
        artist,
        additional_artists,
        album_artist: album_artist_value(&tags.album_artist),
        album: tags.album,
        release_year: tags.release_year.filter(|year| *year >= 0),
        genres: tags.genres,
        disc_number: tags.disc_number,
        track_number: tags.track_number,
        duration_ms,
        sample_rate: audio_parameters.sample_rate,
        channels: audio_parameters
            .channels
            .and_then(|channels| u32::try_from(channels.count()).ok()),
        codec: Some(format!("{:?}", audio_parameters.codec)),
        bit_depth: audio_parameters.bits_per_sample,
        file_size_bytes: file_metadata.len(),
        modified_at_unix_ns,
    })
}

fn system_time_to_unix_nanos(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).ok(),
        Err(error) => i64::try_from(error.duration().as_nanos())
            .ok()
            .map(|nanoseconds| -nanoseconds),
    }
}

fn extend_artist_credits(artists: &mut Vec<String>, value: &str) {
    for artist in value
        .split([';', '|'])
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
    {
        let normalized = artist
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if !artists.iter().any(|existing| {
            existing
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
                == normalized
        }) {
            artists.push(artist.to_owned());
        }
    }
}

fn album_artist_value(artists: &[String]) -> Option<String> {
    match artists {
        [] => None,
        [artist] => Some(artist.clone()),
        _ => Some("Various Artists".to_owned()),
    }
}

fn split_genres(value: &str) -> Vec<String> {
    value
        .split([';', '|'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn positive_number(value: u32) -> Option<u32> {
    (value > 0).then_some(value)
}

fn parse_track_number(value: &str) -> Option<u32> {
    value
        .split('/')
        .next()
        .and_then(|value| value.trim().parse().ok())
        .and_then(positive_number)
}

fn parse_year(value: &str) -> Option<i32> {
    let bytes = value.as_bytes();
    bytes.windows(4).find_map(|window| {
        if window.iter().all(|byte| byte.is_ascii_digit()) {
            std::str::from_utf8(window).ok()?.parse().ok()
        } else {
            None
        }
    })
}

fn apply_raw_tag(tags: &mut Tags, key: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }

    match key.to_ascii_uppercase().as_str() {
        "TITLE" | "TIT2" | "©NAM" => tags.title = Some(value.to_owned()),
        "ARTIST" | "TPE1" | "©ART" => extend_artist_credits(&mut tags.artist, value),
        "ALBUMARTIST" | "ALBUM ARTIST" | "TPE2" => {
            extend_artist_credits(&mut tags.album_artist, value);
        }
        "ALBUM" | "TALB" | "©ALB" => tags.album = Some(value.to_owned()),
        "GENRE" | "TCON" | "©GEN" => tags.genres.extend(split_genres(value)),
        "DISCNUMBER" | "DISC" | "TPOS" => tags.disc_number = parse_track_number(value),
        "TRACKNUMBER" | "TRACK" | "TRCK" => tags.track_number = parse_track_number(value),
        "DATE" | "YEAR" | "TYER" | "TDRC" | "©DAY" => {
            tags.release_year = tags.release_year.or_else(|| parse_year(value))
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;

    use anyhow::Result;
    use tempfile::tempdir;

    use super::{
        Tags, album_artist_value, apply_raw_tag, extract, parse_track_number, positive_number,
        read_duration, read_duration_cached,
    };

    fn write_test_wave(path: &std::path::Path) -> Result<()> {
        let channels = 2_u16;
        let sample_rate = 48_000_u32;
        let bits_per_sample = 16_u16;
        let data = [0_u8; 16];
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
        let block_align = channels * bits_per_sample / 8;
        let mut file = File::create(path)?;
        file.write_all(b"RIFF")?;
        file.write_all(&(36_u32 + data.len() as u32).to_le_bytes())?;
        file.write_all(b"WAVEfmt ")?;
        file.write_all(&16_u32.to_le_bytes())?;
        file.write_all(&1_u16.to_le_bytes())?;
        file.write_all(&channels.to_le_bytes())?;
        file.write_all(&sample_rate.to_le_bytes())?;
        file.write_all(&byte_rate.to_le_bytes())?;
        file.write_all(&block_align.to_le_bytes())?;
        file.write_all(&bits_per_sample.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&(data.len() as u32).to_le_bytes())?;
        file.write_all(&data)?;
        Ok(())
    }

    #[test]
    fn duration_cache_promotes_hits_before_evicting_old_entries() {
        use std::time::Duration;

        use super::DurationCache;

        let mut cache = DurationCache::default();
        for index in 0..3 {
            cache.insert(
                std::path::PathBuf::from(format!("track-{index}.wav")),
                1,
                None,
                Some(Duration::from_secs(index)),
            );
        }

        assert_eq!(
            cache.get(std::path::Path::new("track-0.wav"), 1, None),
            Some(Some(Duration::ZERO))
        );
        cache.insert(
            std::path::PathBuf::from("track-3.wav"),
            1,
            None,
            Some(Duration::from_secs(3)),
        );
        cache.trim_to_capacity(3);

        assert!(
            cache
                .entries
                .contains_key(std::path::Path::new("track-0.wav"))
        );
        assert!(
            !cache
                .entries
                .contains_key(std::path::Path::new("track-1.wav"))
        );
        assert!(
            cache
                .entries
                .contains_key(std::path::Path::new("track-2.wav"))
        );
        assert!(
            cache
                .entries
                .contains_key(std::path::Path::new("track-3.wav"))
        );
    }

    #[test]
    fn reads_track_duration_without_library_index() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("Unindexed Track.wav");
        write_test_wave(&path)?;

        let duration = read_duration(&path)?;
        assert!(duration.is_some_and(|duration| duration.as_nanos() > 0));
        Ok(())
    }

    #[test]
    fn caches_duration_for_unindexed_files() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("Cached Track.wav");
        write_test_wave(&path)?;

        let first = read_duration_cached(&path)?;
        let second = read_duration_cached(&path)?;
        assert!(first.is_some_and(|duration| duration.as_nanos() > 0));
        assert_eq!(first, second);
        Ok(())
    }

    #[test]
    fn extracts_stream_properties_and_falls_back_to_the_file_name() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("Test Song.wav");
        write_test_wave(&path)?;

        let track = extract(&path)?;
        assert_eq!(track.title, "Test Song");
        assert_eq!(track.sample_rate, Some(48_000));
        assert_eq!(track.channels, Some(2));
        assert_eq!(track.bit_depth, Some(16));
        assert_eq!(track.file_size_bytes, std::fs::metadata(path)?.len());
        Ok(())
    }

    #[test]
    fn collects_repeated_and_delimited_artist_credits_without_duplicates() {
        let mut tags = Tags::default();
        apply_raw_tag(&mut tags, "ARTIST", "Composer One; Composer Two");
        apply_raw_tag(&mut tags, "TPE1", "Composer Three|Composer One");
        apply_raw_tag(&mut tags, "ALBUM ARTIST", "Composer One");
        apply_raw_tag(&mut tags, "TPE2", "Composer Two");

        assert_eq!(
            tags.artist,
            vec!["Composer One", "Composer Two", "Composer Three"]
        );
        assert_eq!(
            album_artist_value(&tags.album_artist),
            Some("Various Artists".to_owned())
        );
    }

    #[test]
    fn keeps_single_artist_names_with_ampersands_intact() {
        let mut tags = Tags::default();
        apply_raw_tag(&mut tags, "ARTIST", "Simon & Garfunkel");

        assert_eq!(tags.artist, vec!["Simon & Garfunkel"]);
        assert_eq!(
            album_artist_value(&["Film Composer".to_owned()]),
            Some("Film Composer".to_owned())
        );
    }

    #[test]
    fn treats_zero_track_and_disc_numbers_as_unknown() {
        let mut tags = Tags::default();
        apply_raw_tag(&mut tags, "TRACKNUMBER", "0/12");
        apply_raw_tag(&mut tags, "DISCNUMBER", "0/2");

        assert_eq!(tags.track_number, None);
        assert_eq!(tags.disc_number, None);
        assert_eq!(parse_track_number("0"), None);
        assert_eq!(positive_number(0), None);
    }

    #[test]
    fn preserves_positive_track_and_disc_numbers() {
        let mut tags = Tags::default();
        apply_raw_tag(&mut tags, "TRACKNUMBER", "3/12");
        apply_raw_tag(&mut tags, "DISCNUMBER", "2/2");

        assert_eq!(tags.track_number, Some(3));
        assert_eq!(tags.disc_number, Some(2));
        assert_eq!(parse_track_number("5/10"), Some(5));
        assert_eq!(positive_number(1), Some(1));
    }

    #[test]
    fn rejects_a_non_audio_file() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("not-a-song.wav");
        std::fs::write(&path, b"not audio")?;
        assert!(extract(&path).is_err());
        Ok(())
    }
}
