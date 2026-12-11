use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const MAX_CACHE_ENTRIES: usize = 4_096;
const MAX_CACHE_BYTES: i64 = 32 * 1024 * 1024;
const MAX_CACHE_ENTRY_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHE_KEY_BYTES: usize = 16 * 1024;
const MAX_CACHE_AGE_SECONDS: i64 = 180 * 24 * 60 * 60;
const LEGACY_MAX_CACHE_ENTRY_BYTES: u64 = 4 * 1024 * 1024;

static CACHE: OnceLock<Mutex<Option<Connection>>> = OnceLock::new();

#[derive(Deserialize)]
struct LegacyCacheEntry {
    key: String,
    checked_at_unix: u64,
    value: Option<serde_json::Value>,
}

fn valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

fn unix_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn initialize_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS online_metadata_cache (
             namespace TEXT NOT NULL,
             cache_key TEXT NOT NULL,
             value_json BLOB,
             checked_at_unix INTEGER NOT NULL,
             last_used_unix_ms INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (namespace, cache_key)
         );
         CREATE INDEX IF NOT EXISTS online_metadata_cache_checked_at
             ON online_metadata_cache(checked_at_unix);",
    )?;

    let has_last_used_column = {
        let mut statement = connection.prepare("PRAGMA table_info(online_metadata_cache)")?;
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
            "ALTER TABLE online_metadata_cache
             ADD COLUMN last_used_unix_ms INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        connection.execute(
            "UPDATE online_metadata_cache
             SET last_used_unix_ms = checked_at_unix * 1000
             WHERE last_used_unix_ms = 0",
            [],
        )?;
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS online_metadata_cache_last_used
         ON online_metadata_cache(last_used_unix_ms);",
    )?;
    Ok(())
}

fn migrate_legacy_cache(connection: &mut Connection, cache_dir: &Path) -> Result<()> {
    let legacy_root = cache_dir.join("online-metadata");
    if !legacy_root.is_dir() {
        return Ok(());
    }

    let namespace_entries = match fs::read_dir(&legacy_root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(path = %legacy_root.display(), %error, "Could not inspect legacy online metadata cache");
            return Ok(());
        }
    };

    let mut migration_complete = true;
    let transaction = connection.transaction()?;
    for namespace_entry in namespace_entries {
        let namespace_entry = match namespace_entry {
            Ok(entry) => entry,
            Err(error) => {
                migration_complete = false;
                tracing::debug!(path = %legacy_root.display(), %error, "Could not read a legacy metadata namespace");
                continue;
            }
        };
        let namespace_path = namespace_entry.path();
        if !namespace_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            migration_complete = false;
            continue;
        }
        let Some(namespace) = namespace_path.file_name().and_then(|name| name.to_str()) else {
            migration_complete = false;
            continue;
        };
        if !valid_namespace(namespace) {
            migration_complete = false;
            continue;
        }

        let files = match fs::read_dir(&namespace_path) {
            Ok(files) => files,
            Err(error) => {
                migration_complete = false;
                tracing::debug!(path = %namespace_path.display(), %error, "Could not inspect a legacy metadata namespace");
                continue;
            }
        };
        for file in files {
            let file = match file {
                Ok(file) => file,
                Err(error) => {
                    migration_complete = false;
                    tracing::debug!(path = %namespace_path.display(), %error, "Could not read a legacy metadata entry");
                    continue;
                }
            };
            let path = file.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                migration_complete = false;
                continue;
            }
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    migration_complete = false;
                    tracing::debug!(path = %path.display(), %error, "Could not inspect a legacy metadata entry");
                    continue;
                }
            };
            if !metadata.is_file() || metadata.len() > LEGACY_MAX_CACHE_ENTRY_BYTES {
                migration_complete = false;
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    migration_complete = false;
                    tracing::debug!(path = %path.display(), %error, "Could not read a legacy metadata entry");
                    continue;
                }
            };
            let entry = match serde_json::from_slice::<LegacyCacheEntry>(&bytes) {
                Ok(entry) => entry,
                Err(error) => {
                    migration_complete = false;
                    tracing::debug!(path = %path.display(), %error, "Could not decode a legacy metadata entry");
                    continue;
                }
            };
            if entry.key.len() > MAX_CACHE_KEY_BYTES {
                migration_complete = false;
                continue;
            }
            let Ok(checked_at_unix) = i64::try_from(entry.checked_at_unix) else {
                migration_complete = false;
                continue;
            };
            let value_json = entry
                .value
                .map(|value| serde_json::to_vec(&value))
                .transpose()?;
            if value_json
                .as_ref()
                .is_some_and(|value| value.len() > MAX_CACHE_ENTRY_BYTES)
            {
                migration_complete = false;
                continue;
            }

            let last_used_unix_ms = checked_at_unix.saturating_mul(1_000);
            transaction.execute(
                "INSERT INTO online_metadata_cache
                 (namespace, cache_key, value_json, checked_at_unix, last_used_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(namespace, cache_key) DO UPDATE SET
                    value_json = excluded.value_json,
                    checked_at_unix = excluded.checked_at_unix,
                    last_used_unix_ms = excluded.last_used_unix_ms
                 WHERE excluded.checked_at_unix > online_metadata_cache.checked_at_unix",
                params![
                    namespace,
                    entry.key,
                    value_json,
                    checked_at_unix,
                    last_used_unix_ms
                ],
            )?;
        }
    }
    transaction.commit()?;

    if migration_complete {
        if let Err(error) = fs::remove_dir_all(&legacy_root) {
            tracing::debug!(path = %legacy_root.display(), %error, "Could not remove migrated legacy online metadata cache");
        }
    } else {
        tracing::debug!(path = %legacy_root.display(), "Kept legacy online metadata cache because some entries could not be migrated");
    }
    Ok(())
}

