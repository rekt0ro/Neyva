use std::fs;
use std::path::Path;
use std::sync::{
    Mutex, RwLockReadGuard,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use directories::ProjectDirs;
use rusqlite::{Connection, OptionalExtension, params};

pub(super) const WAVEFORM_SAMPLE_COUNT: usize = 512;

const CACHE_FORMAT_VERSION: i64 = 1;
const MAX_CACHE_ENTRIES: i64 = 100_000;
const MAX_CACHE_BYTES: i64 = 64 * 1024 * 1024;

static WAVEFORM_CACHE_OPEN_LOCK: Mutex<()> = Mutex::new(());
static WAVEFORM_CACHE_PRUNE_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackFingerprint {
    path: Vec<u8>,
    file_size_bytes: i64,
    modified_at_unix_ns: i64,
}

impl TrackFingerprint {
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let metadata =
            fs::metadata(path).context("Could not read waveform source file metadata")?;
        let modified_at_unix_ns = metadata
            .modified()
            .context("Could not read waveform source modification time")?
            .duration_since(UNIX_EPOCH)
            .context("Waveform source modification time predates the Unix epoch")?
            .as_nanos();
        let modified_at_unix_ns = i64::try_from(modified_at_unix_ns)
            .context("Waveform source modification time is outside the supported range")?;
        let file_size_bytes = i64::try_from(metadata.len())
            .context("Waveform source file is outside the supported size range")?;

        Ok(Self {
            path: path.as_os_str().as_encoded_bytes().to_vec(),
            file_size_bytes,
            modified_at_unix_ns,
        })
    }
}

pub(crate) struct WaveformCache {
    connection: Connection,
    _cache_guard: RwLockReadGuard<'static, ()>,
}

impl WaveformCache {
    pub(crate) fn open_default() -> Result<Self> {
        let directories = ProjectDirs::from("io", "github", "Neyva")
            .context("Could not determine the Neyva cache directory")?;
        let database_path = directories
            .cache_dir()
            .join("waveform")
            .join("waveform-cache.sqlite3");

        Self::open(&database_path)
    }

    fn open(database_path: &Path) -> Result<Self> {
        let cache_guard = crate::cache::cache_io_read_guard();
        let _open_guard = WAVEFORM_CACHE_OPEN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(parent) = database_path.parent() {
            fs::create_dir_all(parent).context("Could not create the waveform cache directory")?;
        }

        let connection = Connection::open(database_path)
            .context("Could not open the waveform cache database")?;
        connection.busy_timeout(Duration::from_secs(2))?;

        let auto_vacuum: i64 = connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum != 2 {
            connection.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
        }
        let _: String =
            connection.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS waveforms (
                path BLOB NOT NULL PRIMARY KEY,
                file_size_bytes INTEGER NOT NULL,
                modified_at_unix_ns INTEGER NOT NULL,
                format_version INTEGER NOT NULL,
                sample_count INTEGER NOT NULL,
                peaks BLOB NOT NULL,
                last_used_unix_ms INTEGER NOT NULL DEFAULT 0
            ) WITHOUT ROWID;",
        )?;