fn prune_cache(connection: &Connection) -> Result<()> {
    prune_cache_with_limits(connection, MAX_CACHE_ENTRIES as i64, MAX_CACHE_BYTES)
}

fn prune_cache_with_limits(
    connection: &Connection,
    max_entries: i64,
    max_cache_bytes: i64,
) -> Result<()> {
    let expired = connection.execute(
        "DELETE FROM online_metadata_cache WHERE checked_at_unix < ?1",
        [unix_timestamp().saturating_sub(MAX_CACHE_AGE_SECONDS)],
    )?;
    let mut pruned = expired > 0;
    loop {
        let (entry_count, cache_bytes): (i64, i64) = connection.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(length(CAST(namespace AS BLOB))
                        + length(CAST(cache_key AS BLOB))
                        + COALESCE(length(value_json), 0) + 64), 0)
             FROM online_metadata_cache",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if entry_count <= max_entries && cache_bytes <= max_cache_bytes {
            break;
        }

        let removed = connection.execute(
            "DELETE FROM online_metadata_cache
             WHERE rowid = (
                 SELECT rowid FROM online_metadata_cache
                 ORDER BY last_used_unix_ms ASC, checked_at_unix ASC, namespace ASC, cache_key ASC
                 LIMIT 1
             )",
            [],
        )?;
        if removed == 0 {
            break;
        }
        pruned = true;
    }

    if pruned {
        connection.execute_batch("PRAGMA incremental_vacuum(128)")?;
    }
    Ok(())
}

fn open_cache_connection() -> Result<Connection> {
    let directories = ProjectDirs::from("io", "github", "Neyva")
        .context("Could not determine the Neyva cache directory")?;
    fs::create_dir_all(directories.cache_dir()).with_context(|| {
        format!(
            "Could not create cache directory {}",
            directories.cache_dir().display()
        )
    })?;

    let path = directories.cache_dir().join("online-metadata.sqlite3");
    let mut connection = Connection::open(&path)
        .with_context(|| format!("Could not open online metadata cache {}", path.display()))?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_schema(&connection)?;
    migrate_legacy_cache(&mut connection, directories.cache_dir())?;
    prune_cache(&connection)?;
    Ok(connection)
}

pub(crate) fn with_cache_closed<T>(operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.take();
    operation()
}

fn cache_connection() -> Result<MutexGuard<'static, Option<Connection>>> {
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.is_none() {
        *cache = Some(open_cache_connection()?);
    }
    Ok(cache)
}