        let has_last_used_column = {
            let mut statement = connection.prepare("PRAGMA table_info(waveforms)")?;
            let mut rows = statement.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                found |= name == "last_used_unix_ms";
            }
            found
        };
        if !has_last_used_column {
            connection.execute(
                "ALTER TABLE waveforms
                 ADD COLUMN last_used_unix_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            connection.execute(
                "UPDATE waveforms SET last_used_unix_ms = ?1 WHERE last_used_unix_ms = 0",
                [unix_timestamp_ms()],
            )?;
        }
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS waveforms_last_used
             ON waveforms(last_used_unix_ms);",
        )?;

        Ok(Self {
            connection,
            _cache_guard: cache_guard,
        })
    }

    pub(crate) fn load(&self, fingerprint: &TrackFingerprint) -> Result<Option<Vec<f32>>> {
        let cached: Option<(i64, i64, i64, i64, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT file_size_bytes, modified_at_unix_ns, format_version, sample_count, peaks
                 FROM waveforms
                 WHERE path = ?1",
                params![fingerprint.path.as_slice()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;

        let Some((file_size_bytes, modified_at_unix_ns, format_version, sample_count, peaks)) =
            cached
        else {
            return Ok(None);
        };

        if file_size_bytes == fingerprint.file_size_bytes
            && modified_at_unix_ns == fingerprint.modified_at_unix_ns
            && format_version == CACHE_FORMAT_VERSION
            && sample_count == WAVEFORM_SAMPLE_COUNT as i64
            && peaks.len() == WAVEFORM_SAMPLE_COUNT
        {
            if let Err(error) = self.connection.execute(
                "UPDATE waveforms SET last_used_unix_ms = ?1 WHERE path = ?2",
                params![unix_timestamp_ms(), fingerprint.path.as_slice()],
            ) {
                tracing::debug!(%error, "Could not update waveform cache recency");
            }
            return Ok(Some(
                peaks
                    .into_iter()
                    .map(|sample| f32::from(sample) / f32::from(u8::MAX))
                    .collect(),
            ));
        }

        self.connection.execute(
            "DELETE FROM waveforms WHERE path = ?1",
            params![fingerprint.path.as_slice()],
        )?;

        Ok(None)
    }

    pub(crate) fn store(&self, fingerprint: &TrackFingerprint, peaks: &[f32]) -> Result<()> {
        ensure!(
            peaks.len() == WAVEFORM_SAMPLE_COUNT,
            "Waveform sample count does not match the cache format"
        );

        let packed_peaks = peaks
            .iter()
            .map(|sample| {
                let sample = if sample.is_finite() {
                    sample.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (sample * f32::from(u8::MAX)).round() as u8
            })
            .collect::<Vec<_>>();

        self.connection.execute(
            "INSERT INTO waveforms (
                path,
                file_size_bytes,
                modified_at_unix_ns,
                format_version,
                sample_count,
                peaks,
                last_used_unix_ms
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(path) DO UPDATE SET
                file_size_bytes = excluded.file_size_bytes,
                modified_at_unix_ns = excluded.modified_at_unix_ns,
                format_version = excluded.format_version,
                sample_count = excluded.sample_count,
                peaks = excluded.peaks,
                last_used_unix_ms = excluded.last_used_unix_ms",
            params![
                fingerprint.path.as_slice(),
                fingerprint.file_size_bytes,
                fingerprint.modified_at_unix_ns,
                CACHE_FORMAT_VERSION,
                WAVEFORM_SAMPLE_COUNT as i64,
                packed_peaks.as_slice(),
                unix_timestamp_ms()
            ],
        )?;
        if WAVEFORM_CACHE_PRUNE_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(32)
        {
            prune_cache(&self.connection)?;
        }

        Ok(())
    }
}

fn unix_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn prune_cache(connection: &Connection) -> Result<()> {
    prune_cache_with_limits(connection, MAX_CACHE_ENTRIES, MAX_CACHE_BYTES)
}

fn prune_cache_with_limits(
    connection: &Connection,
    max_entries: i64,
    max_bytes: i64,
) -> Result<()> {
    let (mut entry_count, mut cache_bytes): (i64, i64) = connection.query_row(
        "SELECT COUNT(*), COALESCE(SUM(length(path) + length(peaks) + 64), 0)
         FROM waveforms",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if entry_count <= max_entries && cache_bytes <= max_bytes {
        return Ok(());
    }

    let mut statement = connection.prepare(
        "SELECT length(path) + length(peaks) + 64
         FROM waveforms
         ORDER BY last_used_unix_ms ASC, path ASC",
    )?;
    let mut rows = statement.query([])?;
    let mut remove_count = 0_i64;
    while (entry_count > max_entries || cache_bytes > max_bytes)
        && let Some(row) = rows.next()?
    {
        let entry_bytes: i64 = row.get(0)?;
        entry_count = entry_count.saturating_sub(1);
        cache_bytes = cache_bytes.saturating_sub(entry_bytes);
        remove_count = remove_count.saturating_add(1);
    }
    drop(rows);
    drop(statement);

    if remove_count > 0 {
        connection.execute(
            "DELETE FROM waveforms
             WHERE path IN (
                 SELECT path FROM waveforms
                 ORDER BY last_used_unix_ms ASC, path ASC
                 LIMIT ?1
             )",
            [remove_count],
        )?;
        connection.execute_batch("PRAGMA incremental_vacuum(128)")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use rusqlite::Connection;
    use std::fs;
    use tempfile::tempdir;

    use super::{TrackFingerprint, WAVEFORM_SAMPLE_COUNT, WaveformCache, prune_cache_with_limits};

    #[test]
    fn waveform_cache_round_trips_compact_samples_in_one_database_file() -> Result<()> {
        let directory = tempdir()?;
        let track_path = directory.path().join("track.flac");
        fs::write(&track_path, b"waveform cache fixture")?;
        let fingerprint = TrackFingerprint::read(&track_path)?;
        let database_path = directory
            .path()
            .join("waveform")
            .join("waveform-cache.sqlite3");
        let peaks = (0..WAVEFORM_SAMPLE_COUNT)
            .map(|index| index as f32 / (WAVEFORM_SAMPLE_COUNT - 1) as f32)
            .collect::<Vec<_>>();

        let cache = WaveformCache::open(&database_path)?;
        cache.store(&fingerprint, &peaks)?;
        let loaded = cache
            .load(&fingerprint)?
            .expect("waveform should be cached");

        assert_eq!(loaded.len(), WAVEFORM_SAMPLE_COUNT);
        for (actual, expected) in loaded.iter().zip(peaks) {
            assert!((actual - expected).abs() <= 1.0 / 255.0);
        }

        drop(cache);

        let entries = fs::read_dir(database_path.parent().unwrap())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("waveform-cache.sqlite3")]
        );

        Ok(())
    }

    #[test]
    fn changing_one_track_invalidates_only_its_waveform() -> Result<()> {
        let directory = tempdir()?;
        let first_track = directory.path().join("first.flac");
        let second_track = directory.path().join("second.flac");
        fs::write(&first_track, b"first track")?;
        fs::write(&second_track, b"second track")?;

        let first_fingerprint = TrackFingerprint::read(&first_track)?;
        let second_fingerprint = TrackFingerprint::read(&second_track)?;
        let database_path = directory
            .path()
            .join("waveform")
            .join("waveform-cache.sqlite3");
        let peaks = vec![0.5; WAVEFORM_SAMPLE_COUNT];
        let cache = WaveformCache::open(&database_path)?;
        cache.store(&first_fingerprint, &peaks)?;
        cache.store(&second_fingerprint, &peaks)?;

        fs::write(&first_track, b"first track after it changed")?;
        let changed_first_fingerprint = TrackFingerprint::read(&first_track)?;

        assert_ne!(first_fingerprint, changed_first_fingerprint);
        assert!(cache.load(&changed_first_fingerprint)?.is_none());
        assert_eq!(
            cache.load(&second_fingerprint)?,
            Some(vec![128.0 / 255.0; WAVEFORM_SAMPLE_COUNT])
        );

        Ok(())
    }

    #[test]
    fn track_fingerprints_use_the_full_path() -> Result<()> {
        let directory = tempdir()?;
        let first_folder = directory.path().join("first");
        let second_folder = directory.path().join("second");
        fs::create_dir_all(&first_folder)?;
        fs::create_dir_all(&second_folder)?;
        let first_track = first_folder.join("same.flac");
        let second_track = second_folder.join("same.flac");
        fs::write(&first_track, b"same content")?;
        fs::write(&second_track, b"same content")?;

        assert_ne!(
            TrackFingerprint::read(&first_track)?,
            TrackFingerprint::read(&second_track)?
        );

        Ok(())
    }

    #[test]
    fn waveform_cache_migrates_existing_entries_without_rebuilding_them() -> Result<()> {
        let directory = tempdir()?;
        let track_path = directory.path().join("legacy-track.flac");
        fs::write(&track_path, b"legacy waveform cache fixture")?;
        let fingerprint = TrackFingerprint::read(&track_path)?;
        let database_path = directory.path().join("waveform-cache.sqlite3");
        let legacy_peaks = vec![200_u8; WAVEFORM_SAMPLE_COUNT];

        {
            let connection = Connection::open(&database_path)?;
            connection.execute_batch(
                "CREATE TABLE waveforms (
                    path BLOB NOT NULL PRIMARY KEY,
                    file_size_bytes INTEGER NOT NULL,
                    modified_at_unix_ns INTEGER NOT NULL,
                    format_version INTEGER NOT NULL,
                    sample_count INTEGER NOT NULL,
                    peaks BLOB NOT NULL
                ) WITHOUT ROWID;",
            )?;
            connection.execute(
                "INSERT INTO waveforms (
                    path, file_size_bytes, modified_at_unix_ns,
                    format_version, sample_count, peaks
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    fingerprint.path.as_slice(),
                    fingerprint.file_size_bytes,
                    fingerprint.modified_at_unix_ns,
                    super::CACHE_FORMAT_VERSION,
                    WAVEFORM_SAMPLE_COUNT as i64,
                    legacy_peaks.as_slice()
                ],
            )?;
        }

        let cache = WaveformCache::open(&database_path)?;
        assert_eq!(
            cache.load(&fingerprint)?,
            Some(vec![200.0 / 255.0; WAVEFORM_SAMPLE_COUNT])
        );
        let last_used: i64 = cache.connection.query_row(
            "SELECT last_used_unix_ms FROM waveforms WHERE path = ?1",
            rusqlite::params![fingerprint.path.as_slice()],
            |row| row.get(0),
        )?;
        assert!(last_used > 0);
        Ok(())
    }

    #[test]
    fn waveform_cache_evicts_only_the_least_recently_used_entries() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.flac");
        let second = directory.path().join("second.flac");
        let third = directory.path().join("third.flac");
        for path in [&first, &second, &third] {
            fs::write(path, path.file_name().unwrap().as_encoded_bytes())?;
        }
        let first_fingerprint = TrackFingerprint::read(&first)?;
        let second_fingerprint = TrackFingerprint::read(&second)?;
        let third_fingerprint = TrackFingerprint::read(&third)?;
        let database_path = directory.path().join("waveform-cache.sqlite3");
        let cache = WaveformCache::open(&database_path)?;
        let peaks = vec![0.5; WAVEFORM_SAMPLE_COUNT];
        cache.store(&first_fingerprint, &peaks)?;
        cache.store(&second_fingerprint, &peaks)?;
        cache.store(&third_fingerprint, &peaks)?;
        cache.connection.execute(
            "UPDATE waveforms SET last_used_unix_ms = CASE path
                WHEN ?1 THEN 1 WHEN ?2 THEN 2 WHEN ?3 THEN 3 END",
            rusqlite::params![
                first_fingerprint.path.as_slice(),
                second_fingerprint.path.as_slice(),
                third_fingerprint.path.as_slice()
            ],
        )?;
        assert!(cache.load(&first_fingerprint)?.is_some());

        prune_cache_with_limits(&cache.connection, 2, i64::MAX)?;

        assert!(cache.load(&first_fingerprint)?.is_some());
        assert!(cache.load(&second_fingerprint)?.is_none());
        assert!(cache.load(&third_fingerprint)?.is_some());
        Ok(())
    }

    #[test]
    fn waveform_cache_creates_its_parent_directory() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory
            .path()
            .join("waveform")
            .join("nested")
            .join("waveform-cache.sqlite3");

        let cache = WaveformCache::open(&database_path)?;
        drop(cache);

        assert!(database_path.is_file());
        Ok(())
    }
}