fn touch_entry(connection: &Connection, namespace: &str, key: &str) {
    if let Err(error) = connection.execute(
        "UPDATE online_metadata_cache SET last_used_unix_ms = ?1
         WHERE namespace = ?2 AND cache_key = ?3",
        params![unix_timestamp_ms(), namespace, key],
    ) {
        tracing::debug!(%error, namespace, "Could not update online metadata cache recency");
    }
}

fn read_entry<T>(
    connection: &Connection,
    namespace: &str,
    key: &str,
    positive_ttl: Duration,
    negative_ttl: Duration,
) -> Option<Option<T>>
where
    T: DeserializeOwned,
{
    let row: Option<(Option<Vec<u8>>, i64)> = match connection
        .query_row(
            "SELECT value_json, checked_at_unix
             FROM online_metadata_cache
             WHERE namespace = ?1 AND cache_key = ?2",
            params![namespace, key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    {
        Ok(row) => row,
        Err(error) => {
            tracing::debug!(%error, "Could not read online metadata cache entry");
            return None;
        }
    };
    let (value_json, checked_at_unix) = row?;

    let ttl = if value_json.is_some() {
        positive_ttl
    } else {
        negative_ttl
    };
    let age = Duration::from_secs(
        u64::try_from(unix_timestamp().saturating_sub(checked_at_unix)).unwrap_or(0),
    );
    if age >= ttl {
        let _ = connection.execute(
            "DELETE FROM online_metadata_cache
             WHERE namespace = ?1 AND cache_key = ?2",
            params![namespace, key],
        );
        return None;
    }

    let Some(value_json) = value_json else {
        touch_entry(connection, namespace, key);
        return Some(None);
    };
    match serde_json::from_slice::<T>(&value_json) {
        Ok(value) => {
            touch_entry(connection, namespace, key);
            Some(Some(value))
        }
        Err(error) => {
            tracing::debug!(%error, namespace, "Could not decode online metadata cache entry");
            let _ = connection.execute(
                "DELETE FROM online_metadata_cache
                 WHERE namespace = ?1 AND cache_key = ?2",
                params![namespace, key],
            );
            None
        }
    }
}
fn write_entry<T>(
    connection: &Connection,
    namespace: &str,
    key: &str,
    value: Option<&T>,
) -> Result<()>
where
    T: Serialize,
{
    let value_json = value
        .map(serde_json::to_vec)
        .transpose()
        .context("Could not serialize an online metadata cache entry")?;
    if value_json
        .as_ref()
        .is_some_and(|value| value.len() > MAX_CACHE_ENTRY_BYTES)
    {
        tracing::debug!(
            namespace,
            "Skipped an oversized online metadata cache entry"
        );
        return Ok(());
    }

    let checked_at_unix = unix_timestamp();
    connection.execute(
        "INSERT INTO online_metadata_cache
         (namespace, cache_key, value_json, checked_at_unix, last_used_unix_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(namespace, cache_key) DO UPDATE SET
             value_json = excluded.value_json,
             checked_at_unix = excluded.checked_at_unix,
             last_used_unix_ms = excluded.last_used_unix_ms",
        params![
            namespace,
            key,
            value_json,
            checked_at_unix,
            unix_timestamp_ms()
        ],
    )?;
    prune_cache(connection)?;
    Ok(())
}

pub(crate) fn read<T>(
    namespace: &str,
    key: &str,
    positive_ttl: Duration,
    negative_ttl: Duration,
) -> Option<Option<T>>
where
    T: DeserializeOwned,
{
    if !valid_namespace(namespace) || key.len() > MAX_CACHE_KEY_BYTES {
        return None;
    }

    let _cache_guard = crate::cache::cache_io_read_guard();
    let cache = match cache_connection() {
        Ok(cache) => cache,
        Err(error) => {
            tracing::debug!(%error, "Could not initialize persistent online metadata cache");
            return None;
        }
    };
    let connection = cache.as_ref()?;
    read_entry(connection, namespace, key, positive_ttl, negative_ttl)
}

pub(crate) fn write<T>(namespace: &str, key: &str, value: Option<&T>) -> Result<()>
where
    T: Serialize,
{
    if !valid_namespace(namespace) {
        anyhow::bail!("Invalid online metadata cache namespace");
    }
    if key.len() > MAX_CACHE_KEY_BYTES {
        anyhow::bail!("Online metadata cache key is too large");
    }

    let _cache_guard = crate::cache::cache_io_read_guard();
    let cache = cache_connection()?;
    let connection = cache
        .as_ref()
        .context("Persistent online metadata cache is not initialized")?;
    write_entry(connection, namespace, key, value)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rusqlite::Connection;
    use serde::Deserialize;
    use tempfile::tempdir;

    use super::{
        initialize_schema, migrate_legacy_cache, prune_cache_with_limits, read_entry, write_entry,
    };

    #[test]
    fn cache_persists_typed_values_and_negative_results_across_reopens() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("cache.sqlite3");
        {
            let connection = Connection::open(&path)?;
            initialize_schema(&connection)?;
            write_entry(
                &connection,
                "lyrics-synced",
                "positive",
                Some(&"cached lyrics".to_owned()),
            )?;
            write_entry::<String>(&connection, "lyrics-negative", "negative", None)?;
        }

        let connection = Connection::open(&path)?;
        initialize_schema(&connection)?;
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "positive",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("cached lyrics".to_owned()))
        );
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-negative",
                "negative",
                Duration::ZERO,
                Duration::from_secs(60),
            ),
            Some(None)
        );
        Ok(())
    }

    #[test]
    fn migration_keeps_the_newest_value_between_legacy_and_sqlite() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let cache_dir = directory.path();
        let legacy_namespace = cache_dir.join("online-metadata").join("lyrics-synced");
        std::fs::create_dir_all(&legacy_namespace)?;
        let mut connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        write_entry(
            &connection,
            "lyrics-synced",
            "legacy-newer",
            Some(&"older sqlite value".to_owned()),
        )?;
        write_entry(
            &connection,
            "lyrics-synced",
            "sqlite-newer",
            Some(&"newer sqlite value".to_owned()),
        )?;

        let now = super::unix_timestamp() as u64;
        for (key, checked_at_unix, value) in [
            ("legacy-newer", now + 5, "newer legacy value"),
            ("sqlite-newer", now.saturating_sub(5), "older legacy value"),
        ] {
            let entry = serde_json::json!({
                "key": key,
                "checked_at_unix": checked_at_unix,
                "value": value
            });
            std::fs::write(
                legacy_namespace.join(format!("{key}.json")),
                serde_json::to_vec(&entry)?,
            )?;
        }

        migrate_legacy_cache(&mut connection, cache_dir)?;

        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "legacy-newer",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("newer legacy value".to_owned()))
        );
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "sqlite-newer",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("newer sqlite value".to_owned()))
        );
        assert!(!cache_dir.join("online-metadata").exists());
        Ok(())
    }

    #[test]
    fn keeps_legacy_cache_files_when_migration_is_incomplete() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let cache_dir = directory.path();
        let legacy_namespace = cache_dir.join("online-metadata").join("lyrics-synced");
        std::fs::create_dir_all(&legacy_namespace)?;
        std::fs::write(legacy_namespace.join("broken.json"), b"not json")?;
        std::fs::write(
            legacy_namespace.join("valid.json"),
            serde_json::to_vec(&serde_json::json!({
                "key": "valid",
                "checked_at_unix": super::unix_timestamp(),
                "value": "cached lyrics"
            }))?,
        )?;

        let mut connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        migrate_legacy_cache(&mut connection, cache_dir)?;

        assert!(cache_dir.join("online-metadata").exists());
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "valid",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("cached lyrics".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn migrates_last_used_column_without_losing_existing_cache_entries() -> anyhow::Result<()> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(
            "CREATE TABLE online_metadata_cache (
                namespace TEXT NOT NULL,
                cache_key TEXT NOT NULL,
                value_json BLOB,
                checked_at_unix INTEGER NOT NULL,
                PRIMARY KEY (namespace, cache_key)
            );",
        )?;
        let checked_at = super::unix_timestamp() - 10;
        connection.execute(
            "INSERT INTO online_metadata_cache
             (namespace, cache_key, value_json, checked_at_unix)
             VALUES ('lyrics-synced', 'kept', ?1, ?2)",
            rusqlite::params![serde_json::to_vec("cached lyrics")?, checked_at],
        )?;

        initialize_schema(&connection)?;

        let last_used: i64 = connection.query_row(
            "SELECT last_used_unix_ms FROM online_metadata_cache
             WHERE namespace = 'lyrics-synced' AND cache_key = 'kept'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(last_used, checked_at * 1_000);
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "kept",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("cached lyrics".to_owned()))
        );
        Ok(())
    }

    #[test]
    fn recent_cache_hits_survive_capacity_eviction() -> anyhow::Result<()> {
        let connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        write_entry(
            &connection,
            "lyrics-synced",
            "frequent",
            Some(&"used".to_owned()),
        )?;
        write_entry(&connection, "lyrics-synced", "old", Some(&"old".to_owned()))?;
        connection.execute(
            "UPDATE online_metadata_cache SET last_used_unix_ms = CASE cache_key
                WHEN 'frequent' THEN 1 WHEN 'old' THEN 2 END",
            [],
        )?;

        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "frequent",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some("used".to_owned()))
        );
        prune_cache_with_limits(&connection, 1, i64::MAX)?;

        let remaining: String =
            connection.query_row("SELECT cache_key FROM online_metadata_cache", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, "frequent");
        Ok(())
    }

    #[test]
    fn prunes_entries_older_than_the_global_cache_age() -> anyhow::Result<()> {
        let connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        write_entry(
            &connection,
            "lyrics-synced",
            "old-entry",
            Some(&"cached lyrics".to_owned()),
        )?;
        connection.execute(
            "UPDATE online_metadata_cache SET checked_at_unix = ?1",
            [super::unix_timestamp() - super::MAX_CACHE_AGE_SECONDS - 1],
        )?;

        super::prune_cache(&connection)?;
        let remaining: i64 =
            connection.query_row("SELECT COUNT(*) FROM online_metadata_cache", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, 0);
        Ok(())
    }

    #[test]
    fn cache_expires_entries_using_the_positive_or_negative_ttl() -> anyhow::Result<()> {
        let connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        write_entry(
            &connection,
            "lyrics-synced",
            "positive",
            Some(&"cached lyrics".to_owned()),
        )?;
        write_entry::<String>(&connection, "lyrics-negative", "negative", None)?;

        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-synced",
                "positive",
                Duration::ZERO,
                Duration::from_secs(60),
            ),
            None
        );
        assert_eq!(
            read_entry::<String>(
                &connection,
                "lyrics-negative",
                "negative",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn migrates_legacy_json_cache_entries_into_sqlite() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let cache_dir = directory.path();
        let legacy_namespace = cache_dir.join("online-metadata").join("lyrics-synced");
        std::fs::create_dir_all(&legacy_namespace)?;
        let legacy_entry = serde_json::json!({
            "key": "legacy-track",
            "checked_at_unix": super::unix_timestamp(),
            "value": {
                "text": "[00:01.00]Legacy lyric",
                "synchronized": true
            }
        });
        std::fs::write(
            legacy_namespace.join("legacy.json"),
            serde_json::to_vec(&legacy_entry)?,
        )?;

        let mut connection = Connection::open_in_memory()?;
        initialize_schema(&connection)?;
        migrate_legacy_cache(&mut connection, cache_dir)?;

        #[derive(Debug, Deserialize, PartialEq, Eq)]
        struct CachedLyrics {
            text: String,
            synchronized: bool,
        }

        assert_eq!(
            read_entry::<CachedLyrics>(
                &connection,
                "lyrics-synced",
                "legacy-track",
                Duration::from_secs(60),
                Duration::ZERO,
            ),
            Some(Some(CachedLyrics {
                text: "[00:01.00]Legacy lyric".to_owned(),
                synchronized: true,
            }))
        );
        assert!(!cache_dir.join("online-metadata").exists());
        Ok(())
    }
}
