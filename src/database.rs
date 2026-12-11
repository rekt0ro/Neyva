use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::library::artist_identity::fold_artist_diacritics;

pub(crate) const DATABASE_SCHEMA_VERSION: i64 = 19;
const TRACK_METADATA_VERSION: i64 = 2;
const COLLECTION_ARTWORK_ALBUM_LIMIT: usize = 4;
const LIBRARY_SCAN_BATCH_SIZE: usize = 128;
const TRACK_FTS_MAINTENANCE_THRESHOLD: usize = 4_096;
const COLLECTION_FTS_MAINTENANCE_THRESHOLD: usize = 128;
const FTS_MAINTENANCE_MERGE_PAGE_BUDGET: i64 = 256;
const FTS_MAINTENANCE_MERGE_ROUNDS: usize = 4;
const BULK_LIBRARY_DELETE_THRESHOLD: usize = 64;
const BULK_LIBRARY_DELETE_CHUNK_SIZE: usize = 400;

pub(crate) fn path_to_database_key(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut encoded = String::with_capacity(bytes.len());
    let mut position = 0;

    while position < bytes.len() {
        let remaining = &bytes[position..];
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                append_valid_path_segment(&mut encoded, valid);
                break;
            }
            Err(error) => {
                let valid_length = error.valid_up_to();
                if valid_length > 0 {
                    let valid = std::str::from_utf8(&remaining[..valid_length])
                        .expect("the UTF-8 validator identified a valid prefix");
                    append_valid_path_segment(&mut encoded, valid);
                }

                let invalid_start = position + valid_length;
                let invalid_length = error.error_len().unwrap_or(bytes.len() - invalid_start);
                for byte in &bytes[invalid_start..invalid_start + invalid_length] {
                    write!(&mut encoded, "%{byte:02X}")
                        .expect("writing a path escape into a String cannot fail");
                }
                position = invalid_start + invalid_length;
            }
        }
    }

    encoded
}

fn append_valid_path_segment(encoded: &mut String, value: &str) {
    for character in value.chars() {
        if character == '%' || character.is_control() {
            let mut buffer = [0_u8; 4];
            for byte in character.encode_utf8(&mut buffer).as_bytes() {
                write!(encoded, "%{byte:02X}")
                    .expect("writing a path escape into a String cannot fail");
            }
        } else {
            encoded.push(character);
        }
    }
}

pub(crate) fn path_from_database_key(value: &str) -> PathBuf {
    let encoded = value.as_bytes();
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut position = 0;

    while position < encoded.len() {
        if encoded[position] == b'%'
            && position + 2 < encoded.len()
            && let (Some(high), Some(low)) = (
                (encoded[position + 1] as char).to_digit(16),
                (encoded[position + 2] as char).to_digit(16),
            )
        {
            decoded.push(((high << 4) | low) as u8);
            position += 3;
        } else {
            decoded.push(encoded[position]);
            position += 1;
        }
    }

    PathBuf::from(std::ffi::OsString::from_vec(decoded))
}

fn migrate_path_storage(connection: &Connection) -> Result<()> {
    let mut path_tables = vec![("tracks", "file_path")];
    for table in [
        ("library_exclusions", "file_path"),
        ("library_roots", "path"),
        ("library_directories", "path"),
    ] {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type = 'table' AND name = ?1
            )",
            [table.0],
            |row| row.get(0),
        )?;
        if exists {
            path_tables.push(table);
        }
    }

    let mut paths = HashSet::new();
    for &(table, column) in &path_tables {
        let query = format!("SELECT {column} FROM {table}");
        let mut statement = connection.prepare(&query)?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for path in rows {
            paths.insert(path?);
        }
    }

    connection.execute_batch(
        "CREATE TEMP TABLE neyva_path_migration (
            original_path TEXT PRIMARY KEY,
            staged_path TEXT NOT NULL UNIQUE,
            encoded_path TEXT NOT NULL
        );",
    )?;
    {
        let mut statement = connection.prepare(
            "INSERT INTO neyva_path_migration (original_path, staged_path, encoded_path)
             VALUES (?1, ?2, ?3)",
        )?;
        for (index, path) in paths.iter().enumerate() {
            let staged = format!("\u{1}neyva-path-migration-{index}");
            let encoded = path_to_database_key(Path::new(path));
            statement.execute(params![path, staged, encoded])?;
        }
    }

    for &(table, column) in &path_tables {
        let query = format!(
            "UPDATE {table}
             SET {column} = (
                 SELECT staged_path FROM neyva_path_migration
                 WHERE original_path = {table}.{column}
             )
             WHERE {column} IN (SELECT original_path FROM neyva_path_migration)"
        );
        connection.execute(&query, [])?;
    }

    for &(table, column) in &path_tables {
        let query = format!(
            "UPDATE {table}
             SET {column} = (
                 SELECT encoded_path FROM neyva_path_migration
                 WHERE staged_path = {table}.{column}
             )
             WHERE {column} IN (SELECT staged_path FROM neyva_path_migration)"
        );
        connection.execute(&query, [])?;
    }

    if path_tables
        .iter()
        .any(|(table, _)| *table == "library_directories")
    {
        connection.execute("DELETE FROM library_directories", [])?;
    }
    connection.execute_batch("DROP TABLE neyva_path_migration;")?;
    Ok(())
}

pub struct Database {
    connection: Connection,
    pending_track_changes: usize,
    pending_collection_changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScannedTrack {
    pub path: PathBuf,
    pub title: String,
    pub artist: Option<String>,
    pub additional_artists: Vec<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub release_year: Option<i32>,
    pub genres: Vec<String>,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub duration_ms: Option<i64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub codec: Option<String>,
    pub bit_depth: Option<u32>,
    pub file_size_bytes: u64,
    pub modified_at_unix_ns: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackFileState {
    file_size_bytes: Option<i64>,
    modified_at_unix_ns: Option<i64>,
    metadata_version: i64,
}

impl TrackFileState {
    pub(crate) fn is_unchanged(
        &self,
        file_size_bytes: u64,
        modified_at_unix_ns: Option<i64>,
    ) -> bool {
        self.file_size_bytes == Some(i64::try_from(file_size_bytes).unwrap_or(i64::MAX))
            && self.modified_at_unix_ns == modified_at_unix_ns
            && self.metadata_version == TRACK_METADATA_VERSION
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryTrack {
    pub id: i64,
    pub file_path: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<i64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub release_year: Option<i32>,
    pub file_size_bytes: Option<u64>,
    pub codec: Option<String>,
    pub bit_depth: Option<u32>,
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TrackPageCursor {
    Library {
        title: String,
        file_path: String,
    },
    Search {
        rank: f64,
        title: String,
        file_path: String,
    },
    Artist {
        album_id: i64,
        disc_number: i64,
        track_number: i64,
        title: String,
        file_path: String,
    },
    Album {
        disc_number: i64,
        track_number: i64,
        title: String,
        file_path: String,
    },
    Genre {
        title: String,
        file_path: String,
    },
    Playlist {
        position: i64,
        track_id: i64,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct LibraryTrackPage {
    pub tracks: Vec<LibraryTrack>,
    pub next_cursor: Option<TrackPageCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntity {
    pub id: i64,
    pub name: String,
    pub track_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryAlbum {
    pub id: i64,
    pub name: String,
    pub artist: String,
    pub track_count: i64,
    pub first_track_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: i64,
    pub name: String,
    pub track_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LibrarySearchResults {
    pub tracks: Vec<LibraryTrack>,
    pub artists: Vec<LibraryEntity>,
    pub albums: Vec<LibraryAlbum>,
    pub genres: Vec<LibraryEntity>,
    pub playlists: Vec<PlaylistSummary>,
}

const TRACK_SELECT: &str = "
    SELECT
        t.id,
        t.file_path,
        t.title,
        COALESCE(
            (SELECT group_concat(credit_name, ', ')
             FROM (
                SELECT credited_artist.name AS credit_name
                FROM track_artists ta
                JOIN artists credited_artist ON credited_artist.id = ta.artist_id
                WHERE ta.track_id = t.id
                ORDER BY ta.position
             )),
            a.name
        ),
        al.title,
        t.duration_ms,
        t.sample_rate,
        t.channels,
        (SELECT group_concat(genre_name, ', ')
         FROM (SELECT g.name AS genre_name
               FROM track_genres tg
               JOIN genres g ON g.id = tg.genre_id
               WHERE tg.track_id = t.id
               ORDER BY g.name COLLATE NEYVA_NOCASE)),
        t.disc_number,
        t.track_number,
        al.release_year,
        t.file_size_bytes,
        t.codec,
        t.bit_depth
    FROM tracks t
    LEFT JOIN artists a ON a.id = t.artist_id
    LEFT JOIN albums al ON al.id = t.album_id";

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path)
            .with_context(|| format!("Failed to open database at {}", path.display()))?;

        connection
            .create_collation("NEYVA_NOCASE", |left, right| {
                left.chars()
                    .flat_map(char::to_lowercase)
                    .cmp(right.chars().flat_map(char::to_lowercase))
            })
            .context("Failed to register the Unicode case-insensitive collation")?;

        connection
            .busy_timeout(Duration::from_secs(5))
            .context("Failed to configure the SQLite busy timeout")?;
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA cache_size = -16384;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA mmap_size = 268435456;",
            )
            .context("Failed to configure SQLite")?;

        connection.set_prepared_statement_cache_capacity(64);

        Self::migrate(&mut connection)?;
        connection
            .execute_batch("PRAGMA optimize;")
            .context("Failed to optimize SQLite query statistics")?;

        Ok(Self {
            connection,
            pending_track_changes: 0,
            pending_collection_changes: 0,
        })
    }

    pub(crate) fn open_read_only(path: &Path) -> Result<Self> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| {
                    format!("Failed to open database at {} for reading", path.display())
                })?;

        connection
            .create_collation("NEYVA_NOCASE", |left, right| {
                left.chars()
                    .flat_map(char::to_lowercase)
                    .cmp(right.chars().flat_map(char::to_lowercase))
            })
            .context("Failed to register the Unicode case-insensitive collation")?;

        connection
            .busy_timeout(Duration::from_secs(5))
            .context("Failed to configure the SQLite busy timeout")?;
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .context("Failed to configure the playback database as read-only")?;
        connection.set_prepared_statement_cache_capacity(16);

        Ok(Self {
            connection,
            pending_track_changes: 0,
            pending_collection_changes: 0,
        })
    }

    fn maintain_after_write(&mut self, changed_tracks: usize, removed_collections: usize) {
        self.pending_track_changes = self.pending_track_changes.saturating_add(changed_tracks);
        self.pending_collection_changes = self
            .pending_collection_changes
            .saturating_add(removed_collections);
        if self.pending_track_changes >= TRACK_FTS_MAINTENANCE_THRESHOLD
            || self.pending_collection_changes >= COLLECTION_FTS_MAINTENANCE_THRESHOLD
        {
            maintain_search_indexes(
                &self.connection,
                self.pending_track_changes,
                self.pending_collection_changes,
            );
            self.pending_track_changes = 0;
            self.pending_collection_changes = 0;
        }
    }

    pub fn schema_version(&self) -> Result<i64> {
        self.connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("Failed to read the SQLite schema version")
    }

    fn migrate(connection: &mut Connection) -> Result<()> {
        let mut current_version: i64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("Failed to read the current SQLite schema version")?;

        if current_version > DATABASE_SCHEMA_VERSION {
            bail!(
                "Database schema version {current_version} is newer than the supported version {DATABASE_SCHEMA_VERSION}"
            );
        }

        if current_version == 0 {
            let transaction = connection
                .transaction()
                .context("Failed to start the initial database migration")?;

            transaction
                .execute_batch(
                    "CREATE TABLE schema_migrations (
                        version INTEGER PRIMARY KEY,
                        applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE artists (
                        id INTEGER PRIMARY KEY,
                        name TEXT NOT NULL UNIQUE,
                        sort_name TEXT,
                        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE albums (
                        id INTEGER PRIMARY KEY,
                        title TEXT NOT NULL,
                        artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                        release_year INTEGER CHECK (release_year IS NULL OR release_year >= 0),
                        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                        UNIQUE (title, artist_id)
                    );

                    CREATE TABLE tracks (
                        id INTEGER PRIMARY KEY,
                        file_path TEXT NOT NULL UNIQUE,
                        title TEXT NOT NULL DEFAULT '',
                        artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                        album_id INTEGER REFERENCES albums(id) ON DELETE SET NULL,
                        disc_number INTEGER CHECK (disc_number IS NULL OR disc_number > 0),
                        track_number INTEGER CHECK (track_number IS NULL OR track_number > 0),
                        duration_ms INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
                        sample_rate INTEGER CHECK (sample_rate IS NULL OR sample_rate > 0),
                        channels INTEGER CHECK (channels IS NULL OR channels > 0),
                        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                        updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE INDEX idx_tracks_artist_id ON tracks(artist_id);
                    CREATE INDEX idx_tracks_album_id ON tracks(album_id);

                    CREATE TABLE playlists (
                        id INTEGER PRIMARY KEY,
                        name TEXT NOT NULL,
                        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                        updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE playlist_tracks (
                        playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                        track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                        position INTEGER NOT NULL CHECK (position >= 0),
                        PRIMARY KEY (playlist_id, track_id),
                        UNIQUE (playlist_id, position)
                    );",
                )
                .context("Failed to create the initial SQLite schema")?;

            transaction
                .execute(
                    "INSERT INTO schema_migrations (version) VALUES (?1)",
                    [1_i64],
                )
                .context("Failed to record the initial database migration")?;
            transaction
                .pragma_update(None, "user_version", 1_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the initial database migration")?;
            current_version = 1;
        }

        if current_version < 2 {
            let transaction = connection
                .transaction()
                .context("Failed to start the music library database migration")?;

            transaction
                .execute_batch(
                    "ALTER TABLE tracks ADD COLUMN file_size_bytes INTEGER CHECK (file_size_bytes IS NULL OR file_size_bytes >= 0);
                    ALTER TABLE tracks ADD COLUMN modified_at_unix_ns INTEGER;
                    ALTER TABLE tracks ADD COLUMN codec TEXT;
                    ALTER TABLE tracks ADD COLUMN bit_depth INTEGER CHECK (bit_depth IS NULL OR bit_depth > 0);

                    CREATE TABLE genres (
                        id INTEGER PRIMARY KEY,
                        name TEXT NOT NULL UNIQUE,
                        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE TABLE track_genres (
                        track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                        genre_id INTEGER NOT NULL REFERENCES genres(id) ON DELETE CASCADE,
                        PRIMARY KEY (track_id, genre_id)
                    );

                    CREATE INDEX idx_track_genres_genre_id ON track_genres(genre_id);

                    CREATE TABLE library_roots (
                        id INTEGER PRIMARY KEY,
                        path TEXT NOT NULL UNIQUE,
                        last_scanned_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    CREATE VIRTUAL TABLE tracks_fts USING fts5(
                        track_id UNINDEXED,
                        title,
                        artist,
                        album,
                        genres
                    );

                    INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                    SELECT
                        t.id,
                        t.id,
                        t.title,
                        TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                        COALESCE(al.title, ''),
                        COALESCE((SELECT group_concat(g.name, ' ')
                                  FROM track_genres tg
                                  JOIN genres g ON g.id = tg.genre_id
                                  WHERE tg.track_id = t.id), '')
                    FROM tracks t
                    LEFT JOIN artists a ON a.id = t.artist_id
                    LEFT JOIN albums al ON al.id = t.album_id
                    LEFT JOIN artists aa ON aa.id = al.artist_id;

                    CREATE TRIGGER tracks_fts_after_insert
                    AFTER INSERT ON tracks
                    BEGIN
                        INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                        SELECT new.id, new.id, new.title, TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END), COALESCE(al.title, ''),
                            COALESCE((SELECT group_concat(g.name, ' ')
                                      FROM track_genres tg
                                      JOIN genres g ON g.id = tg.genre_id
                                      WHERE tg.track_id = new.id), '')
                        FROM (SELECT 1) seed
                        LEFT JOIN artists a ON a.id = new.artist_id
                        LEFT JOIN albums al ON al.id = new.album_id
                        LEFT JOIN artists aa ON aa.id = al.artist_id;
                    END;

                    CREATE TRIGGER tracks_fts_after_update
                    AFTER UPDATE OF title, artist_id, album_id ON tracks
                    BEGIN
                        DELETE FROM tracks_fts WHERE rowid = old.id;
                        INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                        SELECT new.id, new.id, new.title, TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END), COALESCE(al.title, ''),
                            COALESCE((SELECT group_concat(g.name, ' ')
                                      FROM track_genres tg
                                      JOIN genres g ON g.id = tg.genre_id
                                      WHERE tg.track_id = new.id), '')
                        FROM (SELECT 1) seed
                        LEFT JOIN artists a ON a.id = new.artist_id
                        LEFT JOIN albums al ON al.id = new.album_id
                        LEFT JOIN artists aa ON aa.id = al.artist_id;
                    END;

                    CREATE TRIGGER tracks_fts_after_delete
                    AFTER DELETE ON tracks
                    BEGIN
                        DELETE FROM tracks_fts WHERE rowid = old.id;
                    END;

                    CREATE TRIGGER track_genres_fts_after_insert
                    AFTER INSERT ON track_genres
                    BEGIN
                        DELETE FROM tracks_fts WHERE rowid = new.track_id;
                        INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                        SELECT t.id, t.id, t.title, TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END), COALESCE(al.title, ''),
                            COALESCE((SELECT group_concat(g.name, ' ')
                                      FROM track_genres tg
                                      JOIN genres g ON g.id = tg.genre_id
                                      WHERE tg.track_id = t.id), '')
                        FROM tracks t
                        LEFT JOIN artists a ON a.id = t.artist_id
                        LEFT JOIN albums al ON al.id = t.album_id
                        LEFT JOIN artists aa ON aa.id = al.artist_id
                        WHERE t.id = new.track_id;
                    END;

                    CREATE TRIGGER track_genres_fts_after_delete
                    AFTER DELETE ON track_genres
                    BEGIN
                        DELETE FROM tracks_fts WHERE rowid = old.track_id;
                        INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                        SELECT t.id, t.id, t.title, TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END), COALESCE(al.title, ''),
                            COALESCE((SELECT group_concat(g.name, ' ')
                                      FROM track_genres tg
                                      JOIN genres g ON g.id = tg.genre_id
                                      WHERE tg.track_id = t.id), '')
                        FROM tracks t
                        LEFT JOIN artists a ON a.id = t.artist_id
                        LEFT JOIN albums al ON al.id = t.album_id
                        LEFT JOIN artists aa ON aa.id = al.artist_id
                        WHERE t.id = old.track_id;
                    END;

                    INSERT INTO schema_migrations (version) VALUES (2);",
                )
                .context("Failed to create the music library schema")?;
            transaction
                .pragma_update(None, "user_version", 2_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the music library schema migration")?;
        }

        if current_version < 3 {
            let transaction = connection
                .transaction()
                .context("Failed to start the library exclusion migration")?;
            transaction
                .execute_batch(
                    "CREATE TABLE library_exclusions (
                        file_path TEXT PRIMARY KEY,
                        excluded_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                    );

                    INSERT INTO schema_migrations (version) VALUES (3);",
                )
                .context("Failed to create the library exclusion table")?;
            transaction
                .pragma_update(None, "user_version", 3_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the library exclusion migration")?;
        }

        if current_version < 4 {
            let transaction = connection
                .transaction()
                .context("Failed to start the library identity migration")?;
            transaction
                .execute_batch(
                    "ALTER TABLE artists ADD COLUMN normalized_name TEXT NOT NULL DEFAULT '';
                     ALTER TABLE albums ADD COLUMN normalized_title TEXT NOT NULL DEFAULT '';",
                )
                .context("Failed to add normalized library identity columns")?;

            merge_existing_collection_identities(&transaction)
                .context("Failed to merge duplicate artists and albums")?;

            transaction
                .execute_batch(
                    "CREATE UNIQUE INDEX idx_artists_normalized_name
                        ON artists(normalized_name);
                     CREATE UNIQUE INDEX idx_albums_normalized_identity
                        ON albums(normalized_title, IFNULL(artist_id, -1));

                     INSERT INTO schema_migrations (version) VALUES (4);",
                )
                .context("Failed to index normalized library identities")?;

            rebuild_track_search_index(&transaction)
                .context("Failed to rebuild the track search index after identity merging")?;

            transaction
                .pragma_update(None, "user_version", 4_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the library identity migration")?;
        }

        if current_version < 5 {
            let transaction = connection
                .transaction()
                .context("Failed to start the compilation album migration")?;

            merge_existing_collection_identities(&transaction)
                .context("Failed to normalize existing album and artist identities")?;
            merge_compilation_albums(&transaction)
                .context("Failed to merge split various-artists albums")?;

            transaction
                .execute(
                    "INSERT INTO schema_migrations (version) VALUES (?1)",
                    [5_i64],
                )
                .context("Failed to record the compilation album migration")?;
            rebuild_track_search_index(&transaction)
                .context("Failed to rebuild track search after compilation merging")?;
            transaction
                .pragma_update(None, "user_version", 5_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the compilation album migration")?;
        }

        if current_version < 6 {
            let transaction = connection
                .transaction()
                .context("Failed to start the multi-artist credit migration")?;
            transaction
                .execute_batch(
                    "ALTER TABLE tracks ADD COLUMN metadata_version INTEGER NOT NULL DEFAULT 0;

                     CREATE TABLE track_artists (
                        track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                        artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
                        position INTEGER NOT NULL CHECK (position >= 0),
                        PRIMARY KEY (track_id, artist_id),
                        UNIQUE (track_id, position)
                     );

                     CREATE INDEX idx_track_artists_artist_id ON track_artists(artist_id);

                     INSERT INTO track_artists (track_id, artist_id, position)
                     SELECT id, artist_id, 0
                     FROM tracks
                     WHERE artist_id IS NOT NULL;

                     INSERT INTO schema_migrations (version) VALUES (6);",
                )
                .context("Failed to create multi-artist track credits")?;
            rebuild_track_search_index_with_credits(&transaction)
                .context("Failed to rebuild track search with multiple artist credits")?;
            transaction
                .pragma_update(None, "user_version", 6_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the multi-artist credit migration")?;
        }

        if current_version < 7 {
            let transaction = connection
                .transaction()
                .context("Failed to start the directory metadata migration")?;
            transaction
                .execute_batch(
                    "CREATE TABLE library_directories (
                        path TEXT PRIMARY KEY,
                        modified_at_unix_ns INTEGER NOT NULL
                    );

                    INSERT INTO schema_migrations (version) VALUES (7);",
                )
                .context("Failed to create the directory metadata table")?;
            transaction
                .pragma_update(None, "user_version", 7_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the directory metadata migration")?;
        }

        if current_version < 8 {
            let transaction = connection
                .transaction()
                .context("Failed to start the collection search index migration")?;
            transaction
                .execute_batch(
                    "CREATE VIRTUAL TABLE collection_fts USING fts5(
                        entity_type UNINDEXED,
                        entity_id UNINDEXED,
                        name,
                        detail
                    );

                    INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                    SELECT 'artist', CAST(id AS TEXT), name, '' FROM artists;

                    INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                    SELECT 'album', CAST(al.id AS TEXT), al.title, COALESCE(a.name, '')
                    FROM albums al LEFT JOIN artists a ON a.id = al.artist_id;

                    INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                    SELECT 'genre', CAST(id AS TEXT), name, '' FROM genres;

                    INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                    SELECT 'playlist', CAST(id AS TEXT), name, ''
                    FROM playlists WHERE name <> 'Favorites' COLLATE NEYVA_NOCASE;

                    CREATE TRIGGER artists_collection_fts_after_insert AFTER INSERT ON artists
                    BEGIN
                        INSERT INTO collection_fts VALUES ('artist', CAST(new.id AS TEXT), new.name, '');
                    END;

                    CREATE TRIGGER artists_collection_fts_after_update AFTER UPDATE OF name ON artists
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'artist' AND entity_id = CAST(old.id AS TEXT);
                        INSERT INTO collection_fts VALUES ('artist', CAST(new.id AS TEXT), new.name, '');
                        DELETE FROM collection_fts
                        WHERE entity_type = 'album'
                          AND entity_id IN (SELECT CAST(id AS TEXT) FROM albums WHERE artist_id = new.id);
                        INSERT INTO collection_fts
                        SELECT 'album', al.id, al.title, new.name
                        FROM albums al WHERE al.artist_id = new.id;
                    END;

                    CREATE TRIGGER artists_collection_fts_after_delete AFTER DELETE ON artists
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'artist' AND entity_id = CAST(old.id AS TEXT);
                    END;

                    CREATE TRIGGER albums_collection_fts_after_insert AFTER INSERT ON albums
                    BEGIN
                        INSERT INTO collection_fts
                        SELECT 'album', CAST(new.id AS TEXT), new.title, a.name FROM artists a
                        WHERE a.id = new.artist_id;
                        INSERT INTO collection_fts
                        SELECT 'album', CAST(new.id AS TEXT), new.title, ''
                        WHERE new.artist_id IS NULL;
                    END;

                    CREATE TRIGGER albums_collection_fts_after_update
                    AFTER UPDATE OF title, artist_id ON albums
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'album' AND entity_id = CAST(old.id AS TEXT);
                        INSERT INTO collection_fts
                        SELECT 'album', CAST(new.id AS TEXT), new.title, a.name FROM artists a
                        WHERE a.id = new.artist_id;
                        INSERT INTO collection_fts
                        SELECT 'album', CAST(new.id AS TEXT), new.title, ''
                        WHERE new.artist_id IS NULL;
                    END;

                    CREATE TRIGGER albums_collection_fts_after_delete AFTER DELETE ON albums
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'album' AND entity_id = CAST(old.id AS TEXT);
                    END;

                    CREATE TRIGGER genres_collection_fts_after_insert AFTER INSERT ON genres
                    BEGIN
                        INSERT INTO collection_fts VALUES ('genre', CAST(new.id AS TEXT), new.name, '');
                    END;

                    CREATE TRIGGER genres_collection_fts_after_update AFTER UPDATE OF name ON genres
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'genre' AND entity_id = CAST(old.id AS TEXT);
                        INSERT INTO collection_fts VALUES ('genre', CAST(new.id AS TEXT), new.name, '');
                    END;

                    CREATE TRIGGER genres_collection_fts_after_delete AFTER DELETE ON genres
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'genre' AND entity_id = CAST(old.id AS TEXT);
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_insert
                    AFTER INSERT ON playlists WHEN new.name <> 'Favorites' COLLATE NEYVA_NOCASE
                    BEGIN
                        INSERT INTO collection_fts VALUES ('playlist', CAST(new.id AS TEXT), new.name, '');
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_update AFTER UPDATE OF name ON playlists
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'playlist' AND entity_id = CAST(old.id AS TEXT);
                        INSERT INTO collection_fts
                        SELECT 'playlist', CAST(new.id AS TEXT), new.name, ''
                        WHERE new.name <> 'Favorites' COLLATE NEYVA_NOCASE;
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_delete AFTER DELETE ON playlists
                    BEGIN
                        DELETE FROM collection_fts WHERE entity_type = 'playlist' AND entity_id = CAST(old.id AS TEXT);
                    END;

                    INSERT INTO schema_migrations (version) VALUES (8);",
                )
                .context("Failed to create the collection search index")?;
            transaction
                .pragma_update(None, "user_version", 8_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the collection search index migration")?;
        }

        if current_version < 9 {
            let transaction = connection
                .transaction()
                .context("Failed to start the album artist index migration")?;
            transaction
                .execute_batch(
                    "CREATE INDEX idx_albums_artist_id ON albums(artist_id);

                    INSERT INTO schema_migrations (version) VALUES (9);",
                )
                .context("Failed to create the album artist index")?;
            transaction
                .pragma_update(None, "user_version", 9_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the album artist index migration")?;
        }

        if current_version < 10 {
            let transaction = connection
                .transaction()
                .context("Failed to start the track search index rowid migration")?;
            transaction
                .execute_batch(
                    "DROP TRIGGER IF EXISTS tracks_fts_after_insert;
                     DROP TRIGGER IF EXISTS tracks_fts_after_update;
                     DROP TRIGGER IF EXISTS tracks_fts_after_delete;
                     DROP TRIGGER IF EXISTS track_genres_fts_after_insert;
                     DROP TRIGGER IF EXISTS track_genres_fts_after_delete;

                     CREATE TRIGGER tracks_fts_after_insert
                     AFTER INSERT ON tracks
                     BEGIN
                         INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                         SELECT new.id, new.id, new.title,
                             TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                             COALESCE(al.title, ''),
                             COALESCE((SELECT group_concat(g.name, ' ')
                                       FROM track_genres tg
                                       JOIN genres g ON g.id = tg.genre_id
                                       WHERE tg.track_id = new.id), '')
                         FROM (SELECT 1) seed
                         LEFT JOIN artists a ON a.id = new.artist_id
                         LEFT JOIN albums al ON al.id = new.album_id
                         LEFT JOIN artists aa ON aa.id = al.artist_id;
                     END;

                     CREATE TRIGGER tracks_fts_after_update
                     AFTER UPDATE OF title, artist_id, album_id ON tracks
                     BEGIN
                         DELETE FROM tracks_fts WHERE rowid = old.id;
                         INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                         SELECT new.id, new.id, new.title,
                             TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                             COALESCE(al.title, ''),
                             COALESCE((SELECT group_concat(g.name, ' ')
                                       FROM track_genres tg
                                       JOIN genres g ON g.id = tg.genre_id
                                       WHERE tg.track_id = new.id), '')
                         FROM (SELECT 1) seed
                         LEFT JOIN artists a ON a.id = new.artist_id
                         LEFT JOIN albums al ON al.id = new.album_id
                         LEFT JOIN artists aa ON aa.id = al.artist_id;
                     END;

                     CREATE TRIGGER tracks_fts_after_delete
                     AFTER DELETE ON tracks
                     BEGIN
                         DELETE FROM tracks_fts WHERE rowid = old.id;
                     END;

                     CREATE TRIGGER track_genres_fts_after_insert
                     AFTER INSERT ON track_genres
                     BEGIN
                         DELETE FROM tracks_fts WHERE rowid = new.track_id;
                         INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                         SELECT t.id, t.id, t.title,
                             TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                             COALESCE(al.title, ''),
                             COALESCE((SELECT group_concat(g.name, ' ')
                                       FROM track_genres tg
                                       JOIN genres g ON g.id = tg.genre_id
                                       WHERE tg.track_id = t.id), '')
                         FROM tracks t
                         LEFT JOIN artists a ON a.id = t.artist_id
                         LEFT JOIN albums al ON al.id = t.album_id
                         LEFT JOIN artists aa ON aa.id = al.artist_id
                         WHERE t.id = new.track_id;
                     END;

                     CREATE TRIGGER track_genres_fts_after_delete
                     AFTER DELETE ON track_genres
                     BEGIN
                         DELETE FROM tracks_fts WHERE rowid = old.track_id;
                         INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                         SELECT t.id, t.id, t.title,
                             TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                             COALESCE(al.title, ''),
                             COALESCE((SELECT group_concat(g.name, ' ')
                                       FROM track_genres tg
                                       JOIN genres g ON g.id = tg.genre_id
                                       WHERE tg.track_id = t.id), '')
                         FROM tracks t
                         LEFT JOIN artists a ON a.id = t.artist_id
                         LEFT JOIN albums al ON al.id = t.album_id
                         LEFT JOIN artists aa ON aa.id = al.artist_id
                         WHERE t.id = old.track_id;
                     END;

                     INSERT INTO schema_migrations (version) VALUES (10);",
                )
                .context("Failed to migrate track search index rowids")?;
            rebuild_track_search_index_with_credits(&transaction)
                .context("Failed to rebuild the track search index with stable rowids")?;
            transaction
                .pragma_update(None, "user_version", 10_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the track search index rowid migration")?;
        }

        if current_version < 11 {
            let transaction = connection
                .transaction()
                .context("Failed to start the track listing index migration")?;
            transaction
                .execute_batch(
                    "CREATE INDEX idx_tracks_title_file_path
                        ON tracks(title COLLATE NEYVA_NOCASE, file_path);

                     INSERT INTO schema_migrations (version) VALUES (11);",
                )
                .context("Failed to create the track title and path index")?;
            transaction
                .pragma_update(None, "user_version", 11_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the track listing index migration")?;
        }

        if current_version < 12 {
            let transaction = connection
                .transaction()
                .context("Failed to start the collection listing index migration")?;
            transaction
                .execute_batch(
                    "CREATE INDEX idx_artists_name
                        ON artists(name COLLATE NEYVA_NOCASE, id);
                     CREATE INDEX idx_albums_title
                        ON albums(title COLLATE NEYVA_NOCASE, id);
                     CREATE INDEX idx_genres_name
                        ON genres(name COLLATE NEYVA_NOCASE, id);

                     INSERT INTO schema_migrations (version) VALUES (12);",
                )
                .context("Failed to create the collection listing indexes")?;
            transaction
                .pragma_update(None, "user_version", 12_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the collection listing index migration")?;
        }

        if current_version < 13 {
            let transaction = connection
                .transaction()
                .context("Failed to start the playlist and track search index migration")?;
            transaction
                .execute_batch(
                    "CREATE INDEX idx_playlist_tracks_track_id
                        ON playlist_tracks(track_id);

                     DROP TRIGGER IF EXISTS tracks_fts_after_insert;
                     DROP TRIGGER IF EXISTS tracks_fts_after_update;
                     DROP TRIGGER IF EXISTS track_genres_fts_after_insert;
                     DROP TRIGGER IF EXISTS track_genres_fts_after_delete;

                     INSERT INTO schema_migrations (version) VALUES (13);",
                )
                .context("Failed to optimize playlist membership and track indexing")?;
            transaction
                .pragma_update(None, "user_version", 13_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the playlist and track search index migration")?;
        }

        if current_version < 14 {
            let transaction = connection
                .transaction()
                .context("Failed to start the Unicode sort and FTS prefix migration")?;
            transaction
                .execute_batch(
                    "DROP INDEX idx_tracks_title_file_path;
                     DROP INDEX idx_artists_name;
                     DROP INDEX idx_albums_title;
                     DROP INDEX idx_genres_name;

                     CREATE INDEX idx_tracks_title_file_path
                        ON tracks(title COLLATE NEYVA_NOCASE, file_path);
                     CREATE INDEX idx_artists_name
                        ON artists(name COLLATE NEYVA_NOCASE, id);
                     CREATE INDEX idx_albums_title
                        ON albums(title COLLATE NEYVA_NOCASE, id);
                     CREATE INDEX idx_genres_name
                        ON genres(name COLLATE NEYVA_NOCASE, id);

                     DROP TRIGGER tracks_fts_after_delete;
                     DROP TABLE tracks_fts;
                     CREATE VIRTUAL TABLE tracks_fts USING fts5(
                        track_id UNINDEXED, title, artist, album, genres,
                        prefix = '2 3'
                     );

                     DROP TABLE collection_fts;
                     CREATE VIRTUAL TABLE collection_fts USING fts5(
                        entity_type UNINDEXED, entity_id UNINDEXED, name, detail,
                        prefix = '2 3'
                     );",
                )
                .context("Failed to create Unicode sort indexes and prefix search indexes")?;

            rebuild_track_search_index_with_credits(&transaction)
                .context("Failed to rebuild track search with prefix indexes")?;
            transaction
                .execute_batch(
                    "CREATE TRIGGER tracks_fts_after_delete
                     AFTER DELETE ON tracks
                     BEGIN
                         DELETE FROM tracks_fts WHERE rowid = old.id;
                     END;

                     INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                     SELECT 'artist', CAST(id AS TEXT), name, '' FROM artists;

                     INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                     SELECT 'album', CAST(al.id AS TEXT), al.title, COALESCE(a.name, '')
                     FROM albums al LEFT JOIN artists a ON a.id = al.artist_id;

                     INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                     SELECT 'genre', CAST(id AS TEXT), name, '' FROM genres;

                     INSERT INTO collection_fts (entity_type, entity_id, name, detail)
                     SELECT 'playlist', CAST(id AS TEXT), name, ''
                     FROM playlists WHERE name <> 'Favorites' COLLATE NEYVA_NOCASE;

                     INSERT INTO schema_migrations (version) VALUES (14);",
                )
                .context("Failed to rebuild the collection search index")?;
            transaction
                .pragma_update(None, "user_version", 14_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the Unicode sort and FTS prefix migration")?;
        }

        if current_version < 15 {
            let transaction = connection
                .transaction()
                .context("Failed to start the album metadata refresh migration")?;
            transaction
                .execute_batch(
                    "UPDATE tracks SET metadata_version = 0;
                     DELETE FROM library_directories;

                     INSERT INTO schema_migrations (version) VALUES (15);",
                )
                .context("Failed to invalidate cached audio metadata and directory snapshots")?;
            transaction
                .pragma_update(None, "user_version", 15_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the album metadata refresh migration")?;
        }

        if current_version < 16 {
            let transaction = connection
                .transaction()
                .context("Failed to start the collection search rowid migration")?;
            transaction
                .execute_batch(
                    "CREATE TABLE collection_fts_entities (
                        rowid INTEGER PRIMARY KEY,
                        entity_type TEXT NOT NULL,
                        entity_id INTEGER NOT NULL,
                        UNIQUE (entity_type, entity_id)
                    );

                    INSERT INTO collection_fts_entities (entity_type, entity_id)
                    SELECT 'artist', id FROM artists
                    UNION ALL
                    SELECT 'album', id FROM albums
                    UNION ALL
                    SELECT 'genre', id FROM genres
                    UNION ALL
                    SELECT 'playlist', id FROM playlists
                    WHERE name <> 'Favorites' COLLATE NEYVA_NOCASE;

                    DELETE FROM collection_fts;
                    INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                    SELECT entity.rowid, 'artist', CAST(artist.id AS TEXT), artist.name, ''
                    FROM artists AS artist
                    JOIN collection_fts_entities AS entity
                      ON entity.entity_type = 'artist' AND entity.entity_id = artist.id
                    UNION ALL
                    SELECT entity.rowid, 'album', CAST(album.id AS TEXT), album.title, COALESCE(artist.name, '')
                    FROM albums AS album
                    JOIN collection_fts_entities AS entity
                      ON entity.entity_type = 'album' AND entity.entity_id = album.id
                    LEFT JOIN artists AS artist ON artist.id = album.artist_id
                    UNION ALL
                    SELECT entity.rowid, 'genre', CAST(genre.id AS TEXT), genre.name, ''
                    FROM genres AS genre
                    JOIN collection_fts_entities AS entity
                      ON entity.entity_type = 'genre' AND entity.entity_id = genre.id
                    UNION ALL
                    SELECT entity.rowid, 'playlist', CAST(playlist.id AS TEXT), playlist.name, ''
                    FROM playlists AS playlist
                    JOIN collection_fts_entities AS entity
                      ON entity.entity_type = 'playlist' AND entity.entity_id = playlist.id;

                    DROP TRIGGER artists_collection_fts_after_insert;
                    DROP TRIGGER artists_collection_fts_after_update;
                    DROP TRIGGER artists_collection_fts_after_delete;
                    DROP TRIGGER albums_collection_fts_after_insert;
                    DROP TRIGGER albums_collection_fts_after_update;
                    DROP TRIGGER albums_collection_fts_after_delete;
                    DROP TRIGGER genres_collection_fts_after_insert;
                    DROP TRIGGER genres_collection_fts_after_update;
                    DROP TRIGGER genres_collection_fts_after_delete;
                    DROP TRIGGER playlists_collection_fts_after_insert;
                    DROP TRIGGER playlists_collection_fts_after_update;
                    DROP TRIGGER playlists_collection_fts_after_delete;

                    CREATE TRIGGER artists_collection_fts_after_insert AFTER INSERT ON artists
                    BEGIN
                        INSERT INTO collection_fts_entities (entity_type, entity_id)
                        VALUES ('artist', new.id);
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'artist', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'artist' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER artists_collection_fts_after_update AFTER UPDATE OF name ON artists
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'artist' AND entity_id = old.id
                        );
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'artist', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'artist' AND entity.entity_id = new.id;
                        DELETE FROM collection_fts
                        WHERE rowid IN (
                            SELECT entity.rowid
                            FROM collection_fts_entities AS entity
                            JOIN albums AS album ON album.id = entity.entity_id
                            WHERE entity.entity_type = 'album' AND album.artist_id = new.id
                        );
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'album', CAST(album.id AS TEXT), album.title, new.name
                        FROM albums AS album
                        JOIN collection_fts_entities AS entity
                          ON entity.entity_type = 'album' AND entity.entity_id = album.id
                        WHERE album.artist_id = new.id;
                    END;

                    CREATE TRIGGER artists_collection_fts_after_delete AFTER DELETE ON artists
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'artist' AND entity_id = old.id
                        );
                        DELETE FROM collection_fts_entities
                        WHERE entity_type = 'artist' AND entity_id = old.id;
                    END;

                    CREATE TRIGGER albums_collection_fts_after_insert AFTER INSERT ON albums
                    BEGIN
                        INSERT INTO collection_fts_entities (entity_type, entity_id)
                        VALUES ('album', new.id);
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'album', CAST(new.id AS TEXT), new.title, COALESCE(artist.name, '')
                        FROM collection_fts_entities AS entity
                        LEFT JOIN artists AS artist ON artist.id = new.artist_id
                        WHERE entity.entity_type = 'album' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER albums_collection_fts_after_update
                    AFTER UPDATE OF title, artist_id ON albums
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'album' AND entity_id = old.id
                        );
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'album', CAST(new.id AS TEXT), new.title, COALESCE(artist.name, '')
                        FROM collection_fts_entities AS entity
                        LEFT JOIN artists AS artist ON artist.id = new.artist_id
                        WHERE entity.entity_type = 'album' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER albums_collection_fts_after_delete AFTER DELETE ON albums
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'album' AND entity_id = old.id
                        );
                        DELETE FROM collection_fts_entities
                        WHERE entity_type = 'album' AND entity_id = old.id;
                    END;

                    CREATE TRIGGER genres_collection_fts_after_insert AFTER INSERT ON genres
                    BEGIN
                        INSERT INTO collection_fts_entities (entity_type, entity_id)
                        VALUES ('genre', new.id);
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'genre', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'genre' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER genres_collection_fts_after_update AFTER UPDATE OF name ON genres
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'genre' AND entity_id = old.id
                        );
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'genre', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'genre' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER genres_collection_fts_after_delete AFTER DELETE ON genres
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'genre' AND entity_id = old.id
                        );
                        DELETE FROM collection_fts_entities
                        WHERE entity_type = 'genre' AND entity_id = old.id;
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_insert
                    AFTER INSERT ON playlists WHEN new.name <> 'Favorites' COLLATE NEYVA_NOCASE
                    BEGIN
                        INSERT INTO collection_fts_entities (entity_type, entity_id)
                        VALUES ('playlist', new.id);
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'playlist', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'playlist' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_update AFTER UPDATE OF name ON playlists
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'playlist' AND entity_id = old.id
                        );
                        DELETE FROM collection_fts_entities
                        WHERE entity_type = 'playlist' AND entity_id = old.id;
                        INSERT INTO collection_fts_entities (entity_type, entity_id)
                        SELECT 'playlist', new.id
                        WHERE new.name <> 'Favorites' COLLATE NEYVA_NOCASE;
                        INSERT INTO collection_fts (rowid, entity_type, entity_id, name, detail)
                        SELECT entity.rowid, 'playlist', CAST(new.id AS TEXT), new.name, ''
                        FROM collection_fts_entities AS entity
                        WHERE entity.entity_type = 'playlist' AND entity.entity_id = new.id;
                    END;

                    CREATE TRIGGER playlists_collection_fts_after_delete AFTER DELETE ON playlists
                    BEGIN
                        DELETE FROM collection_fts
                        WHERE rowid = (
                            SELECT rowid FROM collection_fts_entities
                            WHERE entity_type = 'playlist' AND entity_id = old.id
                        );
                        DELETE FROM collection_fts_entities
                        WHERE entity_type = 'playlist' AND entity_id = old.id;
                    END;

                    INSERT INTO schema_migrations (version) VALUES (16);",
                )
                .context("Failed to rebuild collection search with rowid mappings")?;
            transaction
                .pragma_update(None, "user_version", 16_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the collection search rowid migration")?;
        }

        if current_version < 17 {
            let transaction = connection
                .transaction()
                .context("Failed to start the standalone library file migration")?;
            transaction
                .execute_batch(
                    "CREATE TABLE standalone_library_files (
                        file_path TEXT PRIMARY KEY NOT NULL
                            REFERENCES tracks(file_path) ON UPDATE CASCADE ON DELETE CASCADE,
                        device_id INTEGER NOT NULL CHECK (device_id >= 0)
                    );

                    CREATE INDEX idx_standalone_library_files_device_id
                    ON standalone_library_files(device_id);

                    INSERT INTO schema_migrations (version) VALUES (17);",
                )
                .context("Failed to create standalone library file tracking")?;
            transaction
                .pragma_update(None, "user_version", 17_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the standalone library file migration")?;
        }

        if current_version < 18 {
            let transaction = connection
                .transaction()
                .context("Failed to start the lossless filesystem path migration")?;
            migrate_path_storage(&transaction)
                .context("Failed to migrate filesystem paths to reversible database keys")?;
            transaction
                .execute(
                    "INSERT INTO schema_migrations (version) VALUES (?1)",
                    [18_i64],
                )
                .context("Failed to record the lossless filesystem path migration")?;
            transaction
                .pragma_update(None, "user_version", 18_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the lossless filesystem path migration")?;
        }

        if current_version < 19 {
            let transaction = connection
                .transaction()
                .context("Failed to start the Unicode artist identity migration")?;
            transaction
                .execute_batch("DROP INDEX idx_artists_normalized_name;")
                .context("Failed to prepare the Unicode artist identity index")?;
            merge_existing_collection_identities(&transaction)
                .context("Failed to merge Unicode-equivalent artist identities")?;
            transaction
                .execute_batch(
                    "CREATE UNIQUE INDEX idx_artists_normalized_name
                     ON artists(normalized_name);",
                )
                .context("Failed to index normalized Unicode artist identities")?;
            rebuild_track_search_index_with_credits(&transaction)
                .context("Failed to rebuild track search after Unicode artist merging")?;
            transaction
                .execute(
                    "INSERT INTO schema_migrations (version) VALUES (?1)",
                    [19_i64],
                )
                .context("Failed to record the Unicode artist identity migration")?;
            transaction
                .pragma_update(None, "user_version", 19_i64)
                .context("Failed to update the SQLite schema version")?;
            transaction
                .commit()
                .context("Failed to commit the Unicode artist identity migration")?;
        }

        Ok(())
    }

    pub(crate) fn begin_library_scan(&mut self) -> Result<LibraryScanTransaction<'_>> {
        self.connection
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS library_scan_seen (
                    file_path TEXT PRIMARY KEY
                );
                CREATE TEMP TABLE IF NOT EXISTS library_scan_seen_directories (
                    path TEXT PRIMARY KEY
                );
                DELETE FROM library_scan_seen;
                DELETE FROM library_scan_seen_directories;",
            )
            .context("Failed to prepare the music library scan state")?;
        Ok(LibraryScanTransaction {
            connection: &mut self.connection,
            pending_tracks: Vec::with_capacity(LIBRARY_SCAN_BATCH_SIZE),
            indexed_tracks: 0,
            seen_files: Vec::with_capacity(LIBRARY_SCAN_BATCH_SIZE),
            seen_directories: Vec::with_capacity(LIBRARY_SCAN_BATCH_SIZE),
        })
    }

    pub(crate) fn index_track(&mut self, track: &ScannedTrack) -> Result<i64> {
        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a track indexing transaction")?;
        let id = upsert_track(&transaction, track)?;
        let changed_track_ids = merge_compilation_albums(&transaction)?;
        refresh_track_search_index_entries_with_credits(&transaction, &changed_track_ids)?;
        transaction
            .commit()
            .context("Failed to commit the indexed track")?;
        self.maintain_after_write(1_usize.saturating_add(changed_track_ids.len()), 0);
        Ok(id)
    }

    pub(crate) fn is_path_excluded(&self, path: &Path) -> Result<bool> {
        let path = path_to_database_key(path);
        self.connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM library_exclusions WHERE file_path = ?1
                )",
                [path.as_str()],
                |row| row.get(0),
            )
            .context("Failed to check whether a library path is excluded")
    }

    pub(crate) fn file_metadata_snapshot_in_directory(
        &self,
        directory: &Path,
    ) -> Result<HashMap<String, TrackFileState>> {
        file_metadata_snapshot_in_directory(&self.connection, directory)
    }

    pub(crate) fn apply_library_delta(
        &mut self,
        added: &[ScannedTrack],
        removed: &[String],
    ) -> Result<usize> {
        self.apply_library_delta_internal(added, removed, true)
    }

    pub(crate) fn apply_library_batch(&mut self, added: &[ScannedTrack]) -> Result<()> {
        self.apply_library_delta_internal(added, &[], false)?;
        Ok(())
    }

    pub(crate) fn finalize_library_batch(&mut self) -> Result<()> {
        let transaction = self
            .connection
            .transaction()
            .context("Failed to start library batch finalization")?;
        let changed_track_ids = merge_compilation_albums(&transaction)?;
        refresh_track_search_index_entries_with_credits(&transaction, &changed_track_ids)?;
        let removed_collections = cleanup_orphan_collections(&transaction)?;
        transaction
            .commit()
            .context("Failed to finalize the incremental library batch")?;
        self.maintain_after_write(
            changed_track_ids.len(),
            removed_collections.0 + removed_collections.1 + removed_collections.2,
        );
        Ok(())
    }

    fn apply_library_delta_internal(
        &mut self,
        added: &[ScannedTrack],
        removed: &[String],
        finalize: bool,
    ) -> Result<usize> {
        if added.is_empty() && removed.is_empty() {
            return Ok(0);
        }

        let transaction = self
            .connection
            .transaction()
            .context("Failed to start an incremental library update")?;
        for track in added {
            upsert_track(&transaction, track)?;
        }

        let removed_keys = removed
            .iter()
            .map(|path| path_to_database_key(Path::new(path)))
            .collect::<Vec<_>>();
        let removed_count = if removed_keys.len() < BULK_LIBRARY_DELETE_THRESHOLD {
            let mut statement = transaction.prepare("DELETE FROM tracks WHERE file_path = ?1")?;
            let mut removed_count = 0;
            for path in &removed_keys {
                removed_count += statement.execute([path.as_str()])?;
            }
            removed_count
        } else {
            stage_library_delta_removed_tracks(&transaction, &removed_keys)?;
            prepare_staged_library_track_deletion(&transaction)?;
            let removed_count = delete_staged_library_tracks(&transaction)?;
            clear_staged_library_delta_removed_tracks(&transaction)?;
            removed_count
        };
        let mut changed_track_ids = Vec::new();
        let mut removed_collections = (0, 0, 0);
        if finalize {
            changed_track_ids = merge_compilation_albums(&transaction)?;
            refresh_track_search_index_entries_with_credits(&transaction, &changed_track_ids)?;
            removed_collections = cleanup_orphan_collections(&transaction)?;
        }

        transaction
            .commit()
            .context("Failed to commit the incremental library update")?;
        if finalize {
            self.maintain_after_write(
                added
                    .len()
                    .saturating_add(removed_count)
                    .saturating_add(changed_track_ids.len()),
                removed_collections.0 + removed_collections.1 + removed_collections.2,
            );
        } else {
            self.pending_track_changes = self.pending_track_changes.saturating_add(added.len());
        }
        Ok(removed_count)
    }

    pub(crate) fn exclude_path(&mut self, path: &Path) -> Result<bool> {
        Ok(self.exclude_paths(&[path.to_path_buf()])? > 0)
    }

    pub(crate) fn exclude_paths(&mut self, paths: &[PathBuf]) -> Result<usize> {
        if paths.is_empty() {
            return Ok(0);
        }

        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a library exclusion transaction")?;
        let mut exclude_statement = transaction
            .prepare("INSERT OR IGNORE INTO library_exclusions (file_path) VALUES (?1)")?;
        let mut remove_statement =
            transaction.prepare("DELETE FROM tracks WHERE file_path = ?1")?;
        let mut changed = 0_usize;
        let mut removed_tracks = 0_usize;

        for path in paths {
            let path_key = path_to_database_key(path);
            let excluded = exclude_statement.execute([path_key.as_str()])? > 0;
            let removed = remove_statement.execute([path_key.as_str()])?;
            removed_tracks += removed;
            if excluded || removed > 0 {
                changed += 1;
            }
        }

        drop(remove_statement);
        drop(exclude_statement);
        let removed_collections = cleanup_orphan_collections(&transaction)?;
        transaction
            .commit()
            .context("Failed to commit the library exclusion")?;
        self.maintain_after_write(
            removed_tracks,
            removed_collections.0 + removed_collections.1 + removed_collections.2,
        );
        Ok(changed)
    }

    pub(crate) fn include_path(&mut self, path: &Path) -> Result<bool> {
        Ok(self.include_paths(&[path.to_path_buf()])? > 0)
    }

    pub(crate) fn include_paths(&mut self, paths: &[PathBuf]) -> Result<usize> {
        if paths.is_empty() {
            return Ok(0);
        }

        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a library inclusion transaction")?;
        let mut exclusion_statement =
            transaction.prepare("DELETE FROM library_exclusions WHERE file_path = ?1")?;
        let mut directory_statement = transaction.prepare(
            "DELETE FROM library_directories
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        )?;
        let mut parent_statement =
            transaction.prepare("DELETE FROM library_directories WHERE path = ?1")?;
        let mut changed = 0_usize;

        for path in paths {
            let path_text = path_to_database_key(path);
            if exclusion_statement.execute([path_text.as_str()])? == 0 {
                continue;
            }

            changed += 1;
            let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if canonical_path.is_dir() {
                let directory = path_to_database_key(&canonical_path);
                let prefix = directory_prefix(&directory);
                let upper_bound = directory_upper_bound(&prefix)?;
                directory_statement.execute(params![directory, prefix, upper_bound])?;
            } else if let Some(parent) = canonical_path.parent() {
                let parent = path_to_database_key(parent);
                parent_statement.execute([parent.as_str()])?;
            }
        }

        drop(parent_statement);
        drop(directory_statement);
        drop(exclusion_statement);
        transaction
            .commit()
            .context("Failed to commit the included library paths")?;
        Ok(changed)
    }

    pub(crate) fn remove_path(&mut self, path: &Path, directory: bool) -> Result<usize> {
        if directory {
            self.remove_path_except(path, &[])
        } else {
            let transaction = self
                .connection
                .transaction()
                .context("Failed to start a library removal transaction")?;
            let path_key = path_to_database_key(path);
            let removed = transaction.execute(
                "DELETE FROM tracks WHERE file_path = ?1",
                [path_key.as_str()],
            )?;
            let removed_collections = cleanup_orphan_collections(&transaction)?;
            transaction
                .commit()
                .context("Failed to commit the library removal")?;
            self.maintain_after_write(
                removed,
                removed_collections.0 + removed_collections.1 + removed_collections.2,
            );
            Ok(removed)
        }
    }

    pub(crate) fn remove_path_except(
        &mut self,
        path: &Path,
        excluded_roots: &[PathBuf],
    ) -> Result<usize> {
        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a library removal transaction")?;
        let path = path_to_database_key(path);
        let prefix = directory_prefix(&path);
        let root_upper_bound = directory_upper_bound(&prefix)?;
        let mut query = String::from(
            "DELETE FROM tracks
             WHERE (file_path = ?1 OR (file_path >= ?2 AND file_path < ?3))
               AND NOT EXISTS (
                   SELECT 1 FROM standalone_library_files
                   WHERE standalone_library_files.file_path = tracks.file_path
               )",
        );
        let mut values = vec![path.clone(), prefix.clone(), root_upper_bound];

        let mut directory_query = String::from(
            "DELETE FROM library_directories
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))",
        );
        let root_directory_upper_bound = directory_upper_bound(&prefix)?;
        let mut directory_values = vec![path, prefix, root_directory_upper_bound];

        for excluded_root in excluded_roots {
            let excluded_path = path_to_database_key(excluded_root);
            let excluded_prefix = directory_prefix(&excluded_path);
            let path_parameter = values.len() + 1;
            let prefix_parameter = path_parameter + 1;
            let upper_bound_parameter = path_parameter + 2;
            write!(
                query,
                " AND NOT (file_path = ?{path_parameter}
                          OR (file_path >= ?{prefix_parameter}
                              AND file_path < ?{upper_bound_parameter}))"
            )
            .expect("writing SQL into a String cannot fail");
            values.push(excluded_path.clone());
            values.push(excluded_prefix.clone());
            values.push(directory_upper_bound(&excluded_prefix)?);

            let directory_path_parameter = directory_values.len() + 1;
            let directory_prefix_parameter = directory_path_parameter + 1;
            let directory_upper_bound_parameter = directory_path_parameter + 2;
            write!(
                directory_query,
                " AND NOT (path = ?{directory_path_parameter}
                          OR (path >= ?{directory_prefix_parameter}
                              AND path < ?{directory_upper_bound_parameter}))"
            )
            .expect("writing SQL into a String cannot fail");
            directory_values.push(excluded_path);
            directory_values.push(excluded_prefix.clone());
            directory_values.push(directory_upper_bound(&excluded_prefix)?);
        }

        let removed = transaction.execute(&query, params_from_iter(values.iter()))?;
        transaction.execute(&directory_query, params_from_iter(directory_values.iter()))?;
        let removed_collections = cleanup_orphan_collections(&transaction)?;
        transaction
            .commit()
            .context("Failed to commit the library removal")?;
        self.maintain_after_write(
            removed,
            removed_collections.0 + removed_collections.1 + removed_collections.2,
        );
        Ok(removed)
    }

    pub(crate) fn clear_library(&mut self) -> Result<usize> {
        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a library clear transaction")?;
        let removed: i64 =
            transaction.query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get(0))?;
        let removed_collections: i64 = transaction.query_row(
            "SELECT
                (SELECT COUNT(*) FROM albums)
                + (SELECT COUNT(*) FROM artists)
                + (SELECT COUNT(*) FROM genres)",
            [],
            |row| row.get(0),
        )?;
        transaction
            .execute_batch(
                "DELETE FROM tracks;
                 DELETE FROM albums;
                 DELETE FROM artists;
                 DELETE FROM genres;
                 DELETE FROM library_exclusions;
                 DELETE FROM library_directories;",
            )
            .context("Failed to clear indexed music metadata")?;
        transaction
            .commit()
            .context("Failed to commit the library clear")?;
        let removed = usize::try_from(removed).context("Track count does not fit in usize")?;
        self.maintain_after_write(
            removed,
            usize::try_from(removed_collections).unwrap_or(usize::MAX),
        );
        Ok(removed)
    }

    pub fn library_counts(&self) -> Result<(i64, i64, i64, i64)> {
        let tracks = count_rows(&self.connection, "tracks")?;
        let artists = count_rows(&self.connection, "artists")?;
        let albums = count_rows(&self.connection, "albums")?;
        let genres = count_rows(&self.connection, "genres")?;
        Ok((tracks, artists, albums, genres))
    }

    pub fn search_tracks(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LibraryTrack>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        if query.trim().is_empty() {
            return self
                .connection
                .prepare(&format!(
                    "{TRACK_SELECT} ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path LIMIT ?1 OFFSET ?2"
                ))?
                .query_map(params![limit, offset], map_library_track)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("Failed to list library tracks");
        }

        let match_query = prefix_match_query(query);
        self.connection
            .prepare(&format!(
                "{TRACK_SELECT}
                 JOIN tracks_fts ON tracks_fts.rowid = t.id
                 WHERE tracks_fts MATCH ?1
                 ORDER BY tracks_fts.rank
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![match_query, limit, offset], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to search the music library")
    }

    pub(crate) fn tracks_page(
        &self,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        let limit = limit.clamp(1, 500);
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Library { .. }) => format!(
                "{TRACK_SELECT}
                 WHERE (t.title COLLATE NEYVA_NOCASE, t.file_path)
                    > (?1 COLLATE NEYVA_NOCASE, ?2)
                 ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?3"
            ),
            None => format!(
                "{TRACK_SELECT}
                 ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?1"
            ),
            Some(_) => bail!("Track page cursor does not match the library listing"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Library { title, file_path }) => statement
                .query_map(params![title, file_path, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Library {
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map([(limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Library {
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub(crate) fn search_tracks_page(
        &self,
        query: &str,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        if query.trim().is_empty() {
            return self.tracks_page(limit, after);
        }

        let limit = limit.clamp(1, 500);
        let match_query = prefix_match_query(query);
        let select = TRACK_SELECT.replacen("FROM tracks t", ", matches.rank FROM tracks t", 1);
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Search { .. }) => format!(
                "WITH matches AS MATERIALIZED (
                    SELECT rowid AS id, bm25(tracks_fts) AS rank
                    FROM tracks_fts
                    WHERE tracks_fts MATCH ?1
                 )
                 {select}
                 JOIN matches ON matches.id = t.id
                 WHERE (matches.rank, t.title COLLATE NEYVA_NOCASE, t.file_path)
                    > (?2, ?3 COLLATE NEYVA_NOCASE, ?4)
                 ORDER BY matches.rank, t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?5"
            ),
            None => format!(
                "WITH matches AS MATERIALIZED (
                    SELECT rowid AS id, bm25(tracks_fts) AS rank
                    FROM tracks_fts
                    WHERE tracks_fts MATCH ?1
                 )
                 {select}
                 JOIN matches ON matches.id = t.id
                 ORDER BY matches.rank, t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2"
            ),
            Some(_) => bail!("Track page cursor does not match the search query"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Search {
                rank,
                title,
                file_path,
            }) => statement
                .query_map(
                    params![match_query, rank, title, file_path, (limit + 1) as i64],
                    |row| {
                        Ok((
                            map_library_track(row)?,
                            TrackPageCursor::Search {
                                rank: row.get(15)?,
                                title: row.get(2)?,
                                file_path: row.get(1)?,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map(params![match_query, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Search {
                            rank: row.get(15)?,
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub fn search_library(&self, query: &str, limit: usize) -> Result<LibrarySearchResults> {
        if query.trim().is_empty() {
            return Ok(LibrarySearchResults::default());
        }
        let limit = limit.clamp(1, 100);
        let match_query = prefix_match_query(query);
        Ok(LibrarySearchResults {
            tracks: self.search_tracks(query, limit, 0)?,
            ..self.search_collections_indexed(&match_query, limit)?
        })
    }

    fn search_collections_indexed(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<LibrarySearchResults> {
        let mut statement = self.connection.prepare(
            "WITH matches AS MATERIALIZED (
                SELECT entity_type, CAST(entity_id AS INTEGER) AS id, rank
                FROM collection_fts
                WHERE collection_fts MATCH ?1
             ),
             valid_matches AS MATERIALIZED (
                SELECT m.entity_type, m.id, m.rank
                FROM matches m
                WHERE (
                    m.entity_type = 'artist'
                    AND EXISTS (
                        SELECT 1
                        FROM artists a
                        WHERE a.id = m.id
                          AND (
                              EXISTS (SELECT 1 FROM tracks WHERE artist_id = a.id)
                              OR EXISTS (SELECT 1 FROM track_artists WHERE artist_id = a.id)
                              OR EXISTS (
                                  SELECT 1
                                  FROM albums al
                                  JOIN tracks t ON t.album_id = al.id
                                  WHERE al.artist_id = a.id
                              )
                          )
                    )
                ) OR (
                    m.entity_type = 'album'
                    AND EXISTS (
                        SELECT 1
                        FROM albums al
                        WHERE al.id = m.id
                          AND EXISTS (SELECT 1 FROM tracks WHERE album_id = al.id)
                    )
                ) OR (
                    m.entity_type = 'genre'
                    AND EXISTS (
                        SELECT 1
                        FROM genres g
                        WHERE g.id = m.id
                          AND EXISTS (SELECT 1 FROM track_genres WHERE genre_id = g.id)
                    )
                ) OR (
                    m.entity_type = 'playlist'
                    AND EXISTS (
                        SELECT 1
                        FROM playlists p
                        WHERE p.id = m.id
                          AND p.name <> 'Favorites' COLLATE NEYVA_NOCASE
                    )
                )
             ),
             ranked_matches AS MATERIALIZED (
                SELECT
                    entity_type,
                    id,
                    rank,
                    ROW_NUMBER() OVER (
                        PARTITION BY entity_type
                        ORDER BY rank, id
                    ) AS position
                FROM valid_matches
             ),
             entity_results AS (
                SELECT
                    'artist' AS entity_type,
                    a.id,
                    a.name,
                    NULL AS artist,
                    (
                        SELECT COUNT(*)
                        FROM (
                            SELECT id AS track_id FROM tracks WHERE artist_id = a.id
                            UNION
                            SELECT track_id FROM track_artists WHERE artist_id = a.id
                            UNION
                            SELECT t.id
                            FROM tracks t
                            JOIN albums al ON al.id = t.album_id
                            WHERE al.artist_id = a.id
                        )
                    ) AS track_count,
                    NULL AS first_track_path,
                    matches.rank AS search_rank
                FROM ranked_matches matches
                JOIN artists a ON a.id = matches.id
                WHERE matches.entity_type = 'artist'
                  AND matches.position <= ?2

                UNION ALL

                SELECT
                    'album',
                    al.id,
                    al.title,
                    COALESCE(
                        album_artist.name,
                        (
                            SELECT fallback_artist.name
                            FROM tracks first_track
                            LEFT JOIN artists fallback_artist
                                ON fallback_artist.id = first_track.artist_id
                            WHERE first_track.album_id = al.id
                            ORDER BY
                                first_track.disc_number,
                                first_track.track_number,
                                first_track.title COLLATE NEYVA_NOCASE
                            LIMIT 1
                        ),
                        'Various artists'
                    ),
                    (SELECT COUNT(*) FROM tracks WHERE album_id = al.id),
                    COALESCE(
                        (
                            SELECT first_track.file_path
                            FROM tracks first_track
                            WHERE first_track.album_id = al.id
                            ORDER BY
                                first_track.disc_number,
                                first_track.track_number,
                                first_track.title COLLATE NEYVA_NOCASE
                            LIMIT 1
                        ),
                        ''
                    ),
                    matches.rank
                FROM ranked_matches matches
                JOIN albums al ON al.id = matches.id
                LEFT JOIN artists album_artist ON album_artist.id = al.artist_id
                WHERE matches.entity_type = 'album'
                  AND matches.position <= ?2

                UNION ALL

                SELECT
                    'genre',
                    g.id,
                    g.name,
                    NULL,
                    (SELECT COUNT(*) FROM track_genres WHERE genre_id = g.id),
                    NULL,
                    matches.rank
                FROM ranked_matches matches
                JOIN genres g ON g.id = matches.id
                WHERE matches.entity_type = 'genre'
                  AND matches.position <= ?2

                UNION ALL

                SELECT
                    'playlist',
                    p.id,
                    p.name,
                    NULL,
                    (SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = p.id),
                    NULL,
                    matches.rank
                FROM ranked_matches matches
                JOIN playlists p ON p.id = matches.id
                WHERE matches.entity_type = 'playlist'
                  AND matches.position <= ?2
             )
             SELECT
                entity_type,
                id,
                name,
                artist,
                track_count,
                first_track_path,
                search_rank
             FROM entity_results
             ORDER BY entity_type, search_rank, name COLLATE NEYVA_NOCASE",
        )?;
        let rows = statement
            .query_map(params![query, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, f64>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut results = LibrarySearchResults::default();
        for (entity_type, id, name, artist, track_count, first_track_path, _) in rows {
            match entity_type.as_str() {
                "artist" => results.artists.push(LibraryEntity {
                    id,
                    name,
                    track_count,
                }),
                "album" => results.albums.push(LibraryAlbum {
                    id,
                    name,
                    artist: artist.unwrap_or_else(|| "Various artists".to_owned()),
                    track_count,
                    first_track_path: first_track_path.unwrap_or_default(),
                }),
                "genre" => results.genres.push(LibraryEntity {
                    id,
                    name,
                    track_count,
                }),
                "playlist" => results.playlists.push(PlaylistSummary {
                    id,
                    name,
                    track_count,
                }),
                _ => {}
            }
        }

        Ok(results)
    }

    pub fn list_artists(&self) -> Result<Vec<LibraryEntity>> {
        self.list_artists_page(usize::MAX, None)
    }

    pub fn list_artists_page(
        &self,
        limit: usize,
        after: Option<(&str, i64)>,
    ) -> Result<Vec<LibraryEntity>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX).max(1);
        let cursor_filter = if after.is_some() {
            "AND a.name COLLATE NEYVA_NOCASE >= (?1 COLLATE NEYVA_NOCASE)
               AND (a.name COLLATE NEYVA_NOCASE > (?1 COLLATE NEYVA_NOCASE)
               OR (a.name COLLATE NEYVA_NOCASE = (?1 COLLATE NEYVA_NOCASE) AND a.id > ?2))"
        } else {
            ""
        };
        let limit_parameter = if after.is_some() { "?3" } else { "?1" };
        let query = format!(
            "WITH artist_page AS MATERIALIZED (
                SELECT a.id, a.name
                FROM artists AS a INDEXED BY idx_artists_name
                WHERE (
                    EXISTS (SELECT 1 FROM tracks t WHERE t.artist_id = a.id)
                    OR EXISTS (
                        SELECT 1 FROM track_artists ta
                        WHERE ta.artist_id = a.id
                    )
                    OR EXISTS (
                        SELECT 1
                        FROM albums al
                        JOIN tracks t ON t.album_id = al.id
                        WHERE al.artist_id = a.id
                    )
                )
                {cursor_filter}
                ORDER BY a.name COLLATE NEYVA_NOCASE, a.id
                LIMIT {limit_parameter}
             )
             SELECT
                page.id,
                page.name,
                (
                    SELECT COUNT(*)
                    FROM (
                        SELECT t.id AS track_id
                        FROM tracks AS t
                        WHERE t.artist_id = page.id
                        UNION
                        SELECT ta.track_id
                        FROM track_artists AS ta
                        WHERE ta.artist_id = page.id
                        UNION
                        SELECT t.id AS track_id
                        FROM albums AS al
                        JOIN tracks AS t ON t.album_id = al.id
                        WHERE al.artist_id = page.id
                    )
                )
             FROM artist_page AS page
             ORDER BY page.name COLLATE NEYVA_NOCASE, page.id"
        );
        match after {
            Some((name, id)) => {
                list_entities_with_params(&self.connection, &query, params![name, id, limit])
            }
            None => list_entities_with_params(&self.connection, &query, [limit]),
        }
    }

    pub fn list_albums_with_artwork(&self) -> Result<Vec<LibraryAlbum>> {
        self.list_albums_with_artwork_page(usize::MAX, None)
    }

    pub fn list_albums_with_artwork_page(
        &self,
        limit: usize,
        after: Option<(&str, i64)>,
    ) -> Result<Vec<LibraryAlbum>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX).max(1);
        let cursor_filter = if after.is_some() {
            "AND al.title COLLATE NEYVA_NOCASE >= (?1 COLLATE NEYVA_NOCASE)
               AND (al.title COLLATE NEYVA_NOCASE > (?1 COLLATE NEYVA_NOCASE)
               OR (al.title COLLATE NEYVA_NOCASE = (?1 COLLATE NEYVA_NOCASE) AND al.id > ?2))"
        } else {
            ""
        };
        let limit_parameter = if after.is_some() { "?3" } else { "?1" };
        let query = format!(
            "WITH album_page AS MATERIALIZED (
                SELECT al.id, al.title, al.artist_id
                FROM albums AS al INDEXED BY idx_albums_title
                WHERE EXISTS (
                    SELECT 1
                    FROM tracks AS t
                    WHERE t.album_id = al.id
                )
                {cursor_filter}
                ORDER BY al.title COLLATE NEYVA_NOCASE, al.id
                LIMIT {limit_parameter}
             ),
             ranked_tracks AS MATERIALIZED (
                SELECT
                    t.album_id,
                    t.file_path,
                    t.artist_id,
                    COUNT(*) OVER (PARTITION BY t.album_id) AS track_count,
                    ROW_NUMBER() OVER (
                        PARTITION BY t.album_id
                        ORDER BY
                            t.disc_number,
                            t.track_number,
                            t.title COLLATE NEYVA_NOCASE,
                            t.file_path
                    ) AS track_position
                FROM album_page AS page
                CROSS JOIN tracks AS t INDEXED BY idx_tracks_album_id
                WHERE t.album_id = page.id
             )
             SELECT
                page.id,
                page.title,
                COALESCE(album_artist.name, first_artist.name, 'Various artists'),
                first_track.track_count,
                first_track.file_path
             FROM album_page AS page
             JOIN ranked_tracks AS first_track
                ON first_track.album_id = page.id
               AND first_track.track_position = 1
             LEFT JOIN artists AS album_artist ON album_artist.id = page.artist_id
             LEFT JOIN artists AS first_artist ON first_artist.id = first_track.artist_id
             ORDER BY page.title COLLATE NEYVA_NOCASE, page.id"
        );
        let mut statement = self.connection.prepare(&query)?;
        let map_album = |row: &rusqlite::Row<'_>| {
            Ok(LibraryAlbum {
                id: row.get(0)?,
                name: row.get(1)?,
                artist: row.get(2)?,
                track_count: row.get(3)?,
                first_track_path: row.get(4)?,
            })
        };
        match after {
            Some((name, id)) => statement
                .query_map(params![name, id, limit], map_album)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("Failed to list a page of albums with their first track"),
            None => statement
                .query_map([limit], map_album)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("Failed to list a page of albums with their first track"),
        }
    }

    pub fn find_artist_for_now_playing(&self, names: &str) -> Result<Option<LibraryEntity>> {
        let mut statement = self.connection.prepare(
            "SELECT
                a.id,
                a.name,
                (
                    SELECT COUNT(DISTINCT attributed.track_id)
                    FROM (
                        SELECT t.id AS track_id
                        FROM tracks AS t
                        WHERE t.artist_id = a.id
                        UNION
                        SELECT ta.track_id
                        FROM track_artists AS ta
                        WHERE ta.artist_id = a.id
                        UNION
                        SELECT t.id AS track_id
                        FROM albums AS al
                        JOIN tracks AS t ON t.album_id = al.id
                        WHERE al.artist_id = a.id
                    ) AS attributed
                )
             FROM artists AS a INDEXED BY idx_artists_name
             WHERE a.name = ?1 COLLATE NEYVA_NOCASE
             ORDER BY a.name COLLATE NEYVA_NOCASE, a.id
             LIMIT 1",
        )?;
        for candidate in names.split(", ") {
            if let Some(entity) = statement
                .query_row([candidate], |row| {
                    Ok(LibraryEntity {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        track_count: row.get(2)?,
                    })
                })
                .optional()?
            {
                return Ok(Some(entity));
            }
        }
        Ok(None)
    }

    pub fn find_album_for_now_playing(
        &self,
        name: &str,
        artist: &str,
    ) -> Result<Option<LibraryAlbum>> {
        let mut statement = self.connection.prepare(
            "WITH title_matches AS MATERIALIZED (
                SELECT al.id, al.title, al.artist_id
                FROM albums AS al INDEXED BY idx_albums_title
                WHERE al.title = ?1 COLLATE NEYVA_NOCASE
             ),
             ranked_tracks AS MATERIALIZED (
                SELECT
                    page.id AS album_id,
                    t.artist_id,
                    t.file_path,
                    COUNT(*) OVER (PARTITION BY t.album_id) AS track_count,
                    ROW_NUMBER() OVER (
                        PARTITION BY t.album_id
                        ORDER BY
                            t.disc_number,
                            t.track_number,
                            t.title COLLATE NEYVA_NOCASE,
                            t.file_path
                    ) AS track_position
                FROM title_matches AS page
                CROSS JOIN tracks AS t INDEXED BY idx_tracks_album_id
                WHERE t.album_id = page.id
             )
             SELECT
                page.id,
                page.title,
                COALESCE(album_artist.name, first_artist.name, 'Various artists'),
                first_track.track_count,
                first_track.file_path
             FROM title_matches AS page
             JOIN ranked_tracks AS first_track
                ON first_track.album_id = page.id
               AND first_track.track_position = 1
             LEFT JOIN artists AS album_artist ON album_artist.id = page.artist_id
             LEFT JOIN artists AS first_artist ON first_artist.id = first_track.artist_id
             ORDER BY page.title COLLATE NEYVA_NOCASE, page.id",
        )?;
        let mut rows = statement.query([name])?;
        let mut title_match = None;
        let mut ambiguous_title = false;
        while let Some(row) = rows.next()? {
            let album = LibraryAlbum {
                id: row.get(0)?,
                name: row.get(1)?,
                artist: row.get(2)?,
                track_count: row.get(3)?,
                first_track_path: row.get(4)?,
            };
            if title_match.is_some() {
                ambiguous_title = true;
            } else {
                title_match = Some(album.clone());
            }
            if artist
                .split(", ")
                .any(|candidate| album.artist.eq_ignore_ascii_case(candidate))
            {
                return Ok(Some(album));
            }
        }
        Ok(if ambiguous_title { None } else { title_match })
    }

    pub fn album_artwork_paths(&self, album_id: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT file_path
             FROM tracks
             WHERE album_id = ?1
             ORDER BY disc_number, track_number, title COLLATE NEYVA_NOCASE, file_path",
        )?;
        statement
            .query_map([album_id], |row| {
                row.get::<_, String>(0)
                    .map(|key| path_from_database_key(&key))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list artwork candidates for an album")
    }

    pub fn genre_artwork_paths(&self, genre_id: i64) -> Result<Vec<(i64, Vec<PathBuf>)>> {
        let mut statement = self.connection.prepare(
            "SELECT
                al.id,
                COALESCE(
                    al.artist_id,
                    (
                        SELECT first_track.artist_id
                        FROM tracks AS first_track
                        WHERE first_track.album_id = al.id
                          AND first_track.artist_id IS NOT NULL
                        ORDER BY first_track.disc_number, first_track.track_number, first_track.title COLLATE NEYVA_NOCASE
                        LIMIT 1
                    )
                )
             FROM albums AS al
             JOIN tracks AS t ON t.album_id = al.id
             JOIN track_genres AS tg ON tg.track_id = t.id
             WHERE tg.genre_id = ?1
             GROUP BY al.id
             ORDER BY COUNT(DISTINCT t.id) DESC, al.title COLLATE NEYVA_NOCASE, al.id",
        )?;
        let candidates = statement
            .query_map([genre_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, Option<i64>)>>>()?;
        self.album_artwork_sets(candidates)
    }

    pub fn playlist_artwork_paths(&self, playlist_id: i64) -> Result<Vec<(i64, Vec<PathBuf>)>> {
        let mut statement = self.connection.prepare(
            "SELECT
                al.id,
                COALESCE(
                    al.artist_id,
                    (
                        SELECT first_track.artist_id
                        FROM tracks AS first_track
                        WHERE first_track.album_id = al.id
                          AND first_track.artist_id IS NOT NULL
                        ORDER BY first_track.disc_number, first_track.track_number, first_track.title COLLATE NEYVA_NOCASE
                        LIMIT 1
                    )
                )
             FROM playlist_tracks AS pt
             JOIN tracks AS t ON t.id = pt.track_id
             JOIN albums AS al ON al.id = t.album_id
             WHERE pt.playlist_id = ?1
             GROUP BY al.id
             ORDER BY MIN(pt.position), al.title COLLATE NEYVA_NOCASE, al.id",
        )?;
        let candidates = statement
            .query_map([playlist_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, Option<i64>)>>>()?;
        self.album_artwork_sets(candidates)
    }

    fn album_artwork_sets(
        &self,
        candidates: Vec<(i64, Option<i64>)>,
    ) -> Result<Vec<(i64, Vec<PathBuf>)>> {
        select_diverse_album_ids(&candidates)
            .into_iter()
            .map(|album_id| Ok((album_id, self.album_artwork_paths(album_id)?)))
            .collect()
    }

    pub fn list_albums(&self) -> Result<Vec<LibraryEntity>> {
        self.list_albums_page(usize::MAX, None)
    }

    pub fn list_albums_page(
        &self,
        limit: usize,
        after: Option<(&str, i64)>,
    ) -> Result<Vec<LibraryEntity>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX).max(1);
        let cursor_filter = if after.is_some() {
            "AND al.title COLLATE NEYVA_NOCASE >= (?1 COLLATE NEYVA_NOCASE)
               AND (al.title COLLATE NEYVA_NOCASE > (?1 COLLATE NEYVA_NOCASE)
               OR (al.title COLLATE NEYVA_NOCASE = (?1 COLLATE NEYVA_NOCASE) AND al.id > ?2))"
        } else {
            ""
        };
        let limit_parameter = if after.is_some() { "?3" } else { "?1" };
        let query = format!(
            "WITH album_page AS MATERIALIZED (
                SELECT al.id, al.title
                FROM albums AS al INDEXED BY idx_albums_title
                WHERE EXISTS (
                    SELECT 1 FROM tracks AS t WHERE t.album_id = al.id
                )
                {cursor_filter}
                ORDER BY al.title COLLATE NEYVA_NOCASE, al.id
                LIMIT {limit_parameter}
             )
             SELECT
                page.id,
                page.title,
                (SELECT COUNT(*) FROM tracks AS t WHERE t.album_id = page.id)
             FROM album_page AS page
             ORDER BY page.title COLLATE NEYVA_NOCASE, page.id"
        );
        match after {
            Some((name, id)) => {
                list_entities_with_params(&self.connection, &query, params![name, id, limit])
            }
            None => list_entities_with_params(&self.connection, &query, [limit]),
        }
    }

    pub fn list_genres(&self) -> Result<Vec<LibraryEntity>> {
        self.list_genres_page(usize::MAX, None)
    }

    pub fn list_genres_page(
        &self,
        limit: usize,
        after: Option<(&str, i64)>,
    ) -> Result<Vec<LibraryEntity>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX).max(1);
        let cursor_filter = if after.is_some() {
            "AND g.name COLLATE NEYVA_NOCASE >= (?1 COLLATE NEYVA_NOCASE)
               AND (g.name COLLATE NEYVA_NOCASE > (?1 COLLATE NEYVA_NOCASE)
               OR (g.name COLLATE NEYVA_NOCASE = (?1 COLLATE NEYVA_NOCASE) AND g.id > ?2))"
        } else {
            ""
        };
        let limit_parameter = if after.is_some() { "?3" } else { "?1" };
        let query = format!(
            "WITH genre_page AS MATERIALIZED (
                SELECT g.id, g.name
                FROM genres AS g INDEXED BY idx_genres_name
                WHERE EXISTS (
                    SELECT 1
                    FROM track_genres AS tg
                    WHERE tg.genre_id = g.id
                )
                {cursor_filter}
                ORDER BY g.name COLLATE NEYVA_NOCASE, g.id
                LIMIT {limit_parameter}
             )
             SELECT
                page.id,
                page.name,
                (SELECT COUNT(*) FROM track_genres AS tg WHERE tg.genre_id = page.id)
             FROM genre_page AS page
             ORDER BY page.name COLLATE NEYVA_NOCASE, page.id"
        );
        match after {
            Some((name, id)) => {
                list_entities_with_params(&self.connection, &query, params![name, id, limit])
            }
            None => list_entities_with_params(&self.connection, &query, [limit]),
        }
    }

    pub fn tracks_by_artist(
        &self,
        artist_id: i64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LibraryTrack>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        self.connection
            .prepare(&format!(
                "WITH artist_track_ids AS (
                    SELECT id FROM tracks WHERE artist_id = ?1
                    UNION
                    SELECT track_id FROM track_artists WHERE artist_id = ?1
                    UNION
                    SELECT t.id
                    FROM albums al
                    JOIN tracks t ON t.album_id = al.id
                    WHERE al.artist_id = ?1
                 )
                 {TRACK_SELECT}
                 JOIN artist_track_ids ati ON ati.id = t.id
                 ORDER BY t.album_id, t.disc_number, t.track_number, t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![artist_id, limit, offset], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list tracks by artist")
    }

    pub fn tracks_by_album(
        &self,
        album_id: i64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LibraryTrack>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        self.connection
            .prepare(&format!(
                "{TRACK_SELECT}
                 WHERE t.album_id = ?1
                 ORDER BY t.disc_number, t.track_number, t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![album_id, limit, offset], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list tracks by album")
    }

    pub fn tracks_by_genre(
        &self,
        genre_id: i64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LibraryTrack>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        self.connection
            .prepare(&format!(
                "{TRACK_SELECT}
                 JOIN track_genres filter_genre ON filter_genre.track_id = t.id
                 WHERE filter_genre.genre_id = ?1
                 ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![genre_id, limit, offset], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list tracks by genre")
    }

    pub(crate) fn tracks_by_artist_page(
        &self,
        artist_id: i64,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        let limit = limit.clamp(1, 500);
        let select = TRACK_SELECT.replacen(
            "FROM tracks t",
            ", COALESCE(t.album_id, -1), COALESCE(t.disc_number, -1),
             COALESCE(t.track_number, -1) FROM tracks t",
            1,
        );
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Artist { .. }) => format!(
                "WITH artist_track_ids AS (
                    SELECT id FROM tracks WHERE artist_id = ?1
                    UNION
                    SELECT track_id FROM track_artists WHERE artist_id = ?1
                    UNION
                    SELECT t.id
                    FROM albums al
                    JOIN tracks t ON t.album_id = al.id
                    WHERE al.artist_id = ?1
                 )
                 {select}
                 JOIN artist_track_ids ati ON ati.id = t.id
                 WHERE (
                    COALESCE(t.album_id, -1),
                    COALESCE(t.disc_number, -1),
                    COALESCE(t.track_number, -1),
                    t.title COLLATE NEYVA_NOCASE,
                    t.file_path
                 ) > (?2, ?3, ?4, ?5 COLLATE NEYVA_NOCASE, ?6)
                 ORDER BY COALESCE(t.album_id, -1),
                          COALESCE(t.disc_number, -1),
                          COALESCE(t.track_number, -1),
                          t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?7"
            ),
            None => format!(
                "WITH artist_track_ids AS (
                    SELECT id FROM tracks WHERE artist_id = ?1
                    UNION
                    SELECT track_id FROM track_artists WHERE artist_id = ?1
                    UNION
                    SELECT t.id
                    FROM albums al
                    JOIN tracks t ON t.album_id = al.id
                    WHERE al.artist_id = ?1
                 )
                 {select}
                 JOIN artist_track_ids ati ON ati.id = t.id
                 ORDER BY COALESCE(t.album_id, -1),
                          COALESCE(t.disc_number, -1),
                          COALESCE(t.track_number, -1),
                          t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2"
            ),
            Some(_) => bail!("Track page cursor does not match the artist listing"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Artist {
                album_id,
                disc_number,
                track_number,
                title,
                file_path,
            }) => statement
                .query_map(
                    params![
                        artist_id,
                        album_id,
                        disc_number,
                        track_number,
                        title,
                        file_path,
                        (limit + 1) as i64
                    ],
                    |row| {
                        Ok((
                            map_library_track(row)?,
                            TrackPageCursor::Artist {
                                album_id: row.get(15)?,
                                disc_number: row.get(16)?,
                                track_number: row.get(17)?,
                                title: row.get(2)?,
                                file_path: row.get(1)?,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map(params![artist_id, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Artist {
                            album_id: row.get(15)?,
                            disc_number: row.get(16)?,
                            track_number: row.get(17)?,
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub(crate) fn tracks_by_album_page(
        &self,
        album_id: i64,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        let limit = limit.clamp(1, 500);
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Album { .. }) => format!(
                "{TRACK_SELECT}
                 WHERE t.album_id = ?1
                   AND (
                        COALESCE(t.disc_number, -1),
                        COALESCE(t.track_number, -1),
                        t.title COLLATE NEYVA_NOCASE,
                        t.file_path
                   ) > (?2, ?3, ?4 COLLATE NEYVA_NOCASE, ?5)
                 ORDER BY COALESCE(t.disc_number, -1),
                          COALESCE(t.track_number, -1),
                          t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?6"
            ),
            None => format!(
                "{TRACK_SELECT}
                 WHERE t.album_id = ?1
                 ORDER BY COALESCE(t.disc_number, -1),
                          COALESCE(t.track_number, -1),
                          t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2"
            ),
            Some(_) => bail!("Track page cursor does not match the album listing"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Album {
                disc_number,
                track_number,
                title,
                file_path,
            }) => statement
                .query_map(
                    params![
                        album_id,
                        disc_number,
                        track_number,
                        title,
                        file_path,
                        (limit + 1) as i64
                    ],
                    |row| {
                        Ok((
                            map_library_track(row)?,
                            TrackPageCursor::Album {
                                disc_number: row.get::<_, Option<i64>>(9)?.unwrap_or(-1),
                                track_number: row.get::<_, Option<i64>>(10)?.unwrap_or(-1),
                                title: row.get(2)?,
                                file_path: row.get(1)?,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map(params![album_id, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Album {
                            disc_number: row.get::<_, Option<i64>>(9)?.unwrap_or(-1),
                            track_number: row.get::<_, Option<i64>>(10)?.unwrap_or(-1),
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub(crate) fn tracks_by_genre_page(
        &self,
        genre_id: i64,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        let limit = limit.clamp(1, 500);
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Genre { .. }) => format!(
                "{TRACK_SELECT}
                 JOIN track_genres filter_genre ON filter_genre.track_id = t.id
                 WHERE filter_genre.genre_id = ?1
                   AND (t.title COLLATE NEYVA_NOCASE, t.file_path)
                       > (?2 COLLATE NEYVA_NOCASE, ?3)
                 ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?4"
            ),
            None => format!(
                "{TRACK_SELECT}
                 JOIN track_genres filter_genre ON filter_genre.track_id = t.id
                 WHERE filter_genre.genre_id = ?1
                 ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2"
            ),
            Some(_) => bail!("Track page cursor does not match the genre listing"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Genre { title, file_path }) => statement
                .query_map(
                    params![genre_id, title, file_path, (limit + 1) as i64],
                    |row| {
                        Ok((
                            map_library_track(row)?,
                            TrackPageCursor::Genre {
                                title: row.get(2)?,
                                file_path: row.get(1)?,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map(params![genre_id, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Genre {
                            title: row.get(2)?,
                            file_path: row.get(1)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub fn track_paths_by_artist(&self, artist_id: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "WITH artist_track_ids AS (
                SELECT id FROM tracks WHERE artist_id = ?1
                UNION
                SELECT track_id FROM track_artists WHERE artist_id = ?1
                UNION
                SELECT t.id
                FROM albums al
                JOIN tracks t ON t.album_id = al.id
                WHERE al.artist_id = ?1
             )
             SELECT t.file_path
             FROM tracks t
             JOIN artist_track_ids ati ON ati.id = t.id
             ORDER BY t.album_id, t.disc_number, t.track_number, t.title COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([artist_id], |row| {
                row.get::<_, String>(0)
                    .map(|key| path_from_database_key(&key))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list track paths by artist")
    }

    pub fn track_paths_by_album(&self, album_id: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT file_path FROM tracks
             WHERE album_id = ?1
             ORDER BY disc_number, track_number, title COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([album_id], |row| {
                row.get::<_, String>(0)
                    .map(|key| path_from_database_key(&key))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list track paths by album")
    }

    pub fn track_paths_by_genre(&self, genre_id: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT t.file_path FROM tracks t
             JOIN track_genres filter_genre ON filter_genre.track_id = t.id
             WHERE filter_genre.genre_id = ?1
             ORDER BY t.title COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([genre_id], |row| {
                row.get::<_, String>(0)
                    .map(|key| path_from_database_key(&key))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list track paths by genre")
    }

    pub fn get_or_create_playlist(&mut self, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("Playlist name cannot be empty");
        }
        let existing = self
            .connection
            .query_row(
                "SELECT id FROM playlists WHERE name = ?1 COLLATE NEYVA_NOCASE ORDER BY id LIMIT 1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        match existing {
            Some(id) => Ok(id),
            None => self.create_playlist(name),
        }
    }

    pub fn track_id_for_path(&self, path: &Path) -> Result<Option<i64>> {
        let path = path_to_database_key(path);
        self.connection
            .query_row(
                "SELECT id FROM tracks WHERE file_path = ?1",
                [path.as_str()],
                |row| row.get(0),
            )
            .optional()
            .context("Failed to find a track by its file path")
    }

    pub(crate) fn track_metadata_by_path(&self, path: &Path) -> Result<Option<ScannedTrack>> {
        let path_key = path_to_database_key(path);
        let stored = self
            .connection
            .query_row(
                "SELECT
                    t.id,
                    t.title,
                    track_artist.name,
                    album_artist.name,
                    album.title,
                    album.release_year,
                    t.disc_number,
                    t.track_number,
                    t.duration_ms,
                    t.sample_rate,
                    t.channels,
                    t.codec,
                    t.bit_depth,
                    t.file_size_bytes,
                    t.modified_at_unix_ns,
                    t.metadata_version
                 FROM tracks AS t
                 LEFT JOIN artists AS track_artist ON track_artist.id = t.artist_id
                 LEFT JOIN albums AS album ON album.id = t.album_id
                 LEFT JOIN artists AS album_artist ON album_artist.id = album.artist_id
                 WHERE t.file_path = ?1",
                [path_key.as_str()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i32>>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, Option<i64>>(9)?,
                        row.get::<_, Option<i64>>(10)?,
                        row.get::<_, Option<String>>(11)?,
                        row.get::<_, Option<i64>>(12)?,
                        row.get::<_, Option<i64>>(13)?,
                        row.get::<_, Option<i64>>(14)?,
                        row.get::<_, i64>(15)?,
                    ))
                },
            )
            .optional()
            .context("Failed to load cached track metadata")?;
        let Some((
            track_id,
            title,
            artist,
            album_artist,
            album,
            release_year,
            disc_number,
            track_number,
            duration_ms,
            sample_rate,
            channels,
            codec,
            bit_depth,
            file_size_bytes,
            modified_at_unix_ns,
            metadata_version,
        )) = stored
        else {
            return Ok(None);
        };

        let file_metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).context("Failed to verify cached track metadata");
            }
        };
        let current_modified_at_unix_ns = file_metadata.modified().ok().and_then(|modified| {
            modified.duration_since(UNIX_EPOCH).map_or_else(
                |error| {
                    i64::try_from(error.duration().as_nanos())
                        .ok()
                        .map(|value| -value)
                },
                |duration| i64::try_from(duration.as_nanos()).ok(),
            )
        });
        let file_state = TrackFileState {
            file_size_bytes,
            modified_at_unix_ns,
            metadata_version,
        };
        if !file_state.is_unchanged(file_metadata.len(), current_modified_at_unix_ns) {
            return Ok(None);
        }

        let first_additional_position = if artist.is_some() { 1_i64 } else { 0_i64 };
        let mut artist_statement = self.connection.prepare_cached(
            "SELECT artist.name
             FROM track_artists AS credit
             JOIN artists AS artist ON artist.id = credit.artist_id
             WHERE credit.track_id = ?1 AND credit.position >= ?2
             ORDER BY credit.position",
        )?;
        let additional_artists = artist_statement
            .query_map(params![track_id, first_additional_position], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut genre_statement = self.connection.prepare_cached(
            "SELECT genre.name
             FROM track_genres AS credit
             JOIN genres AS genre ON genre.id = credit.genre_id
             WHERE credit.track_id = ?1
             ORDER BY genre.name COLLATE NEYVA_NOCASE",
        )?;
        let genres = genre_statement
            .query_map([track_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(Some(ScannedTrack {
            path: path.to_path_buf(),
            title,
            artist,
            additional_artists,
            album_artist,
            album,
            release_year,
            genres,
            disc_number: disc_number.and_then(|value| u32::try_from(value).ok()),
            track_number: track_number.and_then(|value| u32::try_from(value).ok()),
            duration_ms,
            sample_rate: sample_rate.and_then(|value| u32::try_from(value).ok()),
            channels: channels.and_then(|value| u32::try_from(value).ok()),
            codec,
            bit_depth: bit_depth.and_then(|value| u32::try_from(value).ok()),
            file_size_bytes: file_size_bytes
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or_default(),
            modified_at_unix_ns,
        }))
    }

    pub(crate) fn add_standalone_library_file(
        &mut self,
        path: &Path,
        device_id: u64,
    ) -> Result<()> {
        let device_id = i64::try_from(device_id)
            .context("Filesystem device identifier exceeds the database range")?;
        self.connection
            .execute(
                "INSERT INTO standalone_library_files (file_path, device_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(file_path) DO UPDATE SET device_id = excluded.device_id",
                params![path_to_database_key(path), device_id],
            )
            .context("Failed to register a standalone library file")?;
        Ok(())
    }

    pub(crate) fn standalone_library_files(&self) -> Result<Vec<(PathBuf, u64)>> {
        let mut statement = self.connection.prepare(
            "SELECT file_path, device_id
             FROM standalone_library_files
             ORDER BY file_path",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut files = Vec::new();
        for row in rows {
            let (path, device_id) = row?;
            let device_id = u64::try_from(device_id)
                .context("Standalone library file has an invalid device identifier")?;
            files.push((path_from_database_key(&path), device_id));
        }
        Ok(files)
    }

    pub(crate) fn tracks_without_standalone_monitoring(&self) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT track.file_path
             FROM tracks AS track
             LEFT JOIN standalone_library_files AS standalone
               ON standalone.file_path = track.file_path
             WHERE standalone.file_path IS NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| row.map(|key| path_from_database_key(&key)))
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load Library tracks without standalone monitoring")
    }

    pub fn track_ids_for_paths(&self, paths: &[PathBuf]) -> Result<Vec<Option<i64>>> {
        let mut track_ids = HashMap::with_capacity(paths.len());
        for chunk in paths.chunks(500) {
            let placeholders = (1..=chunk.len())
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let query =
                format!("SELECT file_path, id FROM tracks WHERE file_path IN ({placeholders})");
            let path_values = chunk
                .iter()
                .map(|path| path_to_database_key(path))
                .collect::<Vec<_>>();
            let mut statement = self.connection.prepare(&query)?;
            let rows = statement.query_map(params_from_iter(path_values.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (path, track_id) = row?;
                track_ids.insert(path, track_id);
            }
        }

        paths
            .iter()
            .map(|path| {
                let path = path_to_database_key(path);
                Ok(track_ids.get(&path).copied())
            })
            .collect()
    }

    pub fn track_path_by_id(&self, track_id: i64) -> Result<Option<PathBuf>> {
        self.connection
            .query_row(
                "SELECT file_path FROM tracks WHERE id = ?1",
                [track_id],
                |row| {
                    row.get::<_, String>(0)
                        .map(|key| path_from_database_key(&key))
                },
            )
            .optional()
            .context("Failed to find a track path by its ID")
    }

    pub fn track_by_id(&self, track_id: i64) -> Result<Option<LibraryTrack>> {
        self.connection
            .query_row(
                &format!("{TRACK_SELECT} WHERE t.id = ?1"),
                [track_id],
                map_library_track,
            )
            .optional()
            .context("Failed to load a track by its ID")
    }

    pub fn create_playlist(&mut self, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("Playlist name cannot be empty");
        }
        let exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE name = ?1 COLLATE NEYVA_NOCASE)",
            [name],
            |row| row.get(0),
        )?;
        if exists {
            bail!("A playlist named {name} already exists");
        }
        self.connection
            .execute("INSERT INTO playlists (name) VALUES (?1)", [name])?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn rename_playlist(&mut self, playlist_id: i64, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            bail!("Playlist name cannot be empty");
        }
        let exists: bool = self.connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM playlists
                WHERE name = ?1 COLLATE NEYVA_NOCASE AND id <> ?2
            )",
            params![name, playlist_id],
            |row| row.get(0),
        )?;
        if exists {
            bail!("A playlist named {name} already exists");
        }
        let changed = self.connection.execute(
            "UPDATE playlists SET name = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            params![name, playlist_id],
        )?;
        if changed == 0 {
            bail!("Playlist {playlist_id} does not exist");
        }
        Ok(())
    }

    pub fn delete_playlist(&mut self, playlist_id: i64) -> Result<bool> {
        Ok(self
            .connection
            .execute("DELETE FROM playlists WHERE id = ?1", [playlist_id])?
            > 0)
    }

    pub fn add_track_to_playlist(&mut self, playlist_id: i64, track_id: i64) -> Result<()> {
        self.add_tracks_to_playlist(playlist_id, &[track_id])?;
        Ok(())
    }

    pub fn add_tracks_to_playlist(&mut self, playlist_id: i64, track_ids: &[i64]) -> Result<usize> {
        if track_ids.is_empty() {
            return Ok(0);
        }

        let transaction = self.connection.transaction()?;
        let max_position: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(position), -1) FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        let mut next_position = max_position
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;
        let mut insert_statement = transaction.prepare(
            "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position)
             VALUES (?1, ?2, ?3)",
        )?;
        let mut inserted = 0_usize;

        for track_id in track_ids {
            if insert_statement.execute(params![playlist_id, track_id, next_position])? > 0 {
                inserted += 1;
                next_position = next_position.checked_add(1).ok_or_else(|| {
                    anyhow::anyhow!("Playlist positions exceed the supported range")
                })?;
            }
        }

        drop(insert_statement);
        if inserted > 0 {
            transaction.execute(
                "UPDATE playlists SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                [playlist_id],
            )?;
        }
        transaction.commit()?;
        Ok(inserted)
    }

    pub fn remove_track_from_playlist(&mut self, playlist_id: i64, track_id: i64) -> Result<bool> {
        Ok(self.remove_tracks_from_playlist(playlist_id, &[track_id])? > 0)
    }

    pub fn remove_tracks_from_playlist(
        &mut self,
        playlist_id: i64,
        track_ids: &[i64],
    ) -> Result<usize> {
        if track_ids.is_empty() {
            return Ok(0);
        }

        let transaction = self.connection.transaction()?;
        let mut delete_statement = transaction
            .prepare("DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2")?;
        let mut removed = 0_usize;
        for track_id in track_ids {
            removed += delete_statement.execute(params![playlist_id, track_id])?;
        }
        drop(delete_statement);

        if removed > 0 {
            transaction.execute(
                "UPDATE playlists SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                [playlist_id],
            )?;
        }
        transaction.commit()?;
        Ok(removed)
    }

    pub fn reorder_playlist_track(
        &mut self,
        playlist_id: i64,
        track_id: i64,
        new_position: usize,
    ) -> Result<bool> {
        let transaction = self.connection.transaction()?;
        let current_position = transaction
            .query_row(
                "SELECT position FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, track_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(current_position) = current_position else {
            transaction.commit()?;
            return Ok(false);
        };

        let current_index: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM playlist_tracks
             WHERE playlist_id = ?1 AND position < ?2",
            params![playlist_id, current_position],
            |row| row.get(0),
        )?;
        let track_count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        let target_index = i64::try_from(new_position)
            .unwrap_or(i64::MAX)
            .min(track_count.saturating_sub(1));
        if current_index == target_index {
            transaction.commit()?;
            return Ok(false);
        }

        let target_position: i64 = transaction.query_row(
            "SELECT position FROM playlist_tracks
             WHERE playlist_id = ?1
             ORDER BY position LIMIT 1 OFFSET ?2",
            params![playlist_id, target_index],
            |row| row.get(0),
        )?;
        let max_position: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(position), -1)
             FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        let offset = max_position
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;
        let temporary_current_position = current_position
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;
        let temporary_target_position = target_position
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;

        transaction.execute(
            "UPDATE playlist_tracks SET position = ?1
             WHERE playlist_id = ?2 AND track_id = ?3",
            params![temporary_current_position, playlist_id, track_id],
        )?;

        if target_index < current_index {
            transaction.execute(
                "UPDATE playlist_tracks SET position = position + ?1
                 WHERE playlist_id = ?2 AND position >= ?3 AND position < ?4",
                params![offset, playlist_id, target_position, current_position],
            )?;
            transaction.execute(
                "UPDATE playlist_tracks SET position = position - ?1 + 1
                 WHERE playlist_id = ?2 AND position >= ?3 AND position < ?4",
                params![
                    offset,
                    playlist_id,
                    temporary_target_position,
                    temporary_current_position
                ],
            )?;
        } else {
            transaction.execute(
                "UPDATE playlist_tracks SET position = position + ?1
                 WHERE playlist_id = ?2 AND position > ?3 AND position <= ?4",
                params![offset, playlist_id, current_position, target_position],
            )?;
            transaction.execute(
                "UPDATE playlist_tracks SET position = position - ?1 - 1
                 WHERE playlist_id = ?2 AND position > ?3 AND position <= ?4",
                params![
                    offset,
                    playlist_id,
                    temporary_current_position,
                    temporary_target_position
                ],
            )?;
        }

        transaction.execute(
            "UPDATE playlist_tracks SET position = ?1
             WHERE playlist_id = ?2 AND track_id = ?3",
            params![target_position, playlist_id, track_id],
        )?;
        transaction.execute(
            "UPDATE playlists SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            [playlist_id],
        )?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn playlist_contains_track(&self, playlist_id: i64, track_id: i64) -> Result<bool> {
        self.connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM playlist_tracks
                    WHERE playlist_id = ?1 AND track_id = ?2
                )",
                params![playlist_id, track_id],
                |row| row.get(0),
            )
            .context("Failed to check playlist membership")
    }

    pub fn track_in_named_playlist(&self, playlist_name: &str, track_id: i64) -> Result<bool> {
        self.connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM playlist_tracks pt
                    JOIN playlists p ON p.id = pt.playlist_id
                    WHERE p.name = ?1 COLLATE NEYVA_NOCASE AND pt.track_id = ?2
                )",
                params![playlist_name, track_id],
                |row| row.get(0),
            )
            .context("Failed to check named playlist membership")
    }

    pub fn playlist_summary_by_id(&self, playlist_id: i64) -> Result<Option<PlaylistSummary>> {
        self.connection
            .query_row(
                "SELECT p.id, p.name, COUNT(pt.track_id)
                 FROM playlists p
                 LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
                 WHERE p.id = ?1
                 GROUP BY p.id",
                [playlist_id],
                |row| {
                    Ok(PlaylistSummary {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        track_count: row.get(2)?,
                    })
                },
            )
            .optional()
            .context("Failed to load a playlist summary")
    }

    pub fn playlist_options_for_track(
        &self,
        track_id: Option<i64>,
        excluded_name: &str,
    ) -> Result<Vec<(i64, String, bool)>> {
        let mut statement = self.connection.prepare(
            "SELECT
                p.id,
                p.name,
                EXISTS(
                    SELECT 1 FROM playlist_tracks pt
                    WHERE pt.playlist_id = p.id AND pt.track_id = ?1
                )
             FROM playlists p
             WHERE p.name <> ?2 COLLATE NEYVA_NOCASE
             ORDER BY p.name COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map(params![track_id, excluded_name], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list playlist options for a track")
    }

    pub fn playlist_names_except(&self, excluded_name: &str) -> Result<Vec<(i64, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT id, name FROM playlists
             WHERE name <> ?1 COLLATE NEYVA_NOCASE
             ORDER BY name COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([excluded_name], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list playlist names")
    }

    pub fn playlist_menu_info(&self, playlist_id: i64) -> Result<Option<(String, bool)>> {
        self.connection
            .query_row(
                "SELECT
                    p.name,
                    EXISTS(
                        SELECT 1
                        FROM playlist_tracks pt
                        WHERE pt.playlist_id = p.id
                    )
                 FROM playlists p
                 WHERE p.id = ?1",
                [playlist_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("Failed to load playlist menu details")
    }

    pub fn playlist_track_context(
        &self,
        playlist_id: i64,
        track_id: i64,
    ) -> Result<Option<(bool, bool, PathBuf)>> {
        self.connection
            .query_row(
                "SELECT
                    EXISTS(
                        SELECT 1 FROM playlist_tracks earlier
                        WHERE earlier.playlist_id = pt.playlist_id
                          AND earlier.position < pt.position
                    ),
                    EXISTS(
                        SELECT 1 FROM playlist_tracks later
                        WHERE later.playlist_id = pt.playlist_id
                          AND later.position > pt.position
                    ),
                    t.file_path
                 FROM playlist_tracks pt
                 JOIN tracks t ON t.id = pt.track_id
                 WHERE pt.playlist_id = ?1 AND pt.track_id = ?2",
                params![playlist_id, track_id],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, bool>(1)?,
                        path_from_database_key(&row.get::<_, String>(2)?),
                    ))
                },
            )
            .optional()
            .context("Failed to load playlist track context")
    }

    pub fn playlist_track_position(
        &self,
        playlist_id: i64,
        track_id: i64,
    ) -> Result<Option<usize>> {
        let current_position = self
            .connection
            .query_row(
                "SELECT position FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, track_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(current_position) = current_position else {
            return Ok(None);
        };
        let index: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM playlist_tracks
             WHERE playlist_id = ?1 AND position < ?2",
            params![playlist_id, current_position],
            |row| row.get(0),
        )?;
        Ok(Some(usize::try_from(index)?))
    }

    pub fn playlist_tracks_by_ids(
        &self,
        playlist_id: i64,
        track_ids: &[i64],
    ) -> Result<Vec<LibraryTrack>> {
        let mut tracks = Vec::with_capacity(track_ids.len());
        for chunk in track_ids.chunks(500) {
            let placeholders = (2..=chunk.len() + 1)
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "{TRACK_SELECT}
                 JOIN playlist_tracks selected_tracks ON selected_tracks.track_id = t.id
                 WHERE selected_tracks.playlist_id = ?1
                   AND t.id IN ({placeholders})
                 ORDER BY selected_tracks.position"
            );
            let mut statement = self.connection.prepare(&query)?;
            let rows = statement.query_map(
                params_from_iter(std::iter::once(playlist_id).chain(chunk.iter().copied())),
                map_library_track,
            )?;
            tracks.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        Ok(tracks)
    }

    pub fn playlist_track_paths(&self, playlist_id: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT t.file_path
             FROM playlist_tracks pt
             JOIN tracks t ON t.id = pt.track_id
             WHERE pt.playlist_id = ?1
             ORDER BY pt.position",
        )?;
        statement
            .query_map([playlist_id], |row| {
                row.get::<_, String>(0)
                    .map(|key| path_from_database_key(&key))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load playlist track paths")
    }

    pub fn move_playlist_track(
        &mut self,
        playlist_id: i64,
        track_id: i64,
        move_up: bool,
    ) -> Result<bool> {
        let transaction = self.connection.transaction()?;
        let current_position = transaction
            .query_row(
                "SELECT position FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, track_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(current_position) = current_position else {
            transaction.commit()?;
            return Ok(false);
        };

        let neighbor_position = if move_up {
            transaction.query_row(
                "SELECT position FROM playlist_tracks
                 WHERE playlist_id = ?1 AND position < ?2
                 ORDER BY position DESC LIMIT 1",
                params![playlist_id, current_position],
                |row| row.get::<_, i64>(0),
            )
        } else {
            transaction.query_row(
                "SELECT position FROM playlist_tracks
                 WHERE playlist_id = ?1 AND position > ?2
                 ORDER BY position LIMIT 1",
                params![playlist_id, current_position],
                |row| row.get::<_, i64>(0),
            )
        }
        .optional()?;
        let Some(neighbor_position) = neighbor_position else {
            transaction.commit()?;
            return Ok(false);
        };

        let max_position: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(position), -1)
             FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        let offset = max_position
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;
        let temporary_position = current_position
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("Playlist positions exceed the supported range"))?;

        transaction.execute(
            "UPDATE playlist_tracks SET position = ?1
             WHERE playlist_id = ?2 AND track_id = ?3",
            params![temporary_position, playlist_id, track_id],
        )?;
        transaction.execute(
            "UPDATE playlist_tracks SET position = ?1
             WHERE playlist_id = ?2 AND position = ?3",
            params![current_position, playlist_id, neighbor_position],
        )?;
        transaction.execute(
            "UPDATE playlist_tracks SET position = ?1
             WHERE playlist_id = ?2 AND track_id = ?3",
            params![neighbor_position, playlist_id, track_id],
        )?;
        transaction.execute(
            "UPDATE playlists SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            [playlist_id],
        )?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn playlists_for_track(&self, track_id: i64) -> Result<Vec<(i64, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT p.id, p.name
             FROM playlists p
             INNER JOIN playlist_tracks pt ON pt.playlist_id = p.id
             WHERE pt.track_id = ?1
             ORDER BY p.name COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([track_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load playlists for a track")
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT p.id, p.name, COUNT(pt.track_id)
             FROM playlists p
             LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
             GROUP BY p.id ORDER BY p.name COLLATE NEYVA_NOCASE",
        )?;
        statement
            .query_map([], |row| {
                Ok(PlaylistSummary {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    track_count: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list playlists")
    }

    pub(crate) fn playlist_tracks_keyset_page(
        &self,
        playlist_id: i64,
        limit: usize,
        after: Option<TrackPageCursor>,
    ) -> Result<LibraryTrackPage> {
        let limit = limit.clamp(1, 500);
        let select = TRACK_SELECT.replacen(
            "FROM tracks t",
            ", pt.position, pt.track_id FROM tracks t",
            1,
        );
        let sql = match after.as_ref() {
            Some(TrackPageCursor::Playlist { .. }) => format!(
                "{select}
                 JOIN playlist_tracks pt ON pt.track_id = t.id
                 WHERE pt.playlist_id = ?1
                   AND (pt.position, pt.track_id) > (?2, ?3)
                 ORDER BY pt.position, pt.track_id
                 LIMIT ?4"
            ),
            None => format!(
                "{select}
                 JOIN playlist_tracks pt ON pt.track_id = t.id
                 WHERE pt.playlist_id = ?1
                 ORDER BY pt.position, pt.track_id
                 LIMIT ?2"
            ),
            Some(_) => bail!("Track page cursor does not match the playlist listing"),
        };
        let mut statement = self.connection.prepare(&sql)?;
        let rows = match after {
            Some(TrackPageCursor::Playlist { position, track_id }) => statement
                .query_map(
                    params![playlist_id, position, track_id, (limit + 1) as i64],
                    |row| {
                        Ok((
                            map_library_track(row)?,
                            TrackPageCursor::Playlist {
                                position: row.get(15)?,
                                track_id: row.get(16)?,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map(params![playlist_id, (limit + 1) as i64], |row| {
                    Ok((
                        map_library_track(row)?,
                        TrackPageCursor::Playlist {
                            position: row.get(15)?,
                            track_id: row.get(16)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            Some(_) => unreachable!(),
        };
        Ok(finish_track_page(rows, limit))
    }

    pub fn playlist_tracks_page(
        &self,
        playlist_id: i64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LibraryTrack>> {
        let limit = limit.clamp(1, 500) as i64;
        let offset = offset.min(i64::MAX as usize) as i64;
        self.connection
            .prepare(&format!(
                "{TRACK_SELECT}
                 JOIN playlist_tracks pt ON pt.track_id = t.id
                 WHERE pt.playlist_id = ?1
                 ORDER BY pt.position
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![playlist_id, limit, offset], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load a playlist page")
    }

    #[cfg(test)]
    pub fn playlist_tracks(&self, playlist_id: i64) -> Result<Vec<LibraryTrack>> {
        self.connection
            .prepare(&format!(
                "{TRACK_SELECT}
                 JOIN playlist_tracks pt ON pt.track_id = t.id
                 WHERE pt.playlist_id = ?1
                 ORDER BY pt.position"
            ))?
            .query_map([playlist_id], map_library_track)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load playlist tracks")
    }
}

pub(crate) struct LibraryScanTransaction<'connection> {
    connection: &'connection mut Connection,
    pending_tracks: Vec<ScannedTrack>,
    indexed_tracks: usize,
    seen_files: Vec<String>,
    seen_directories: Vec<(String, Option<i64>)>,
}

impl LibraryScanTransaction<'_> {
    pub(crate) fn is_path_excluded(&self, path: &Path) -> Result<bool> {
        let path = path_to_database_key(path);
        self.connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM library_exclusions WHERE file_path = ?1
                )",
                [path.as_str()],
                |row| row.get(0),
            )
            .context("Failed to check whether a scanned path is excluded")
    }

    pub(crate) fn remember_file(&mut self, path: &Path) -> Result<()> {
        self.seen_files.push(path_to_database_key(path));
        if self.seen_files.len() >= LIBRARY_SCAN_BATCH_SIZE {
            self.flush()?;
        }
        Ok(())
    }

    pub(crate) fn directory_is_unchanged(
        &self,
        directory: &Path,
        modified_at_unix_ns: Option<i64>,
    ) -> Result<bool> {
        let Some(modified_at_unix_ns) = modified_at_unix_ns else {
            return Ok(false);
        };
        let path = path_to_database_key(directory);
        let cached: Option<i64> = self
            .connection
            .query_row(
                "SELECT modified_at_unix_ns FROM library_directories WHERE path = ?1",
                [path.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(cached == Some(modified_at_unix_ns))
    }

    pub(crate) fn remember_directory(
        &mut self,
        directory: &Path,
        modified_at_unix_ns: Option<i64>,
    ) -> Result<()> {
        self.seen_directories
            .push((path_to_database_key(directory), modified_at_unix_ns));
        if self.seen_directories.len() >= LIBRARY_SCAN_BATCH_SIZE {
            self.flush()?;
        }
        Ok(())
    }

    pub(crate) fn file_metadata_snapshot_in_directory(
        &self,
        directory: &Path,
    ) -> Result<HashMap<String, TrackFileState>> {
        file_metadata_snapshot_in_directory(self.connection, directory)
    }

    pub(crate) fn index_track(&mut self, track: &ScannedTrack) -> Result<()> {
        self.pending_tracks.push(track.clone());
        self.remember_file(&track.path)
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending_tracks.is_empty()
            && self.seen_files.is_empty()
            && self.seen_directories.is_empty()
        {
            return Ok(());
        }

        let transaction = self
            .connection
            .transaction()
            .context("Failed to start a library scan batch")?;

        {
            let mut statement = transaction.prepare_cached(
                "INSERT OR IGNORE INTO library_scan_seen (file_path) VALUES (?1)",
            )?;
            for path in &self.seen_files {
                statement.execute([path.as_str()])?;
            }
        }

        {
            let mut seen_statement = transaction.prepare_cached(
                "INSERT OR IGNORE INTO library_scan_seen_directories (path) VALUES (?1)",
            )?;
            let mut update_statement = transaction.prepare_cached(
                "INSERT INTO library_directories (path, modified_at_unix_ns)
                 VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE
                 SET modified_at_unix_ns = excluded.modified_at_unix_ns",
            )?;
            let mut delete_statement =
                transaction.prepare_cached("DELETE FROM library_directories WHERE path = ?1")?;

            for (path, modified_at_unix_ns) in &self.seen_directories {
                seen_statement.execute([path.as_str()])?;
                if let Some(modified_at_unix_ns) = modified_at_unix_ns {
                    update_statement.execute(params![path, modified_at_unix_ns])?;
                } else {
                    delete_statement.execute([path.as_str()])?;
                }
            }
        }

        for track in &self.pending_tracks {
            upsert_track(&transaction, track)?;
        }
        let indexed_tracks = self.pending_tracks.len();

        transaction
            .commit()
            .context("Failed to commit a library scan batch")?;

        self.indexed_tracks = self.indexed_tracks.saturating_add(indexed_tracks);
        self.pending_tracks.clear();
        self.seen_files.clear();
        self.seen_directories.clear();
        Ok(())
    }

    pub(crate) fn finish(mut self, root: &Path) -> Result<usize> {
        self.flush()?;

        let root = path_to_database_key(root);
        let prefix = directory_prefix(&root);
        let transaction = self
            .connection
            .transaction()
            .context("Failed to start library scan finalization")?;
        let prefix_upper_bound = directory_upper_bound(&prefix)?;
        let removed = transaction.execute(
            "DELETE FROM tracks
             WHERE (file_path = ?1 OR (file_path >= ?2 AND file_path < ?3))
               AND file_path NOT IN (SELECT file_path FROM library_scan_seen)",
            params![root, prefix, prefix_upper_bound],
        )?;
        let directory_prefix = directory_prefix(root.as_ref());
        let directory_upper_bound = directory_upper_bound(&directory_prefix)?;
        transaction.execute(
            "DELETE FROM library_directories
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
               AND path NOT IN (SELECT path FROM library_scan_seen_directories)",
            params![root, directory_prefix, directory_upper_bound],
        )?;
        transaction.execute(
            "INSERT INTO library_roots (path, last_scanned_at)
             VALUES (?1, CURRENT_TIMESTAMP)
             ON CONFLICT(path) DO UPDATE SET last_scanned_at = excluded.last_scanned_at",
            [root.as_str()],
        )?;
        transaction.execute_batch(
            "DELETE FROM library_scan_seen;
             DELETE FROM library_scan_seen_directories;",
        )?;
        let changed_track_ids = merge_compilation_albums(&transaction)?;
        refresh_track_search_index_entries_with_credits(&transaction, &changed_track_ids)?;
        let removed_collections = cleanup_orphan_collections(&transaction)?;
        transaction
            .commit()
            .context("Failed to commit the music library scan")?;
        maintain_search_indexes(
            self.connection,
            self.indexed_tracks
                .saturating_add(removed)
                .saturating_add(changed_track_ids.len()),
            removed_collections.0 + removed_collections.1 + removed_collections.2,
        );
        Ok(removed)
    }
}
fn stage_library_delta_removed_tracks(connection: &Connection, removed: &[String]) -> Result<()> {
    connection.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS neyva_library_delta_removed_track_ids (
            track_id INTEGER PRIMARY KEY
        );
        DELETE FROM temp.neyva_library_delta_removed_track_ids;",
    )?;

    for chunk in removed.chunks(BULK_LIBRARY_DELETE_CHUNK_SIZE) {
        let placeholders = (1..=chunk.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql = format!(
            "INSERT OR IGNORE INTO temp.neyva_library_delta_removed_track_ids (track_id)
             SELECT id FROM tracks WHERE file_path IN ({placeholders})"
        );
        connection.execute(&insert_sql, params_from_iter(chunk.iter()))?;
    }

    Ok(())
}

fn restore_staged_library_track_fts_delete_trigger(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TRIGGER tracks_fts_after_delete
         AFTER DELETE ON tracks
         BEGIN
             DELETE FROM tracks_fts WHERE rowid = old.id;
         END;",
    )?;
    Ok(())
}

fn prepare_staged_library_track_deletion(connection: &Connection) -> Result<()> {
    connection.execute_batch("DROP TRIGGER tracks_fts_after_delete;")?;

    let result: Result<()> = (|| {
        connection.execute(
            "DELETE FROM tracks_fts
             WHERE rowid IN (
                SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
             )",
            [],
        )?;
        connection.execute(
            "DELETE FROM playlist_tracks
             WHERE track_id IN (
                SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
             )",
            [],
        )?;
        connection.execute(
            "DELETE FROM track_genres
             WHERE track_id IN (
                SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
             )",
            [],
        )?;
        connection.execute(
            "DELETE FROM track_artists
             WHERE track_id IN (
                SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
             )",
            [],
        )?;
        connection.execute(
            "DELETE FROM standalone_library_files
             WHERE file_path IN (
                SELECT file_path FROM tracks
                WHERE id IN (
                    SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
                )
             )",
            [],
        )?;
        Ok(())
    })();

    if result.is_err() {
        restore_staged_library_track_fts_delete_trigger(connection)?;
    }

    result
}

fn delete_staged_library_tracks(connection: &Connection) -> Result<usize> {
    let removed = connection.execute(
        "DELETE FROM tracks
         WHERE id IN (
            SELECT track_id FROM temp.neyva_library_delta_removed_track_ids
         )",
        [],
    );
    restore_staged_library_track_fts_delete_trigger(connection)?;
    Ok(removed?)
}

fn clear_staged_library_delta_removed_tracks(connection: &Connection) -> Result<()> {
    connection.execute("DELETE FROM temp.neyva_library_delta_removed_track_ids", [])?;
    Ok(())
}

fn cleanup_orphan_collections(connection: &Connection) -> Result<(usize, usize, usize)> {
    let removed_albums = connection.execute(
        "DELETE FROM albums
         WHERE NOT EXISTS (SELECT 1 FROM tracks WHERE tracks.album_id = albums.id)",
        [],
    )?;
    let removed_genres = connection.execute(
        "DELETE FROM genres
         WHERE NOT EXISTS (
            SELECT 1 FROM track_genres WHERE track_genres.genre_id = genres.id
         )",
        [],
    )?;
    let removed_artists = connection.execute(
        "DELETE FROM artists
         WHERE NOT EXISTS (SELECT 1 FROM tracks WHERE tracks.artist_id = artists.id)
           AND NOT EXISTS (SELECT 1 FROM albums WHERE albums.artist_id = artists.id)
           AND NOT EXISTS (
               SELECT 1 FROM track_artists WHERE track_artists.artist_id = artists.id
           )",
        [],
    )?;
    Ok((removed_albums, removed_genres, removed_artists))
}

fn merge_search_index_incrementally(connection: &Connection, table: &str) -> rusqlite::Result<()> {
    let query = format!("INSERT INTO {table}({table}, rank) VALUES('merge', ?1)");
    connection.execute(&query, [-FTS_MAINTENANCE_MERGE_PAGE_BUDGET])?;
    for _ in 0..FTS_MAINTENANCE_MERGE_ROUNDS {
        connection.execute(&query, [FTS_MAINTENANCE_MERGE_PAGE_BUDGET])?;
    }
    Ok(())
}

fn maintain_search_indexes(
    connection: &Connection,
    changed_tracks: usize,
    removed_collections: usize,
) {
    let large_track_update = changed_tracks >= TRACK_FTS_MAINTENANCE_THRESHOLD;
    let large_collection_update = removed_collections >= COLLECTION_FTS_MAINTENANCE_THRESHOLD;
    let mut maintained = false;
    if large_track_update {
        match merge_search_index_incrementally(connection, "tracks_fts") {
            Ok(()) => maintained = true,
            Err(error) => tracing::warn!(%error, "Could not merge track FTS index"),
        }
    }
    if large_track_update || large_collection_update {
        match merge_search_index_incrementally(connection, "collection_fts") {
            Ok(()) => maintained = true,
            Err(error) => tracing::warn!(%error, "Could not merge collection FTS index"),
        }
    }
    if !maintained {
        return;
    }

    if let Err(error) = connection.execute_batch("PRAGMA optimize;") {
        tracing::warn!(%error, "Could not optimize SQLite query statistics");
    }
    match connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    }) {
        Ok((busy, log_frames, checkpointed_frames)) => tracing::debug!(
            busy,
            log_frames,
            checkpointed_frames,
            "SQLite WAL checkpoint completed"
        ),
        Err(error) => tracing::warn!(%error, "Could not checkpoint the SQLite WAL"),
    }
}

fn directory_upper_bound(prefix: &str) -> Result<String> {
    let mut upper_bound = prefix.as_bytes().to_vec();
    let last = upper_bound
        .len()
        .checked_sub(1)
        .context("Could not calculate the library directory range")?;
    upper_bound[last] = upper_bound[last]
        .checked_add(1)
        .context("Could not calculate the library directory range")?;
    String::from_utf8(upper_bound).context("Library directory range is not valid UTF-8")
}

fn file_metadata_snapshot_in_directory(
    connection: &Connection,
    directory: &Path,
) -> Result<HashMap<String, TrackFileState>> {
    let directory = path_to_database_key(directory);
    let prefix = directory_prefix(&directory);
    let upper_bound = directory_upper_bound(&prefix)?;

    let mut statement = connection.prepare_cached(
        "SELECT file_path, file_size_bytes, modified_at_unix_ns, metadata_version
         FROM tracks
         WHERE file_path >= ?1
           AND file_path < ?2
           AND instr(substr(file_path, length(?1) + 1), ?3) = 0",
    )?;
    let separator = std::path::MAIN_SEPARATOR.to_string();
    let rows = statement.query_map(params![prefix, upper_bound, separator], |row| {
        Ok((
            row.get::<_, String>(0)?,
            TrackFileState {
                file_size_bytes: row.get(1)?,
                modified_at_unix_ns: row.get(2)?,
                metadata_version: row.get(3)?,
            },
        ))
    })?;

    rows.collect::<rusqlite::Result<HashMap<_, _>>>()
        .context("Failed to load indexed file metadata for a library directory")
}

fn execute_cached<P: rusqlite::Params>(
    connection: &Connection,
    sql: &str,
    parameters: P,
) -> rusqlite::Result<usize> {
    let mut statement = connection.prepare_cached(sql)?;
    statement.execute(parameters)
}

fn query_row_cached<T, P, F>(
    connection: &Connection,
    sql: &str,
    parameters: P,
    map: F,
) -> rusqlite::Result<T>
where
    P: rusqlite::Params,
    F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut statement = connection.prepare_cached(sql)?;
    statement.query_row(parameters, map)
}

fn upsert_track(connection: &Connection, track: &ScannedTrack) -> Result<i64> {
    let file_path = path_to_database_key(&track.path);
    let artist_id = ensure_artist(connection, track.artist.as_deref())?;
    let album_artist_name = track
        .album_artist
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or(track.artist.as_deref());
    let album_artist_id = ensure_artist(connection, album_artist_name)?;
    let album_id = ensure_album(
        connection,
        track.album.as_deref(),
        album_artist_id,
        track.release_year,
    )?;

    execute_cached(
        connection,
        "INSERT INTO tracks (
            file_path, title, artist_id, album_id, disc_number, track_number,
            duration_ms, sample_rate, channels, file_size_bytes, modified_at_unix_ns,
            codec, bit_depth, metadata_version, updated_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, CURRENT_TIMESTAMP
         )
         ON CONFLICT(file_path) DO UPDATE SET
            title = excluded.title,
            artist_id = excluded.artist_id,
            album_id = excluded.album_id,
            disc_number = excluded.disc_number,
            track_number = excluded.track_number,
            duration_ms = excluded.duration_ms,
            sample_rate = excluded.sample_rate,
            channels = excluded.channels,
            file_size_bytes = excluded.file_size_bytes,
            modified_at_unix_ns = excluded.modified_at_unix_ns,
            codec = excluded.codec,
            bit_depth = excluded.bit_depth,
            metadata_version = excluded.metadata_version,
            updated_at = CURRENT_TIMESTAMP",
        params![
            file_path,
            track.title,
            artist_id,
            album_id,
            track
                .disc_number
                .filter(|number| *number > 0)
                .map(i64::from),
            track
                .track_number
                .filter(|number| *number > 0)
                .map(i64::from),
            track.duration_ms,
            track.sample_rate.map(i64::from),
            track.channels.map(i64::from),
            i64::try_from(track.file_size_bytes).unwrap_or(i64::MAX),
            track.modified_at_unix_ns,
            track.codec,
            track.bit_depth.map(i64::from),
            TRACK_METADATA_VERSION,
        ],
    )?;
    let track_id: i64 = query_row_cached(
        connection,
        "SELECT id FROM tracks WHERE file_path = ?1",
        [&file_path],
        |row| row.get(0),
    )?;

    execute_cached(
        connection,
        "DELETE FROM track_artists WHERE track_id = ?1",
        [track_id],
    )?;
    let mut artist_names = Vec::with_capacity(1 + track.additional_artists.len());
    if let Some(name) = track.artist.as_deref() {
        artist_names.push(name);
    }
    artist_names.extend(track.additional_artists.iter().map(String::as_str));
    let mut seen_artist_names = HashSet::new();
    let mut artist_position = 0_i64;
    for name in artist_names {
        if !seen_artist_names.insert(normalize_artist_name(name)) {
            continue;
        }
        if let Some(credited_artist_id) = ensure_artist(connection, Some(name))? {
            execute_cached(
                connection,
                "INSERT INTO track_artists (track_id, artist_id, position)
                 VALUES (?1, ?2, ?3)",
                params![track_id, credited_artist_id, artist_position],
            )?;
            artist_position += 1;
        }
    }

    execute_cached(
        connection,
        "DELETE FROM track_genres WHERE track_id = ?1",
        [track_id],
    )?;
    for genre in track
        .genres
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        execute_cached(
            connection,
            "INSERT OR IGNORE INTO genres (name) VALUES (?1)",
            [genre],
        )?;
        let genre_id: i64 = query_row_cached(
            connection,
            "SELECT id FROM genres WHERE name = ?1",
            [genre],
            |row| row.get(0),
        )?;
        execute_cached(
            connection,
            "INSERT OR IGNORE INTO track_genres (track_id, genre_id) VALUES (?1, ?2)",
            params![track_id, genre_id],
        )?;
    }

    refresh_track_search_index_entry_with_credits(connection, track_id)?;
    Ok(track_id)
}

fn ensure_artist(connection: &Connection, name: Option<&str>) -> Result<Option<i64>> {
    let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let normalized_name = normalize_artist_name(name);
    let display_name = if normalized_name == "various artists" {
        "Various Artists"
    } else {
        name
    };
    execute_cached(
        connection,
        "INSERT OR IGNORE INTO artists (name, normalized_name) VALUES (?1, ?2)",
        rusqlite::params![display_name, normalized_name],
    )?;
    let (id, current_name): (i64, String) = query_row_cached(
        connection,
        "SELECT id, name FROM artists WHERE normalized_name = ?1",
        [normalized_name],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let preferred_name = preferred_artist_display_value(&current_name, display_name);
    if preferred_name != current_name {
        execute_cached(
            connection,
            "UPDATE artists SET name = ?1 WHERE id = ?2",
            rusqlite::params![preferred_name, id],
        )?;
    }
    Ok(Some(id))
}

fn ensure_album(
    connection: &Connection,
    title: Option<&str>,
    artist_id: Option<i64>,
    release_year: Option<i32>,
) -> Result<Option<i64>> {
    let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) else {
        return Ok(None);
    };

    let canonical_title = canonical_album_title(title);
    let canonical_title = if canonical_title.is_empty() {
        title.to_owned()
    } else {
        canonical_title
    };
    let normalized_title = normalize_album_title(&canonical_title);

    let existing: Option<i64> = query_row_cached(
        connection,
        "SELECT id FROM albums WHERE normalized_title = ?1 AND artist_id IS ?2 LIMIT 1",
        params![normalized_title, artist_id],
        |row| row.get(0),
    )
    .optional()?;
    let id = if let Some(id) = existing {
        execute_cached(
            connection,
            "UPDATE albums SET release_year = COALESCE(?1, release_year) WHERE id = ?2",
            params![release_year, id],
        )?;
        id
    } else {
        execute_cached(
            connection,
            "INSERT INTO albums (title, artist_id, release_year, normalized_title)
             VALUES (?1, ?2, ?3, ?4)",
            params![canonical_title, artist_id, release_year, normalized_title],
        )?;
        connection.last_insert_rowid()
    };
    Ok(Some(id))
}

fn normalize_identity_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_artist_name(name: &str) -> String {
    let normalized = normalize_identity_text(&fold_artist_diacritics(name));
    let compact = normalized
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect::<String>();

    if matches!(
        compact.as_str(),
        "various" | "variousartist" | "variousartists" | "variousperformers"
    ) {
        "various artists".to_owned()
    } else {
        normalized
    }
}

fn canonical_album_title(title: &str) -> String {
    title.trim().to_owned()
}

fn normalize_album_title(title: &str) -> String {
    normalize_identity_text(&canonical_album_title(title))
}

fn display_value_score(value: &str) -> (u8, usize) {
    let letters = value
        .chars()
        .filter(|character| character.is_alphabetic())
        .collect::<Vec<_>>();
    let uppercase = letters
        .iter()
        .filter(|character| character.is_uppercase())
        .count();
    let lowercase = letters
        .iter()
        .filter(|character| character.is_lowercase())
        .count();
    let casing_penalty =
        if !letters.is_empty() && (uppercase == letters.len() || lowercase == letters.len()) {
            1
        } else {
            0
        };

    (casing_penalty, value.chars().count())
}

fn preferred_display_value(current: &str, candidate: &str) -> String {
    if display_value_score(candidate) < display_value_score(current) {
        candidate.to_owned()
    } else {
        current.to_owned()
    }
}

fn artist_display_value_score(value: &str) -> (u8, usize, usize) {
    let (casing_penalty, length) = display_value_score(value);
    let decorated_characters = value
        .chars()
        .filter(|character| {
            fold_artist_diacritics(&character.to_string())
                != character.to_lowercase().collect::<String>()
        })
        .count();
    (
        casing_penalty,
        usize::MAX.saturating_sub(decorated_characters),
        length,
    )
}

fn preferred_artist_display_value(current: &str, candidate: &str) -> String {
    if artist_display_value_score(candidate) < artist_display_value_score(current) {
        candidate.to_owned()
    } else {
        current.to_owned()
    }
}

fn merge_existing_collection_identities(connection: &Connection) -> Result<()> {
    let has_track_artists = connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master
            WHERE type = 'table' AND name = 'track_artists'
        )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let artists = {
        let mut statement = connection.prepare("SELECT id, name FROM artists ORDER BY id")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut artist_groups = BTreeMap::<String, Vec<(i64, String)>>::new();
    for (id, name) in artists {
        let mut key = normalize_artist_name(&name);
        if key.is_empty() {
            key = format!("\u{1f}artist:{id}");
        }
        artist_groups.entry(key).or_default().push((id, name));
    }

    let mut artist_ids = BTreeMap::<i64, i64>::new();
    for group in artist_groups.values() {
        let canonical_id = group[0].0;
        for (id, _) in group {
            artist_ids.insert(*id, canonical_id);
        }
    }

    let albums = {
        let mut statement = connection
            .prepare("SELECT id, title, artist_id, release_year FROM albums ORDER BY id")?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i32>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut album_groups =
        BTreeMap::<(String, Option<i64>), Vec<(i64, String, Option<i32>)>>::new();
    for (id, title, artist_id, release_year) in albums {
        let mapped_artist_id =
            artist_id.map(|artist_id| artist_ids.get(&artist_id).copied().unwrap_or(artist_id));
        let mut key = normalize_album_title(&title);
        if key.is_empty() {
            key = format!("\u{1f}album:{id}");
        }
        album_groups
            .entry((key, mapped_artist_id))
            .or_default()
            .push((id, title, release_year));
    }

    for ((normalized_title, artist_id), group) in album_groups {
        let canonical_id = group[0].0;
        let mut display_title = canonical_album_title(&group[0].1);
        if display_title.is_empty() {
            display_title = group[0].1.trim().to_owned();
        }
        for (_, title, _) in group.iter().skip(1) {
            let candidate = canonical_album_title(title);
            if !candidate.is_empty() {
                display_title = preferred_display_value(&display_title, &candidate);
            }
        }
        let release_year = group.iter().find_map(|(_, _, year)| *year);

        for (duplicate_id, _, _) in group.iter().skip(1) {
            connection.execute(
                "UPDATE tracks SET album_id = ?1 WHERE album_id = ?2",
                rusqlite::params![canonical_id, duplicate_id],
            )?;
            connection.execute("DELETE FROM albums WHERE id = ?1", [duplicate_id])?;
        }

        connection.execute(
            "UPDATE albums
             SET title = ?1, normalized_title = ?2, artist_id = ?3, release_year = ?4
             WHERE id = ?5",
            rusqlite::params![
                display_title,
                normalized_title,
                artist_id,
                release_year,
                canonical_id
            ],
        )?;
    }

    for (normalized_name, group) in artist_groups {
        let canonical_id = group[0].0;
        let mut display_name = if normalized_name == "various artists" {
            "Various Artists".to_owned()
        } else {
            group[0].1.trim().to_owned()
        };
        if normalized_name != "various artists" {
            for (_, name) in group.iter().skip(1) {
                display_name = preferred_artist_display_value(&display_name, name.trim());
            }
        }

        for (duplicate_id, _) in group.iter().skip(1) {
            connection.execute(
                "UPDATE tracks SET artist_id = ?1 WHERE artist_id = ?2",
                rusqlite::params![canonical_id, duplicate_id],
            )?;
            if has_track_artists {
                connection.execute(
                    "DELETE FROM track_artists
                     WHERE artist_id = ?1
                       AND EXISTS (
                           SELECT 1 FROM track_artists AS canonical
                           WHERE canonical.track_id = track_artists.track_id
                             AND canonical.artist_id = ?2
                       )",
                    rusqlite::params![duplicate_id, canonical_id],
                )?;
                connection.execute(
                    "UPDATE track_artists SET artist_id = ?1 WHERE artist_id = ?2",
                    rusqlite::params![canonical_id, duplicate_id],
                )?;
            }
            connection.execute(
                "UPDATE artists
                 SET sort_name = COALESCE(
                     sort_name,
                     (SELECT sort_name FROM artists WHERE id = ?1)
                 )
                 WHERE id = ?2",
                rusqlite::params![duplicate_id, canonical_id],
            )?;
            connection.execute("DELETE FROM artists WHERE id = ?1", [duplicate_id])?;
        }

        connection.execute(
            "UPDATE artists SET name = ?1, normalized_name = ?2 WHERE id = ?3",
            rusqlite::params![display_name, normalized_name, canonical_id],
        )?;
    }

    Ok(())
}

fn is_various_artists_name(name: &str) -> bool {
    normalize_artist_name(name) == "various artists"
}

type SplitCompilationAlbum = (i64, String, Option<i64>, Option<String>, Option<i32>);

fn likely_split_compilation_album_group(
    connection: &Connection,
    group: &[SplitCompilationAlbum],
) -> Result<bool> {
    let has_track_artists = connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master
            WHERE type = 'table' AND name = 'track_artists'
        )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let mut known_release_year = None;
    for (_, _, _, _, release_year) in group {
        if let Some(release_year) = release_year {
            if known_release_year
                .map(|known_year| known_year != *release_year)
                .unwrap_or(false)
            {
                return Ok(false);
            }
            known_release_year = Some(*release_year);
        }
    }
    if known_release_year.is_none() {
        return Ok(false);
    }

    let mut performer_ids = HashSet::new();
    let mut has_multi_artist_track = false;
    let mut track_numbers_by_disc = BTreeMap::<i64, HashSet<i64>>::new();
    let mut track_count = 0_usize;

    for (album_id, _, album_artist_id, album_artist_name, _) in group {
        let Some(album_artist_id) = album_artist_id else {
            return Ok(false);
        };
        let is_various_album = album_artist_name
            .as_deref()
            .map(is_various_artists_name)
            .unwrap_or(false);

        let mut statement = connection.prepare(
            "SELECT id, artist_id, COALESCE(disc_number, 1), track_number
             FROM tracks
             WHERE album_id = ?1",
        )?;
        let tracks = statement
            .query_map([album_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        if tracks.is_empty() {
            return Ok(false);
        }

        let mut credit_statement = has_track_artists
            .then(|| {
                connection.prepare(
                    "SELECT artist_id FROM track_artists WHERE track_id = ?1 ORDER BY position",
                )
            })
            .transpose()?;
        for (track_id, track_artist_id, disc_number, track_number) in tracks {
            let Some(track_artist_id) = track_artist_id else {
                return Ok(false);
            };
            if !is_various_album && track_artist_id != *album_artist_id {
                return Ok(false);
            }

            let credits = if let Some(statement) = credit_statement.as_mut() {
                statement
                    .query_map([track_id], |row| row.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            if credits.len() > 1 {
                has_multi_artist_track = true;
            }
            if credits.is_empty() {
                performer_ids.insert(track_artist_id);
            } else {
                performer_ids.extend(credits);
            }

            let Some(track_number) = track_number.filter(|number| *number > 0) else {
                return Ok(false);
            };
            if !track_numbers_by_disc
                .entry(disc_number.max(1))
                .or_default()
                .insert(track_number)
            {
                return Ok(false);
            }
            track_count += 1;
        }
    }

    if track_count < 3
        || (performer_ids.len() < 3 && !(has_multi_artist_track && performer_ids.len() >= 2))
    {
        return Ok(false);
    }

    for track_numbers in track_numbers_by_disc.values() {
        let highest_track_number = track_numbers.iter().copied().max().unwrap_or(0);
        let expected_count = usize::try_from(highest_track_number).unwrap_or(usize::MAX);
        if highest_track_number <= 0
            || track_numbers.len() != expected_count
            || !track_numbers.contains(&1)
        {
            return Ok(false);
        }
    }

    Ok(true)
}

fn merge_compilation_albums(connection: &Connection) -> Result<Vec<i64>> {
    let normalized_titles = {
        let mut statement = connection.prepare(
            "SELECT al.normalized_title
             FROM albums al
             WHERE al.normalized_title <> ''
               AND EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = al.id)
             GROUP BY al.normalized_title
             HAVING COUNT(*) > 1
             ORDER BY al.normalized_title",
        )?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut changed_track_ids = Vec::new();
    for normalized_title in normalized_titles {
        let group = {
            let mut statement = connection.prepare_cached(
                "SELECT al.id, al.title, al.artist_id, a.name, al.release_year
                 FROM albums al
                 LEFT JOIN artists a ON a.id = al.artist_id
                 WHERE al.normalized_title = ?1
                   AND EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = al.id)
                 ORDER BY al.id",
            )?;
            statement
                .query_map([&normalized_title], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<i32>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if group.len() < 2 || !likely_split_compilation_album_group(connection, &group)? {
            continue;
        }

        let release_year = group.iter().find_map(|(_, _, _, _, year)| *year);
        let various_artist_id = ensure_artist(connection, Some("Various Artists"))?
            .context("Could not create the Various Artists collection identity")?;
        let existing_various_album: Option<i64> = connection
            .query_row(
                "SELECT id FROM albums WHERE normalized_title = ?1 AND artist_id = ?2 LIMIT 1",
                rusqlite::params![normalized_title, various_artist_id],
                |row| row.get(0),
            )
            .optional()?;
        let canonical_id = match existing_various_album {
            Some(id) if group.iter().any(|(album_id, _, _, _, _)| *album_id == id) => id,
            Some(_) => continue,
            None => group[0].0,
        };

        for (album_id, _, _, _, _) in &group {
            let mut statement =
                connection.prepare_cached("SELECT id FROM tracks WHERE album_id = ?1")?;
            let track_ids = statement
                .query_map([album_id], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            changed_track_ids.extend(track_ids);
        }

        let mut display_title = canonical_album_title(&group[0].1);
        if display_title.is_empty() {
            display_title = group[0].1.trim().to_owned();
        }
        for (_, title, _, _, _) in group.iter().skip(1) {
            let candidate = canonical_album_title(title);
            if !candidate.is_empty() {
                display_title = preferred_display_value(&display_title, &candidate);
            }
        }

        for (duplicate_id, _, _, _, _) in &group {
            if *duplicate_id == canonical_id {
                continue;
            }
            connection.execute(
                "UPDATE tracks SET album_id = ?1 WHERE album_id = ?2",
                rusqlite::params![canonical_id, duplicate_id],
            )?;
            connection.execute("DELETE FROM albums WHERE id = ?1", [duplicate_id])?;
        }

        connection.execute(
            "UPDATE albums
             SET title = ?1, normalized_title = ?2, artist_id = ?3,
                 release_year = COALESCE(release_year, ?4)
             WHERE id = ?5",
            rusqlite::params![
                display_title,
                normalized_title,
                various_artist_id,
                release_year,
                canonical_id
            ],
        )?;
    }

    changed_track_ids.sort_unstable();
    changed_track_ids.dedup();
    Ok(changed_track_ids)
}

fn rebuild_track_search_index(connection: &Connection) -> Result<()> {
    connection.execute("DELETE FROM tracks_fts", [])?;
    connection.execute(
        "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
         SELECT
            t.id,
            t.id,
            t.title,
            TRIM(COALESCE(a.name, '') || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
            COALESCE(al.title, ''),
            COALESCE((SELECT group_concat(g.name, ' ')
                      FROM track_genres tg
                      JOIN genres g ON g.id = tg.genre_id
                      WHERE tg.track_id = t.id), '')
         FROM tracks t
         LEFT JOIN artists a ON a.id = t.artist_id
         LEFT JOIN albums al ON al.id = t.album_id
         LEFT JOIN artists aa ON aa.id = al.artist_id",
        [],
    )?;
    Ok(())
}

fn rebuild_track_search_index_with_credits(connection: &Connection) -> Result<()> {
    connection.execute("DELETE FROM tracks_fts", [])?;
    connection.execute(
        "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
         SELECT
            t.id,
            t.id,
            t.title,
            TRIM(COALESCE(
                (SELECT group_concat(credit_name, ' ')
                 FROM (
                    SELECT credited_artist.name AS credit_name
                    FROM track_artists ta
                    JOIN artists credited_artist ON credited_artist.id = ta.artist_id
                    WHERE ta.track_id = t.id
                    ORDER BY ta.position
                 )),
                a.name,
                ''
            ) || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
            COALESCE(al.title, ''),
            COALESCE((SELECT group_concat(g.name, ' ')
                      FROM track_genres tg
                      JOIN genres g ON g.id = tg.genre_id
                      WHERE tg.track_id = t.id), '')
         FROM tracks t
         LEFT JOIN artists a ON a.id = t.artist_id
         LEFT JOIN albums al ON al.id = t.album_id
         LEFT JOIN artists aa ON aa.id = al.artist_id",
        [],
    )?;
    Ok(())
}

fn refresh_track_search_index_entry_with_credits(
    connection: &Connection,
    track_id: i64,
) -> Result<()> {
    let entry = query_row_cached(connection,
            "SELECT
                t.title,
                TRIM(COALESCE(
                    (SELECT group_concat(credit_name, ' ')
                     FROM (
                        SELECT credited_artist.name AS credit_name
                        FROM track_artists ta
                        JOIN artists credited_artist ON credited_artist.id = ta.artist_id
                        WHERE ta.track_id = t.id
                        ORDER BY ta.position
                     )),
                    a.name,
                    ''
                ) || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                COALESCE(al.title, ''),
                COALESCE((SELECT group_concat(g.name, ' ')
                          FROM track_genres tg
                          JOIN genres g ON g.id = tg.genre_id
                          WHERE tg.track_id = t.id), '')
             FROM tracks t
             LEFT JOIN artists a ON a.id = t.artist_id
             LEFT JOIN albums al ON al.id = t.album_id
             LEFT JOIN artists aa ON aa.id = al.artist_id
             WHERE t.id = ?1",
            [track_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;

    if let Some((title, artist, album, genres)) = entry {
        execute_cached(
            connection,
            "DELETE FROM tracks_fts WHERE rowid = ?1",
            [track_id],
        )?;
        execute_cached(
            connection,
            "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
             VALUES (?1, ?1, ?2, ?3, ?4, ?5)",
            params![track_id, title, artist, album, genres],
        )?;
    }
    Ok(())
}

fn refresh_track_search_index_entries_with_credits(
    connection: &Connection,
    track_ids: &[i64],
) -> Result<()> {
    for chunk in track_ids.chunks(400) {
        let placeholders = (1..=chunk.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let delete_sql = format!("DELETE FROM tracks_fts WHERE rowid IN ({placeholders})");
        connection.execute(&delete_sql, params_from_iter(chunk.iter()))?;

        let insert_sql = format!(
            "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
             SELECT
                t.id,
                t.id,
                t.title,
                TRIM(COALESCE(
                    (SELECT group_concat(credit_name, ' ')
                     FROM (
                        SELECT credited_artist.name AS credit_name
                        FROM track_artists ta
                        JOIN artists credited_artist ON credited_artist.id = ta.artist_id
                        WHERE ta.track_id = t.id
                        ORDER BY ta.position
                     )),
                    a.name,
                    ''
                ) || CASE WHEN aa.name IS NOT NULL AND (a.name IS NULL OR aa.name <> a.name) THEN ' ' || aa.name ELSE '' END),
                COALESCE(al.title, ''),
                COALESCE((SELECT group_concat(g.name, ' ')
                          FROM track_genres tg
                          JOIN genres g ON g.id = tg.genre_id
                          WHERE tg.track_id = t.id), '')
             FROM tracks t
             LEFT JOIN artists a ON a.id = t.artist_id
             LEFT JOIN albums al ON al.id = t.album_id
             LEFT JOIN artists aa ON aa.id = al.artist_id
             WHERE t.id IN ({placeholders})"
        );
        connection.execute(&insert_sql, params_from_iter(chunk.iter()))?;
    }
    Ok(())
}

fn prefix_match_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|term| format!("\"{}\"*", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn directory_prefix(path: &str) -> String {
    let mut prefix = path.to_owned();
    if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
        prefix.push(std::path::MAIN_SEPARATOR);
    }
    prefix
}

fn count_rows(connection: &Connection, table: &str) -> Result<i64> {
    let query = match table {
        "tracks" => "SELECT COUNT(*) FROM tracks",
        "artists" => "SELECT COUNT(*) FROM (
            SELECT artist_id FROM tracks WHERE artist_id IS NOT NULL
            UNION
            SELECT artist_id FROM track_artists
            UNION
            SELECT al.artist_id FROM albums al JOIN tracks t ON t.album_id = al.id WHERE al.artist_id IS NOT NULL
        )",
        "albums" => "SELECT COUNT(DISTINCT album_id) FROM tracks WHERE album_id IS NOT NULL",
        "genres" => "SELECT COUNT(DISTINCT genre_id) FROM track_genres",
        _ => bail!("Unsupported library table"),
    };
    connection
        .query_row(query, [], |row| row.get(0))
        .with_context(|| format!("Failed to count {table}"))
}

fn list_entities_with_params<P: rusqlite::Params>(
    connection: &Connection,
    query: &str,
    params: P,
) -> Result<Vec<LibraryEntity>> {
    let mut statement = connection.prepare(query)?;
    statement
        .query_map(params, |row| {
            Ok(LibraryEntity {
                id: row.get(0)?,
                name: row.get(1)?,
                track_count: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("Failed to list music library entries")
}

fn select_diverse_album_ids(candidates: &[(i64, Option<i64>)]) -> Vec<i64> {
    let mut selected = Vec::with_capacity(COLLECTION_ARTWORK_ALBUM_LIMIT);
    let mut selected_albums = HashSet::new();
    let mut selected_artists = HashSet::new();

    for (album_id, artist_id) in candidates {
        if selected.len() == COLLECTION_ARTWORK_ALBUM_LIMIT {
            break;
        }
        let Some(artist_id) = artist_id else {
            continue;
        };
        if !selected_artists.contains(artist_id) && selected_albums.insert(*album_id) {
            selected_artists.insert(*artist_id);
            selected.push(*album_id);
        }
    }

    for (album_id, _) in candidates {
        if selected.len() == COLLECTION_ARTWORK_ALBUM_LIMIT {
            break;
        }
        if selected_albums.insert(*album_id) {
            selected.push(*album_id);
        }
    }

    selected
}

fn finish_track_page(
    mut rows: Vec<(LibraryTrack, TrackPageCursor)>,
    limit: usize,
) -> LibraryTrackPage {
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        rows.last().map(|(_, cursor)| cursor.clone())
    } else {
        None
    };
    LibraryTrackPage {
        tracks: rows.into_iter().map(|(track, _)| track).collect(),
        next_cursor,
    }
}

fn map_library_track(row: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryTrack> {
    let genres: Option<String> = row.get(8)?;
    Ok(LibraryTrack {
        id: row.get(0)?,
        file_path: row.get(1)?,
        title: row.get(2)?,
        artist: row.get(3)?,
        album: row.get(4)?,
        duration_ms: row.get(5)?,
        sample_rate: row
            .get::<_, Option<i64>>(6)?
            .and_then(|value| u32::try_from(value).ok()),
        channels: row
            .get::<_, Option<i64>>(7)?
            .and_then(|value| u32::try_from(value).ok()),
        disc_number: row
            .get::<_, Option<i64>>(9)?
            .and_then(|value| u32::try_from(value).ok()),
        track_number: row
            .get::<_, Option<i64>>(10)?
            .and_then(|value| u32::try_from(value).ok()),
        release_year: row.get(11)?,
        file_size_bytes: row
            .get::<_, Option<i64>>(12)?
            .and_then(|value| u64::try_from(value).ok()),
        codec: row.get(13)?,
        bit_depth: row
            .get::<_, Option<i64>>(14)?
            .and_then(|value| u32::try_from(value).ok()),
        genres: genres
            .map(|value| value.split(", ").map(str::to_owned).collect())
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use anyhow::Result;
    use rusqlite::{Connection, OptionalExtension, params};
    use tempfile::tempdir;

    use super::{
        DATABASE_SCHEMA_VERSION, Database, LIBRARY_SCAN_BATCH_SIZE, LibraryTrack, ScannedTrack,
        TRACK_SELECT, cleanup_orphan_collections, clear_staged_library_delta_removed_tracks,
        delete_staged_library_tracks, merge_compilation_albums, normalize_album_title,
        normalize_artist_name, path_to_database_key, prepare_staged_library_track_deletion,
        refresh_track_search_index_entries_with_credits, stage_library_delta_removed_tracks,
    };

    #[test]
    fn database_path_keys_round_trip_non_utf8_and_control_characters() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let paths = [
            PathBuf::from("/music/100% Club/track.flac"),
            PathBuf::from("/music/line\nbreak/track\tname.flac"),
            PathBuf::from(OsString::from_vec(b"/music/album-\xff.flac".to_vec())),
        ];

        for path in paths {
            let encoded = super::path_to_database_key(&path);
            assert!(!encoded.contains('\n'));
            assert!(!encoded.contains('\t'));
            assert_eq!(super::path_from_database_key(&encoded), path);
        }
    }

    #[test]
    fn migrates_legacy_path_keys_without_transient_unique_collisions() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let first = PathBuf::from("/music/100% Club/track.flac");
        let second = PathBuf::from("/music/100%25 Club/track.flac");

        let mut database = Database::open(&database_path)?;
        let first_id = database.index_track(&sample_track(first.clone(), "First"))?;
        let second_id = database.index_track(&sample_track(second.clone(), "Second"))?;
        database.add_standalone_library_file(&first, 1)?;
        let first_legacy = first.to_string_lossy().into_owned();
        let second_legacy = second.to_string_lossy().into_owned();
        database.connection.execute(
            "UPDATE tracks SET file_path = ?1 WHERE id = ?2",
            params![first_legacy.clone(), first_id],
        )?;
        database.connection.execute(
            "UPDATE tracks SET file_path = ?1 WHERE id = ?2",
            params![second_legacy.clone(), second_id],
        )?;
        database.connection.execute(
            "INSERT INTO library_exclusions (file_path) VALUES (?1)",
            [second_legacy],
        )?;
        database.connection.execute(
            "INSERT INTO library_directories (path, modified_at_unix_ns) VALUES (?1, ?2)",
            params!["/music", 1_i64],
        )?;
        database.connection.execute(
            "INSERT INTO library_roots (path) VALUES (?1)",
            ["/music/100%"],
        )?;
        database.connection.execute(
            "DELETE FROM schema_migrations WHERE version IN (18, 19)",
            [],
        )?;
        database
            .connection
            .pragma_update(None, "user_version", 17_i64)?;
        drop(database);

        let migrated = Database::open(&database_path)?;
        assert_eq!(migrated.schema_version()?, DATABASE_SCHEMA_VERSION);
        assert_eq!(migrated.track_path_by_id(first_id)?, Some(first.clone()));
        assert_eq!(migrated.track_path_by_id(second_id)?, Some(second.clone()));
        assert_eq!(
            migrated.standalone_library_files()?,
            vec![(first.clone(), 1)]
        );
        assert!(migrated.is_path_excluded(&second)?);
        assert_ne!(
            super::path_to_database_key(&first),
            super::path_to_database_key(&second)
        );
        let directory_count: i64 = migrated.connection.query_row(
            "SELECT COUNT(*) FROM library_directories",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(directory_count, 0);
        let stored_root: String =
            migrated
                .connection
                .query_row("SELECT path FROM library_roots LIMIT 1", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(
            stored_root,
            super::path_to_database_key(Path::new("/music/100%"))
        );
        Ok(())
    }

    fn sample_track(path: PathBuf, title: &str) -> ScannedTrack {
        ScannedTrack {
            path,
            title: title.to_owned(),
            artist: Some("Neyva Artist".to_owned()),
            additional_artists: Vec::new(),
            album_artist: Some("Neyva Album Artist".to_owned()),
            album: Some("Neyva Album".to_owned()),
            release_year: Some(2024),
            genres: vec!["Electronic".to_owned(), "Ambient".to_owned()],
            disc_number: Some(1),
            track_number: Some(1),
            duration_ms: Some(120_000),
            sample_rate: Some(48_000),
            channels: Some(2),
            codec: Some("FLAC".to_owned()),
            bit_depth: Some(24),
            file_size_bytes: 1_024,
            modified_at_unix_ns: Some(1_700_000_000_000_000_000),
        }
    }

    #[test]
    fn loads_now_playing_metadata_from_the_database_for_unchanged_files() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("cached-track.flac");
        std::fs::write(&path, b"cached track data")?;
        let file_metadata = std::fs::metadata(&path)?;
        let modified_at_unix_ns = file_metadata.modified().ok().and_then(|modified| {
            modified.duration_since(UNIX_EPOCH).map_or_else(
                |error| {
                    i64::try_from(error.duration().as_nanos())
                        .ok()
                        .map(|value| -value)
                },
                |duration| i64::try_from(duration.as_nanos()).ok(),
            )
        });
        let mut track = sample_track(path.clone(), "Cached track");
        track.artist = Some("Main artist".to_owned());
        track.additional_artists = vec!["Featured artist".to_owned()];
        track.album_artist = Some("Album artist".to_owned());
        track.file_size_bytes = file_metadata.len();
        track.modified_at_unix_ns = modified_at_unix_ns;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        database.index_track(&track)?;

        let cached = database
            .track_metadata_by_path(&path)?
            .expect("unchanged indexed track should reuse its metadata");
        assert_eq!(cached.title, "Cached track");
        assert_eq!(cached.artist.as_deref(), Some("Main artist"));
        assert_eq!(
            cached.additional_artists,
            vec!["Featured artist".to_owned()]
        );
        assert_eq!(cached.album_artist.as_deref(), Some("Album artist"));
        assert_eq!(cached.album.as_deref(), Some("Neyva Album"));
        assert_eq!(cached.release_year, Some(2024));
        assert_eq!(
            cached.genres,
            vec!["Ambient".to_owned(), "Electronic".to_owned()]
        );
        assert_eq!(cached.duration_ms, Some(120_000));

        let read_only_database =
            Database::open_read_only(&directory.path().join("library.sqlite3"))?;
        let read_only_cached = read_only_database
            .track_metadata_by_path(&path)?
            .expect("read-only playback connection should reuse cached metadata");
        assert_eq!(read_only_cached, cached);

        std::fs::write(&path, b"updated track data with another size")?;
        assert!(database.track_metadata_by_path(&path)?.is_none());
        assert!(read_only_database.track_metadata_by_path(&path)?.is_none());
        Ok(())
    }

    fn index_collection_artwork_track(
        database: &mut Database,
        directory: &Path,
        artist: &str,
        album: &str,
        genre: &str,
    ) -> Result<(i64, i64)> {
        let file_name = format!("{}.flac", album.replace(' ', "_"));
        let mut track = sample_track(directory.join(file_name), album);
        track.artist = Some(artist.to_owned());
        track.album_artist = Some(artist.to_owned());
        track.album = Some(album.to_owned());
        track.genres = vec![genre.to_owned()];
        let track_id = database.index_track(&track)?;
        let album_id = database.connection.query_row(
            "SELECT id FROM albums WHERE title = ?1",
            [album],
            |row| row.get(0),
        )?;
        Ok((track_id, album_id))
    }

    #[test]
    fn collection_artwork_prefers_distinct_artists_for_genres_and_playlists() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let playlist_id = database.create_playlist("Diverse Mix")?;
        let albums = [
            ("Artist A", "Album 01"),
            ("Artist A", "Album 02"),
            ("Artist B", "Album 03"),
            ("Artist C", "Album 04"),
            ("Artist D", "Album 05"),
        ];
        let mut album_ids = Vec::new();

        for (artist, album) in albums {
            let (track_id, album_id) = index_collection_artwork_track(
                &mut database,
                directory.path(),
                artist,
                album,
                "Diverse",
            )?;
            database.add_track_to_playlist(playlist_id, track_id)?;
            album_ids.push(album_id);
        }

        let genre_id: i64 = database.connection.query_row(
            "SELECT id FROM genres WHERE name = 'Diverse'",
            [],
            |row| row.get(0),
        )?;
        let expected = vec![album_ids[0], album_ids[2], album_ids[3], album_ids[4]];
        let genre_artwork = database.genre_artwork_paths(genre_id)?;
        let playlist_artwork = database.playlist_artwork_paths(playlist_id)?;

        assert_eq!(
            genre_artwork.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            playlist_artwork
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(genre_artwork.iter().all(|(_, paths)| paths.len() == 1));
        assert!(playlist_artwork.iter().all(|(_, paths)| paths.len() == 1));
        Ok(())
    }

    #[test]
    fn collection_artwork_falls_back_to_more_albums_from_one_artist() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let playlist_id = database.create_playlist("Solo Mix")?;
        let mut expected = Vec::new();

        for number in 1..=4 {
            let album = format!("Solo Album {number}");
            let (track_id, album_id) = index_collection_artwork_track(
                &mut database,
                directory.path(),
                "Solo Artist",
                &album,
                "Solo",
            )?;
            database.add_track_to_playlist(playlist_id, track_id)?;
            expected.push(album_id);
        }

        let genre_id: i64 = database.connection.query_row(
            "SELECT id FROM genres WHERE name = 'Solo'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            database
                .genre_artwork_paths(genre_id)?
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            database
                .playlist_artwork_paths(playlist_id)?
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            expected
        );
        Ok(())
    }

    #[test]
    fn stores_zero_disc_and_track_numbers_as_unknown_values() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("zero-number.flac");
        let mut track = sample_track(path, "Zero Number");
        track.disc_number = Some(0);
        track.track_number = Some(0);

        let id = database.index_track(&track)?;
        let numbers: (Option<i64>, Option<i64>) = database.connection.query_row(
            "SELECT disc_number, track_number FROM tracks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        assert_eq!(numbers, (None, None));
        Ok(())
    }

    #[test]
    fn stores_multiple_track_artist_credits_without_splitting_the_soundtrack_album() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;

        for index in 0..3 {
            let mut track = sample_track(
                directory.path().join(format!("soundtrack-{index}.flac")),
                &format!("Soundtrack Track {index}"),
            );
            track.artist = Some(format!("Composer {index}"));
            track.additional_artists = vec![format!("Performer {index}")];
            track.album_artist = Some("Film Score Collective".to_owned());
            track.album = Some("Game Original Soundtrack".to_owned());
            track.track_number = Some(index + 1);
            database.index_track(&track)?;
        }

        let albums = database.list_albums_with_artwork()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Game Original Soundtrack");
        assert_eq!(albums[0].artist, "Film Score Collective");
        assert_eq!(albums[0].track_count, 3);

        let artists = database.list_artists()?;
        assert!(artists.iter().any(|artist| artist.name == "Composer 1"));
        assert!(artists.iter().any(|artist| artist.name == "Performer 1"));
        let performer_id = artists
            .iter()
            .find(|artist| artist.name == "Performer 1")
            .unwrap()
            .id;
        let performer_tracks = database.tracks_by_artist(performer_id, 10, 0)?;
        assert_eq!(performer_tracks.len(), 1);
        assert_eq!(performer_tracks[0].title, "Soundtrack Track 1");
        assert_eq!(
            performer_tracks[0].artist.as_deref(),
            Some("Composer 1, Performer 1")
        );
        assert_eq!(database.search_tracks("Performer 2", 10, 0)?.len(), 1);
        Ok(())
    }

    #[test]
    fn normalizes_artist_case_without_collapsing_album_editions() {
        assert_eq!(normalize_artist_name("ADELE"), "adele");
        assert_eq!(normalize_artist_name(" Adele "), "adele");
        assert_eq!(normalize_artist_name("adele"), "adele");
        for (plain, decorated) in [
            ("Lukasz", "Łukasz"),
            ("Beyonce", "Beyoncé"),
            ("Bjork", "Björk"),
            ("Motley Crue", "Mötley Crüe"),
            ("Sigur Ros", "Sigur Rós"),
            ("Strasse", "Straße"),
            ("Soren", "Søren"),
            ("Aether", "Æther"),
            ("Oeuvre", "Œuvre"),
            ("Cafe\u{301}", "Café"),
        ] {
            assert_eq!(
                normalize_artist_name(plain),
                normalize_artist_name(decorated),
                "{plain} / {decorated}"
            );
        }
        assert_eq!(normalize_artist_name("ＦＯＯ"), "foo");
        assert_eq!(normalize_artist_name("Москва"), "москва");

        assert_eq!(normalize_album_title(" Paradise "), "paradise");
        assert_eq!(normalize_album_title("PARADISE"), "paradise");
        assert_eq!(normalize_album_title("The Paradise"), "the paradise");
        assert_eq!(
            normalize_album_title("Paradise (Deluxe edition)"),
            "paradise (deluxe edition)"
        );
        assert_eq!(
            normalize_album_title("Paradise (Remastered)"),
            "paradise (remastered)"
        );
        assert_eq!(
            normalize_album_title("Paradise (Special Edition)"),
            "paradise (special edition)"
        );
        assert_eq!(
            normalize_album_title("Paradise - Deluxe Edition"),
            "paradise - deluxe edition"
        );
        assert_eq!(
            normalize_album_title("Paradise Deluxe Edition"),
            "paradise deluxe edition"
        );
        assert_eq!(
            normalize_album_title("Paradise 2011 Remastered"),
            "paradise 2011 remastered"
        );
        assert_eq!(
            normalize_album_title("Paradise [2011 Remastered]"),
            "paradise [2011 remastered]"
        );
        assert_ne!(
            normalize_album_title("Paradise (Live)"),
            normalize_album_title("Paradise")
        );

        assert_eq!(
            normalize_album_title("Born To Die Paradise Edition"),
            "born to die paradise edition"
        );
        assert_eq!(
            normalize_album_title("Born To Die The Paradise Edition"),
            "born to die the paradise edition"
        );
        assert_eq!(
            normalize_album_title("Born To Die: The Paradise Edition"),
            "born to die: the paradise edition"
        );
        assert_eq!(
            normalize_album_title("Born To Die (The Paradise Edition)"),
            "born to die (the paradise edition)"
        );

        assert_eq!(normalize_artist_name("Various"), "various artists");
        assert_eq!(normalize_artist_name("Various Artist"), "various artists");
        assert_eq!(normalize_artist_name("Various Artists"), "various artists");
    }

    #[test]
    fn indexing_accent_variants_reuses_artist_identity_and_keeps_native_spelling() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;

        let mut plain = sample_track(directory.path().join("plain.flac"), "Plain");
        plain.artist = Some("Beyonce".to_owned());
        plain.album_artist = Some("Beyonce".to_owned());
        plain.album = Some("Plain Album".to_owned());
        database.index_track(&plain)?;

        let mut decorated = sample_track(directory.path().join("decorated.flac"), "Decorated");
        decorated.artist = Some("Beyoncé".to_owned());
        decorated.album_artist = Some("Beyoncé".to_owned());
        decorated.album = Some("Decorated Album".to_owned());
        database.index_track(&decorated)?;

        let artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM artists WHERE normalized_name = 'beyonce'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(artist_count, 1);
        let artist_name: String = database.connection.query_row(
            "SELECT name FROM artists WHERE normalized_name = 'beyonce'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(artist_name, "Beyoncé");
        Ok(())
    }

    #[test]
    fn keeps_case_and_edition_variants_as_separate_albums() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let variants = [
            ("ADELE", "ADELE", "The Paradise"),
            ("adele", "Adele", "Paradise (Deluxe edition)"),
            ("Adele", "adele", "Paradise (Remastered)"),
            ("Adele", "Adele", "Paradise (Special Edition)"),
        ];

        for (index, (artist, album_artist, album)) in variants.into_iter().enumerate() {
            let mut track = sample_track(
                directory.path().join(format!("variant-{index}.flac")),
                &format!("Track {index}"),
            );
            track.artist = Some(artist.to_owned());
            track.album_artist = Some(album_artist.to_owned());
            track.album = Some(album.to_owned());
            database.index_track(&track)?;
        }

        let artists = database.list_artists()?;
        let albums = database.list_albums()?;
        assert_eq!(artists.len(), 1);
        assert_eq!(albums.len(), 4);
        assert_eq!(
            albums
                .iter()
                .map(|album| album.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Paradise (Deluxe edition)",
                "Paradise (Remastered)",
                "Paradise (Special Edition)",
                "The Paradise",
            ]
        );
        assert!(albums.iter().all(|album| album.track_count == 1));
        Ok(())
    }

    #[test]
    fn keeps_born_to_die_paradise_editions_separate() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let variants = [
            "Born To Die",
            "Born To Die Paradise Edition",
            "Born To Die The Paradise Edition",
            "Born To Die: The Paradise Edition",
            "Born To Die (The Paradise Edition)",
        ];

        for (index, album) in variants.into_iter().enumerate() {
            let mut track = sample_track(
                directory.path().join(format!("born-to-die-{index}.flac")),
                &format!("Track {index}"),
            );
            track.artist = Some("Lana Del Rey".to_owned());
            track.album_artist = Some("Lana Del Rey".to_owned());
            track.album = Some(album.to_owned());
            track.track_number = Some(index as u32 + 1);
            database.index_track(&track)?;
        }

        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 5);
        assert!(albums.iter().all(|album| album.track_count == 1));
        for variant in variants {
            assert!(albums.iter().any(|album| album.name == variant));
        }
        Ok(())
    }

    #[test]
    fn groups_various_artist_aliases_into_one_album() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let aliases = ["Various", "Various Artist", "Various Artists"];

        for (index, alias) in aliases.into_iter().enumerate() {
            let mut track = sample_track(
                directory.path().join(format!("various-alias-{index}.flac")),
                &format!("Track {index}"),
            );
            track.artist = Some(format!("Compilation Performer {index}"));
            track.album_artist = Some(alias.to_owned());
            track.album = Some("Soundtrack Collection".to_owned());
            track.track_number = Some(index as u32 + 1);
            database.index_track(&track)?;
        }

        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].track_count, 3);
        let album_artist: String = database.connection.query_row(
            "SELECT a.name FROM albums al JOIN artists a ON a.id = al.artist_id WHERE al.id = ?1",
            [albums[0].id],
            |row| row.get(0),
        )?;
        assert_eq!(album_artist, "Various Artists");
        assert_eq!(
            database.list_albums_with_artwork()?[0].artist,
            "Various Artists"
        );
        Ok(())
    }

    #[test]
    fn merges_split_compilations_without_album_artist_tags() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut tracks = Vec::new();

        for index in 0..6 {
            let mut track = sample_track(
                directory
                    .path()
                    .join(format!("split-compilation-{index}.flac")),
                &format!("Compilation Track {index}"),
            );
            track.artist = Some(format!("Compilation Performer {}", index % 3));
            track.album_artist = None;
            track.album = Some("Electronic Selection".to_owned());
            track.release_year = Some(2022);
            track.track_number = Some(index + 1);
            tracks.push(track);
        }

        database.apply_library_delta(&tracks, &[])?;

        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].track_count, 6);
        assert_eq!(database.search_tracks("Various", 20, 0)?.len(), 6);
        let album_artist: String = database.connection.query_row(
            "SELECT a.name FROM albums al JOIN artists a ON a.id = al.artist_id WHERE al.id = ?1",
            [albums[0].id],
            |row| row.get(0),
        )?;
        assert_eq!(album_artist, "Various Artists");
        assert_eq!(database.tracks_by_album(albums[0].id, 20, 0)?.len(), 6);
        Ok(())
    }

    #[test]
    fn merges_split_soundtrack_albums_with_multiple_track_artist_credits() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut tracks = Vec::new();

        for index in 0..4 {
            let mut track = sample_track(
                directory
                    .path()
                    .join(format!("multi-credit-split-{index}.flac")),
                &format!("Score Track {index}"),
            );
            track.artist = Some(if index % 2 == 0 {
                "Composer A".to_owned()
            } else {
                "Composer B".to_owned()
            });
            track.additional_artists = vec![if index % 2 == 0 {
                "Composer B".to_owned()
            } else {
                "Composer A".to_owned()
            }];
            track.album_artist = None;
            track.album = Some("Film Original Soundtrack".to_owned());
            track.release_year = Some(2024);
            track.track_number = Some(index + 1);
            tracks.push(track);
        }

        database.apply_library_delta(&tracks, &[])?;

        let albums = database.list_albums_with_artwork()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Film Original Soundtrack");
        assert_eq!(albums[0].artist, "Various Artists");
        assert_eq!(albums[0].track_count, 4);

        let composer_b = database
            .list_artists()?
            .into_iter()
            .find(|artist| artist.name == "Composer B")
            .unwrap();
        let composer_tracks = database.tracks_by_artist(composer_b.id, 10, 0)?;
        assert_eq!(composer_tracks.len(), 4);
        assert!(composer_tracks.iter().all(|track| {
            track.artist.as_deref().is_some_and(|credit| {
                credit.contains("Composer A") && credit.contains("Composer B")
            })
        }));
        Ok(())
    }

    #[test]
    fn merges_compilations_with_mixed_album_artist_tags() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut tracks = Vec::new();

        for index in 0..6 {
            let mut track = sample_track(
                directory
                    .path()
                    .join(format!("mixed-compilation-{index}.flac")),
                &format!("Mixed Track {index}"),
            );
            track.artist = Some(format!("Mixed Performer {index}"));
            track.album_artist = if index % 2 == 0 {
                Some("Various Artists".to_owned())
            } else {
                None
            };
            track.album = Some("Mixed Compilation".to_owned());
            track.release_year = if index % 2 == 0 { Some(2023) } else { None };
            track.track_number = Some(index + 1);
            tracks.push(track);
        }

        database.apply_library_delta(&tracks, &[])?;

        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].track_count, 6);
        let album_artist: String = database.connection.query_row(
            "SELECT a.name FROM albums al JOIN artists a ON a.id = al.artist_id WHERE al.id = ?1",
            [albums[0].id],
            |row| row.get(0),
        )?;
        assert_eq!(album_artist, "Various Artists");
        Ok(())
    }

    #[test]
    fn keeps_same_titled_albums_by_different_artists_separate() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut tracks = Vec::new();

        for artist_index in 0..3 {
            for track_number in 1..=2 {
                let mut track = sample_track(
                    directory
                        .path()
                        .join(format!("separate-{artist_index}-{track_number}.flac")),
                    &format!("Track {track_number}"),
                );
                track.artist = Some(format!("Solo Artist {artist_index}"));
                track.album_artist = None;
                track.album = Some("Greatest Hits".to_owned());
                track.release_year = Some(2020);
                track.track_number = Some(track_number);
                tracks.push(track);
            }
        }

        database.apply_library_delta(&tracks, &[])?;

        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 3);
        assert!(albums.iter().all(|album| album.track_count == 2));
        Ok(())
    }

    #[test]
    fn migration_merges_existing_artist_and_album_variants() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("version-three.sqlite3");
        let connection = rusqlite::Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE artists (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                sort_name TEXT,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE albums (
                id INTEGER PRIMARY KEY,
                title TEXT NOT NULL,
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                release_year INTEGER,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(title, artist_id)
             );
             CREATE TABLE tracks (
                id INTEGER PRIMARY KEY,
                file_path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL DEFAULT '',
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                album_id INTEGER REFERENCES albums(id) ON DELETE SET NULL
             );
             CREATE TABLE playlists (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE playlist_tracks (
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                position INTEGER NOT NULL CHECK (position >= 0),
                PRIMARY KEY (playlist_id, track_id),
                UNIQUE (playlist_id, position)
             );
             CREATE TABLE genres (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL UNIQUE
             );
             CREATE TABLE track_genres (
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                genre_id INTEGER NOT NULL REFERENCES genres(id) ON DELETE CASCADE,
                PRIMARY KEY(track_id, genre_id)
             );
             CREATE VIRTUAL TABLE tracks_fts USING fts5(
                track_id UNINDEXED, title, artist, album, genres
             );
             INSERT INTO schema_migrations(version) VALUES (1), (2), (3);
             INSERT INTO artists(id, name) VALUES (1, 'ADELE'), (2, 'adele'), (3, 'Adele');
             INSERT INTO albums(id, title, artist_id, release_year)
                VALUES
                    (1, 'Paradise', 1, 2011),
                    (2, 'The Paradise (Deluxe Edition)', 2, 2011),
                    (3, 'Paradise (Special Edition)', 3, 2011);
             INSERT INTO tracks(id, file_path, title, artist_id, album_id)
                VALUES
                    (1, '/music/one.flac', 'One', 1, 1),
                    (2, '/music/two.flac', 'Two', 2, 2),
                    (3, '/music/three.flac', 'Three', 3, 3);
             PRAGMA user_version = 3;",
        )?;
        drop(connection);

        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);

        let artist_count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM artists", [], |row| row.get(0))?;
        assert_eq!(artist_count, 1);
        let artist_name: String =
            database
                .connection
                .query_row("SELECT name FROM artists", [], |row| row.get(0))?;
        assert_eq!(artist_name, "Adele");

        let album_count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM albums", [], |row| row.get(0))?;
        assert_eq!(album_count, 3);
        let album_titles = database
            .connection
            .prepare("SELECT title FROM albums ORDER BY title COLLATE NEYVA_NOCASE")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            album_titles,
            vec![
                "Paradise".to_owned(),
                "Paradise (Special Edition)".to_owned(),
                "The Paradise (Deluxe Edition)".to_owned(),
            ]
        );

        let linked_album_count: i64 = database.connection.query_row(
            "SELECT COUNT(DISTINCT album_id) FROM tracks",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(linked_album_count, 3);
        let linked_artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(DISTINCT artist_id) FROM tracks",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(linked_artist_count, 1);
        let indexed_tracks: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM tracks_fts", [], |row| row.get(0))?;
        assert_eq!(indexed_tracks, 3);
        let searchable_artist_tracks: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH 'Adele'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(searchable_artist_tracks, 3);
        let searchable_album_tracks: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH 'Paradise'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(searchable_album_tracks, 3);
        Ok(())
    }

    #[test]
    fn migration_merges_unicode_artist_aliases_and_preserves_track_credits() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("unicode-artist-identity.sqlite3");
        let (first_artist_id, duplicate_artist_id, other_artist_id) = {
            let database = Database::open(&path)?;
            let connection = &database.connection;

            connection.execute(
                "INSERT INTO artists (name, normalized_name) VALUES (?1, ?2)",
                params!["Beyonce", "beyonce"],
            )?;
            let first_artist_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO artists (name, normalized_name) VALUES (?1, ?2)",
                params!["Beyoncé", "beyoncé"],
            )?;
            let duplicate_artist_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO artists (name, normalized_name) VALUES (?1, ?2)",
                params!["Featured Artist", "featured artist"],
            )?;
            let other_artist_id = connection.last_insert_rowid();

            connection.execute(
                "INSERT INTO albums (title, artist_id, release_year, normalized_title)
                 VALUES ('Greatest Hits', ?1, 2020, 'greatest hits')",
                [first_artist_id],
            )?;
            let first_album_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO albums (title, artist_id, release_year, normalized_title)
                 VALUES ('Greatest Hits', ?1, 2020, 'greatest hits')",
                [duplicate_artist_id],
            )?;
            let duplicate_album_id = connection.last_insert_rowid();

            connection.execute(
                "INSERT INTO tracks (file_path, title, artist_id, album_id)
                 VALUES ('/music/one.flac', 'One', ?1, ?2)",
                params![first_artist_id, first_album_id],
            )?;
            let first_track_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO tracks (file_path, title, artist_id, album_id)
                 VALUES ('/music/two.flac', 'Two', ?1, ?2)",
                params![duplicate_artist_id, duplicate_album_id],
            )?;
            let second_track_id = connection.last_insert_rowid();

            connection.execute(
                "INSERT INTO track_artists (track_id, artist_id, position)
                 VALUES (?1, ?2, 0), (?1, ?3, 1), (?1, ?4, 2)",
                params![
                    first_track_id,
                    first_artist_id,
                    duplicate_artist_id,
                    other_artist_id
                ],
            )?;
            connection.execute(
                "INSERT INTO track_artists (track_id, artist_id, position)
                 VALUES (?1, ?2, 0)",
                params![second_track_id, duplicate_artist_id],
            )?;

            connection.execute("DELETE FROM schema_migrations WHERE version = 19", [])?;
            connection.pragma_update(None, "user_version", 18_i64)?;
            (first_artist_id, duplicate_artist_id, other_artist_id)
        };

        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);

        let canonical_name: String = database.connection.query_row(
            "SELECT name FROM artists WHERE id = ?1",
            [first_artist_id],
            |row| row.get(0),
        )?;
        assert_eq!(canonical_name, "Beyoncé");
        let duplicate_artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM artists WHERE id = ?1",
            [duplicate_artist_id],
            |row| row.get(0),
        )?;
        assert_eq!(duplicate_artist_count, 0);
        let other_artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM artists WHERE id = ?1",
            [other_artist_id],
            |row| row.get(0),
        )?;
        assert_eq!(other_artist_count, 1);

        let artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM artists WHERE normalized_name = 'beyonce'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(artist_count, 1);

        let album_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM albums WHERE normalized_title = 'greatest hits'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(album_count, 1);
        let album_artist_id: i64 = database.connection.query_row(
            "SELECT artist_id FROM albums WHERE normalized_title = 'greatest hits'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(album_artist_id, first_artist_id);
        let linked_album_count: i64 = database.connection.query_row(
            "SELECT COUNT(DISTINCT album_id) FROM tracks",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(linked_album_count, 1);

        let primary_artist_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks WHERE artist_id = ?1",
            [first_artist_id],
            |row| row.get(0),
        )?;
        assert_eq!(primary_artist_count, 2);

        let first_track_credit_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM track_artists WHERE track_id = 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(first_track_credit_count, 2);
        let duplicate_credit_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM track_artists WHERE artist_id = ?1",
            [duplicate_artist_id],
            |row| row.get(0),
        )?;
        assert_eq!(duplicate_credit_count, 0);
        let credits = database
            .connection
            .prepare(
                "SELECT artist.name
                 FROM track_artists AS credit
                 JOIN artists AS artist ON artist.id = credit.artist_id
                 WHERE credit.track_id = 1
                 ORDER BY credit.position",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            credits,
            vec!["Beyoncé".to_owned(), "Featured Artist".to_owned()]
        );

        let indexed_tracks: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM tracks_fts", [], |row| row.get(0))?;
        assert_eq!(indexed_tracks, 2);
        Ok(())
    }

    #[test]
    fn migration_merges_existing_split_compilation_albums() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("version-four.sqlite3");
        let connection = rusqlite::Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE artists (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                sort_name TEXT,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                normalized_name TEXT NOT NULL
             );
             CREATE TABLE albums (
                id INTEGER PRIMARY KEY,
                title TEXT NOT NULL,
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                release_year INTEGER,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                normalized_title TEXT NOT NULL
             );
             CREATE TABLE tracks (
                id INTEGER PRIMARY KEY,
                file_path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL DEFAULT '',
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                album_id INTEGER REFERENCES albums(id) ON DELETE SET NULL,
                disc_number INTEGER,
                track_number INTEGER
             );
             CREATE TABLE playlists (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE playlist_tracks (
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                position INTEGER NOT NULL CHECK (position >= 0),
                PRIMARY KEY (playlist_id, track_id),
                UNIQUE (playlist_id, position)
             );
             CREATE TABLE genres (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL UNIQUE
             );
             CREATE TABLE track_genres (
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                genre_id INTEGER NOT NULL REFERENCES genres(id) ON DELETE CASCADE,
                PRIMARY KEY(track_id, genre_id)
             );
             CREATE VIRTUAL TABLE tracks_fts USING fts5(
                track_id UNINDEXED, title, artist, album, genres
             );
             CREATE UNIQUE INDEX idx_artists_normalized_name
                ON artists(normalized_name);
             CREATE UNIQUE INDEX idx_albums_normalized_identity
                ON albums(normalized_title, IFNULL(artist_id, -1));
             INSERT INTO schema_migrations(version) VALUES (1), (2), (3), (4);
             INSERT INTO artists(id, name, normalized_name) VALUES
                (1, 'Performer A', 'performer a'),
                (2, 'Performer B', 'performer b'),
                (3, 'Performer C', 'performer c'),
                (4, 'Lana Del Rey', 'lana del rey');
             INSERT INTO albums(id, title, artist_id, release_year, normalized_title) VALUES
                (1, 'Electronic Selection', 1, 2022, 'electronic selection'),
                (2, 'Electronic Selection', 2, 2022, 'electronic selection'),
                (3, 'Electronic Selection', 3, 2022, 'electronic selection'),
                (4, 'Born To Die', 4, 2012, 'born to die'),
                (5, 'Born To Die The Paradise Edition', 4, 2012, 'born to die the paradise edition');
             INSERT INTO tracks(id, file_path, title, artist_id, album_id, disc_number, track_number) VALUES
                (1, '/music/a1.flac', 'Track 1', 1, 1, 1, 1),
                (2, '/music/b2.flac', 'Track 2', 2, 2, 1, 2),
                (3, '/music/c3.flac', 'Track 3', 3, 3, 1, 3),
                (4, '/music/a4.flac', 'Track 4', 1, 1, 1, 4),
                (5, '/music/b5.flac', 'Track 5', 2, 2, 1, 5),
                (6, '/music/c6.flac', 'Track 6', 3, 3, 1, 6),
                (7, '/music/lana1.flac', 'Born To Die', 4, 4, 1, 1),
                (8, '/music/lana2.flac', 'Blue Jeans', 4, 5, 1, 2);
             PRAGMA user_version = 4;",
        )?;
        drop(connection);

        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let albums = database.list_albums()?;
        assert_eq!(albums.len(), 3);

        let compilation = albums
            .iter()
            .find(|album| album.name == "Electronic Selection")
            .unwrap();
        assert_eq!(compilation.track_count, 6);
        let compilation_artist: String = database.connection.query_row(
            "SELECT a.name FROM albums al JOIN artists a ON a.id = al.artist_id WHERE al.id = ?1",
            [compilation.id],
            |row| row.get(0),
        )?;
        assert_eq!(compilation_artist, "Various Artists");

        let born_to_die = albums
            .iter()
            .find(|album| album.name == "Born To Die")
            .unwrap();
        assert_eq!(born_to_die.track_count, 1);
        let born_to_die_edition = albums
            .iter()
            .find(|album| album.name == "Born To Die The Paradise Edition")
            .unwrap();
        assert_eq!(born_to_die_edition.track_count, 1);
        let linked_compilation_album_count: i64 = database.connection.query_row(
            "SELECT COUNT(DISTINCT album_id) FROM tracks WHERE id BETWEEN 1 AND 6",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(linked_compilation_album_count, 1);
        let linked_born_to_die_album_count: i64 = database.connection.query_row(
            "SELECT COUNT(DISTINCT album_id) FROM tracks WHERE id IN (7, 8)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(linked_born_to_die_album_count, 2);
        let migrated_credit_count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM track_artists", [], |row| row.get(0))?;
        assert_eq!(migrated_credit_count, 8);
        let tracks_needing_metadata_refresh: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks WHERE metadata_version = 0",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tracks_needing_metadata_refresh, 8);
        Ok(())
    }

    #[test]
    fn creates_schema_and_records_all_migrations() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("neyva.sqlite3");
        let database = Database::open(&path)?;

        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let migration_count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(migration_count, DATABASE_SCHEMA_VERSION);

        let tracks_table: Option<String> = database
            .connection
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'tracks'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        assert_eq!(tracks_table.as_deref(), Some("tracks"));

        let fts_table: Option<String> = database
            .connection
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'tracks_fts'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        assert_eq!(fts_table.as_deref(), Some("tracks_fts"));
        let track_artists_table: Option<String> = database.connection.query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'track_artists'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(track_artists_table.as_deref(), Some("track_artists"));
        Ok(())
    }

    #[test]
    fn opening_database_twice_does_not_duplicate_migrations() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("neyva.sqlite3");
        {
            let first_open = Database::open(&path)?;
            assert_eq!(first_open.schema_version()?, DATABASE_SCHEMA_VERSION);
        }
        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let migration_count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(migration_count, DATABASE_SCHEMA_VERSION);
        Ok(())
    }

    #[test]
    fn migrates_a_version_one_database_without_dropping_tracks() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("legacy.sqlite3");
        let connection = rusqlite::Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             CREATE TABLE artists (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, sort_name TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             CREATE TABLE albums (id INTEGER PRIMARY KEY, title TEXT NOT NULL, artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL, release_year INTEGER, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, UNIQUE(title, artist_id));
             CREATE TABLE tracks (id INTEGER PRIMARY KEY, file_path TEXT NOT NULL UNIQUE, title TEXT NOT NULL DEFAULT '', artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL, album_id INTEGER REFERENCES albums(id) ON DELETE SET NULL, disc_number INTEGER, track_number INTEGER, duration_ms INTEGER, sample_rate INTEGER, channels INTEGER, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             CREATE TABLE playlists (id INTEGER PRIMARY KEY, name TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             CREATE TABLE playlist_tracks (playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE, track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE, position INTEGER NOT NULL CHECK(position >= 0), PRIMARY KEY(playlist_id,track_id), UNIQUE(playlist_id,position));
             INSERT INTO schema_migrations(version) VALUES(1);
             INSERT INTO tracks(file_path,title) VALUES('/music/legacy.flac','Legacy Track');
             PRAGMA user_version = 1;",
        )?;
        drop(connection);

        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let title: String = database.connection.query_row(
            "SELECT title FROM tracks WHERE file_path = '/music/legacy.flac'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(title, "Legacy Track");
        let indexed: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks_fts WHERE title MATCH 'Legacy'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(indexed, 1);
        Ok(())
    }

    #[test]
    fn migrates_a_version_two_database_to_path_exclusions() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("version-two.sqlite3");
        let connection = rusqlite::Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE artists (
                id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, sort_name TEXT,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE albums (
                id INTEGER PRIMARY KEY, title TEXT NOT NULL,
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                release_year INTEGER,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(title, artist_id)
             );
             CREATE TABLE tracks (
                id INTEGER PRIMARY KEY, file_path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL DEFAULT '',
                artist_id INTEGER REFERENCES artists(id) ON DELETE SET NULL,
                album_id INTEGER REFERENCES albums(id) ON DELETE SET NULL
             );
             CREATE TABLE playlists (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE playlist_tracks (
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                position INTEGER NOT NULL CHECK (position >= 0),
                PRIMARY KEY (playlist_id, track_id),
                UNIQUE (playlist_id, position)
             );
             CREATE TABLE genres (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
             CREATE TABLE track_genres (
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                genre_id INTEGER NOT NULL REFERENCES genres(id) ON DELETE CASCADE,
                PRIMARY KEY(track_id, genre_id)
             );
             CREATE VIRTUAL TABLE tracks_fts USING fts5(
                track_id UNINDEXED, title, artist, album, genres
             );
             INSERT INTO schema_migrations (version) VALUES (1), (2);
             PRAGMA user_version = 2;",
        )?;
        drop(connection);

        let database = Database::open(&path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let table_exists: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'library_exclusions'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(table_exists, 1);
        Ok(())
    }

    #[test]
    fn lists_album_artwork_candidates_in_disc_and_track_order() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let later_path = directory.path().join("later.flac");
        let earlier_path = directory.path().join("earlier.flac");

        let mut later = sample_track(later_path.clone(), "Later Track");
        later.track_number = Some(2);
        database.index_track(&later)?;

        let mut earlier = sample_track(earlier_path.clone(), "Earlier Track");
        earlier.track_number = Some(1);
        database.index_track(&earlier)?;

        let album_id = database.list_albums_with_artwork()?[0].id;
        assert_eq!(
            database.album_artwork_paths(album_id)?,
            vec![earlier_path, later_path]
        );
        Ok(())
    }

    #[test]
    fn searches_track_tokens_by_prefix() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        database.index_track(&sample_track(
            directory.path().join("broken.flac"),
            "Broken Signals",
        ))?;

        let short_prefix = database.search_tracks("bro", 10, 0)?;
        assert_eq!(short_prefix.len(), 1);
        assert_eq!(short_prefix[0].title, "Broken Signals");

        let multiple_prefixes = database.search_tracks("bro sig", 10, 0)?;
        assert_eq!(multiple_prefixes.len(), 1);
        assert_eq!(multiple_prefixes[0].title, "Broken Signals");
        assert!(database.search_tracks("brx", 10, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn track_search_uses_native_fts_rank_order_without_changing_page_order() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;

        for (index, title) in [
            "Search Needle",
            "Search Search Needle",
            "Search Needle Needle",
            "Search Search Needle Needle",
        ]
        .into_iter()
        .enumerate()
        {
            database.index_track(&sample_track(
                directory.path().join(format!("rank-{index}.flac")),
                title,
            ))?;
        }

        let match_query = super::prefix_match_query("search needle");
        let rank_plan = database
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT rowid FROM tracks_fts
                 WHERE tracks_fts MATCH ?1
                 ORDER BY rank
                 LIMIT 10",
            )?
            .query_map([&match_query], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(rank_plan.contains("VIRTUAL TABLE INDEX"), "{rank_plan}");
        assert!(
            !rank_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "{rank_plan}"
        );

        let expected_search_ids = database
            .connection
            .prepare(
                "SELECT rowid FROM tracks_fts
                 WHERE tracks_fts MATCH ?1
                 ORDER BY rank",
            )?
            .query_map([&match_query], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let expected_page_ids = database
            .connection
            .prepare(
                "SELECT t.id
                 FROM tracks_fts
                 JOIN tracks t ON t.id = tracks_fts.rowid
                 WHERE tracks_fts MATCH ?1
                 ORDER BY bm25(tracks_fts), t.title COLLATE NEYVA_NOCASE, t.file_path",
            )?
            .query_map([&match_query], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let search_ids = database
            .search_tracks("search needle", 10, 0)?
            .into_iter()
            .map(|track| track.id)
            .collect::<Vec<_>>();
        let page_ids = database
            .search_tracks_page("search needle", 10, None)?
            .tracks
            .into_iter()
            .map(|track| track.id)
            .collect::<Vec<_>>();

        assert_eq!(search_ids, expected_search_ids);
        assert_eq!(page_ids, expected_page_ids);
        Ok(())
    }

    #[test]
    fn rebuilds_track_search_rowids_during_schema_migration() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let track_path = directory.path().join("legacy.flac");
        let track_id;

        {
            let mut database = Database::open(&database_path)?;
            database.index_track(&sample_track(track_path.clone(), "Legacy Search Row"))?;
            track_id = database.connection.query_row(
                "SELECT id FROM tracks WHERE file_path = ?1",
                [super::path_to_database_key(&track_path)],
                |row| row.get::<_, i64>(0),
            )?;

            database.connection.execute("DELETE FROM tracks_fts", [])?;
            database.connection.execute(
                "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, genres)
                 VALUES (?1, ?2, 'Legacy Search Row', 'Legacy Artist', 'Legacy Album', 'Ambient')",
                (track_id + 10_000, track_id),
            )?;
            database.connection.execute_batch(
                "DROP INDEX idx_tracks_title_file_path;
                 DROP INDEX idx_artists_name;
                 DROP INDEX idx_albums_title;
                 DROP INDEX idx_genres_name;
                 DROP INDEX idx_playlist_tracks_track_id;
                 DROP TABLE collection_fts_entities;
                 DROP TABLE standalone_library_files;
                 DELETE FROM schema_migrations WHERE version IN (10, 11, 12, 13, 14, 15, 16, 17, 18, 19);
                 PRAGMA user_version = 9;",
            )?;
        }

        let mut database = Database::open(&database_path)?;
        let indexed_rowid: i64 = database.connection.query_row(
            "SELECT rowid FROM tracks_fts WHERE track_id = ?1",
            [track_id],
            |row| row.get(0),
        )?;
        assert_eq!(indexed_rowid, track_id);
        assert_eq!(
            database.search_tracks("legacy search row", 10, 0)?[0].title,
            "Legacy Search Row"
        );

        let new_path = directory.path().join("new.flac");
        database.index_track(&sample_track(new_path.clone(), "New Search Row"))?;
        let new_rowid: i64 = database.connection.query_row(
            "SELECT rowid FROM tracks_fts WHERE track_id = (
                SELECT id FROM tracks WHERE file_path = ?1
             )",
            [super::path_to_database_key(&new_path)],
            |row| row.get(0),
        )?;
        let new_track_id: i64 = database.connection.query_row(
            "SELECT id FROM tracks WHERE file_path = ?1",
            [super::path_to_database_key(&new_path)],
            |row| row.get(0),
        )?;
        assert_eq!(new_rowid, new_track_id);
        Ok(())
    }

    #[test]
    fn indexes_track_metadata_and_full_text_search() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("song.flac");
        database.index_track(&sample_track(path, "Midnight Signals"))?;

        let results = database.search_tracks("midnight signals", 20, 0)?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Midnight Signals");
        assert_eq!(results[0].artist.as_deref(), Some("Neyva Artist"));
        assert_eq!(results[0].album.as_deref(), Some("Neyva Album"));
        assert_eq!(results[0].genres, vec!["Ambient", "Electronic"]);
        assert_eq!(results[0].track_number, Some(1));
        assert_eq!(results[0].release_year, Some(2024));
        assert_eq!(results[0].codec.as_deref(), Some("FLAC"));
        assert_eq!(results[0].file_size_bytes, Some(1_024));
        assert_eq!(
            database.search_tracks("Neyva Album Artist", 10, 0)?.len(),
            1
        );
        let artist_id: i64 = database.connection.query_row(
            "SELECT artist_id FROM tracks WHERE title = 'Midnight Signals'",
            [],
            |row| row.get(0),
        )?;
        let album_id: i64 = database.connection.query_row(
            "SELECT album_id FROM tracks WHERE title = 'Midnight Signals'",
            [],
            |row| row.get(0),
        )?;
        let genre_id: i64 = database.connection.query_row(
            "SELECT genre_id FROM track_genres JOIN genres ON genres.id = genre_id WHERE name = 'Ambient'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(database.tracks_by_artist(artist_id, 10, 0)?.len(), 1);
        let album_artist_id: i64 = database.connection.query_row(
            "SELECT artist_id FROM albums WHERE id = ?1",
            [album_id],
            |row| row.get(0),
        )?;
        assert_eq!(database.tracks_by_artist(album_artist_id, 10, 0)?.len(), 1);
        assert_eq!(database.tracks_by_album(album_id, 10, 0)?.len(), 1);
        assert_eq!(database.list_artists()?.len(), 2);
        assert_eq!(database.tracks_by_genre(genre_id, 10, 0)?.len(), 1);
        let albums = database.list_albums_with_artwork()?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].name, "Neyva Album");
        assert_eq!(albums[0].artist, "Neyva Album Artist");
        assert_eq!(albums[0].first_track_path, results[0].file_path);
        assert_eq!(albums[0].track_count, 1);
        assert_eq!(database.library_counts()?, (1, 2, 1, 2));
        Ok(())
    }

    #[test]
    fn get_or_create_playlist_reuses_existing_names_case_insensitively() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;

        let first = database.get_or_create_playlist("Favorites")?;
        let second = database.get_or_create_playlist("favorites")?;

        assert_eq!(first, second);
        assert_eq!(database.list_playlists()?.len(), 1);
        Ok(())
    }

    #[test]
    fn keyset_track_pages_match_offset_results_without_duplicates() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track_ids = Vec::new();

        for index in 0..7 {
            let mut track = sample_track(
                directory.path().join(format!("page-{index}.flac")),
                &format!("Page Track {}", index / 2),
            );
            track.artist = Some("Paged Artist".to_owned());
            track.album_artist = Some("Paged Album Artist".to_owned());
            track.album = Some("Paged Album".to_owned());
            track.genres = vec!["Paged Genre".to_owned()];
            track.track_number = Some(index + 1);
            track_ids.push(database.index_track(&track)?);
        }

        let artist_id: i64 = database.connection.query_row(
            "SELECT id FROM artists WHERE name = 'Paged Artist'",
            [],
            |row| row.get(0),
        )?;
        let album_id: i64 = database.connection.query_row(
            "SELECT id FROM albums WHERE title = 'Paged Album'",
            [],
            |row| row.get(0),
        )?;
        let genre_id: i64 = database.connection.query_row(
            "SELECT id FROM genres WHERE name = 'Paged Genre'",
            [],
            |row| row.get(0),
        )?;
        let playlist_id = database.create_playlist("Paged Playlist")?;
        database.add_tracks_to_playlist(playlist_id, &track_ids)?;

        let expected_library = database.search_tracks("", 500, 0)?;
        let mut library_cursor = None;
        let mut library_tracks = Vec::new();
        loop {
            let page = database.tracks_page(2, library_cursor)?;
            library_cursor = page.next_cursor;
            let reached_end = library_cursor.is_none();
            library_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            library_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_library
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        let expected_search = database.search_tracks("Page", 500, 0)?;
        let mut search_cursor = None;
        let mut search_tracks = Vec::new();
        loop {
            let page = database.search_tracks_page("Page", 2, search_cursor)?;
            search_cursor = page.next_cursor;
            let reached_end = search_cursor.is_none();
            search_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            search_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_search
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        let expected_artist = database.tracks_by_artist(artist_id, 500, 0)?;
        let mut artist_cursor = None;
        let mut artist_tracks = Vec::new();
        loop {
            let page = database.tracks_by_artist_page(artist_id, 2, artist_cursor)?;
            artist_cursor = page.next_cursor;
            let reached_end = artist_cursor.is_none();
            artist_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            artist_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_artist
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        let expected_album = database.tracks_by_album(album_id, 500, 0)?;
        let mut album_cursor = None;
        let mut album_tracks = Vec::new();
        loop {
            let page = database.tracks_by_album_page(album_id, 2, album_cursor)?;
            album_cursor = page.next_cursor;
            let reached_end = album_cursor.is_none();
            album_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            album_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_album
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        let expected_genre = database.tracks_by_genre(genre_id, 500, 0)?;
        let mut genre_cursor = None;
        let mut genre_tracks = Vec::new();
        loop {
            let page = database.tracks_by_genre_page(genre_id, 2, genre_cursor)?;
            genre_cursor = page.next_cursor;
            let reached_end = genre_cursor.is_none();
            genre_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            genre_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_genre
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        let expected_playlist = database.playlist_tracks(playlist_id)?;
        let mut playlist_cursor = None;
        let mut playlist_tracks = Vec::new();
        loop {
            let page = database.playlist_tracks_keyset_page(playlist_id, 2, playlist_cursor)?;
            playlist_cursor = page.next_cursor;
            let reached_end = playlist_cursor.is_none();
            playlist_tracks.extend(page.tracks);
            if reached_end {
                break;
            }
        }
        assert_eq!(
            playlist_tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            expected_playlist
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[test]
    fn playlist_operations_preserve_order_and_reject_empty_names() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first_path = directory.path().join("one.flac");
        let second_path = directory.path().join("two.flac");
        let first = database.index_track(&sample_track(first_path.clone(), "First"))?;
        let second = database.index_track(&sample_track(second_path, "Second"))?;
        assert_eq!(database.track_id_for_path(&first_path)?, Some(first));
        assert_eq!(
            database.track_id_for_path(&directory.path().join("missing.flac"))?,
            None
        );
        assert!(database.create_playlist("   ").is_err());

        let playlist = database.create_playlist("Favorites")?;
        database.add_track_to_playlist(playlist, second)?;
        database.add_track_to_playlist(playlist, first)?;
        database.add_track_to_playlist(playlist, first)?;
        let tracks = database.playlist_tracks(playlist)?;
        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            vec![second, first]
        );
        assert_eq!(database.list_playlists()?[0].track_count, 2);
        assert!(database.track_by_id(first)?.is_some());
        assert!(database.playlist_contains_track(playlist, first)?);
        assert!(!database.playlist_contains_track(playlist, second + 1)?);
        assert!(database.reorder_playlist_track(playlist, first, 0)?);
        assert!(!database.reorder_playlist_track(playlist, first, 0)?);
        assert!(!database.reorder_playlist_track(playlist, second + 1, 0)?);
        let reordered = database.playlist_tracks(playlist)?;
        assert_eq!(
            reordered.iter().map(|track| track.id).collect::<Vec<_>>(),
            vec![first, second]
        );
        database.rename_playlist(playlist, "Road Trip")?;
        assert_eq!(database.list_playlists()?[0].name, "Road Trip");
        assert_eq!(
            database.playlists_for_track(first)?,
            vec![(playlist, "Road Trip".to_owned())]
        );
        assert_eq!(
            database.playlists_for_track(second)?,
            vec![(playlist, "Road Trip".to_owned())]
        );
        assert!(database.remove_track_from_playlist(playlist, second)?);
        assert!(!database.playlist_contains_track(playlist, second)?);
        assert!(database.playlists_for_track(second)?.is_empty());
        assert!(database.delete_playlist(playlist)?);
        Ok(())
    }

    #[test]
    fn collection_path_queries_match_track_order() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first_path = directory.path().join("first.flac");
        let second_path = directory.path().join("second.flac");
        let first = database.index_track(&sample_track(first_path.clone(), "First"))?;
        database.index_track(&sample_track(second_path.clone(), "Second"))?;
        let album_id: i64 = database.connection.query_row(
            "SELECT album_id FROM tracks WHERE id = ?1",
            [first],
            |row| row.get(0),
        )?;
        let artist_id: i64 = database.connection.query_row(
            "SELECT artist_id FROM tracks WHERE id = ?1",
            [first],
            |row| row.get(0),
        )?;
        let genre_id: i64 = database.connection.query_row(
            "SELECT genre_id FROM track_genres WHERE track_id = ?1",
            [first],
            |row| row.get(0),
        )?;

        assert_eq!(
            database.track_paths_by_album(album_id)?,
            database
                .tracks_by_album(album_id, 500, 0)?
                .into_iter()
                .map(|track| super::path_from_database_key(&track.file_path))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            database.track_paths_by_artist(artist_id)?,
            database
                .tracks_by_artist(artist_id, 500, 0)?
                .into_iter()
                .map(|track| super::path_from_database_key(&track.file_path))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            database.track_paths_by_genre(genre_id)?,
            database
                .tracks_by_genre(genre_id, 500, 0)?
                .into_iter()
                .map(|track| super::path_from_database_key(&track.file_path))
                .collect::<Vec<_>>()
        );
        assert!(
            database
                .track_ids_for_paths(&[first_path, second_path])?
                .iter()
                .all(Option::is_some)
        );
        Ok(())
    }

    #[test]
    fn playlist_track_pages_preserve_order_without_gaps() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track_ids = Vec::new();
        for index in 0..7 {
            let path = directory.path().join(format!("page-{index}.flac"));
            track_ids.push(database.index_track(&sample_track(path, &format!("Page {index}")))?);
        }
        let playlist_id = database.create_playlist("Paged")?;
        let expected = vec![
            track_ids[3],
            track_ids[0],
            track_ids[6],
            track_ids[2],
            track_ids[5],
            track_ids[1],
            track_ids[4],
        ];
        database.add_tracks_to_playlist(playlist_id, &expected)?;

        let first = database.playlist_tracks_page(playlist_id, 3, 0)?;
        let second = database.playlist_tracks_page(playlist_id, 3, 3)?;
        let third = database.playlist_tracks_page(playlist_id, 3, 6)?;
        let page_ids = |tracks: Vec<LibraryTrack>| {
            tracks.into_iter().map(|track| track.id).collect::<Vec<_>>()
        };

        assert_eq!(page_ids(first), expected[..3]);
        assert_eq!(page_ids(second), expected[3..6]);
        assert_eq!(page_ids(third), expected[6..]);
        assert!(database.playlist_tracks_page(playlist_id, 3, 7)?.is_empty());

        let plan = database
            .connection
            .prepare(&format!(
                "EXPLAIN QUERY PLAN
                 {TRACK_SELECT}
                 JOIN playlist_tracks pt ON pt.track_id = t.id
                 WHERE pt.playlist_id = ?1
                 ORDER BY pt.position
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![playlist_id, 3_i64, 0_i64], |row| {
                row.get::<_, String>(3)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(plan.contains("SEARCH pt USING INDEX"), "{plan}");
        assert!(
            plan.contains("SEARCH t USING INTEGER PRIMARY KEY"),
            "{plan}"
        );
        Ok(())
    }

    #[test]
    fn bulk_playlist_updates_preserve_order_and_skip_duplicates() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first_path = directory.path().join("first.flac");
        let second_path = directory.path().join("second.flac");
        let third_path = directory.path().join("third.flac");
        let first = database.index_track(&sample_track(first_path, "First"))?;
        let second = database.index_track(&sample_track(second_path, "Second"))?;
        let third = database.index_track(&sample_track(third_path, "Third"))?;
        let playlist_id = database.create_playlist("Batch")?;

        assert_eq!(
            database.add_tracks_to_playlist(playlist_id, &[second, first, second, third])?,
            3
        );
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![second, first, third]
        );
        assert_eq!(
            database.remove_tracks_from_playlist(playlist_id, &[second, third, third])?,
            2
        );
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![first]
        );
        Ok(())
    }

    #[test]
    fn playlist_picker_queries_avoid_track_count_aggregates() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let track_path = directory.path().join("picker.flac");
        let track_id = database.index_track(&sample_track(track_path, "Picker"))?;
        let favorites_id = database.create_playlist("Favorites")?;
        let first_id = database.create_playlist("First")?;
        let second_id = database.create_playlist("Second")?;
        database.add_track_to_playlist(first_id, track_id)?;

        assert_eq!(
            database.playlist_options_for_track(Some(track_id), "favorites")?,
            vec![
                (first_id, "First".to_owned(), true),
                (second_id, "Second".to_owned(), false)
            ]
        );
        assert_eq!(
            database.playlist_options_for_track(None, "FAVORITES")?,
            vec![
                (first_id, "First".to_owned(), false),
                (second_id, "Second".to_owned(), false)
            ]
        );
        assert_eq!(
            database.playlist_names_except("FAVORITES")?,
            vec![
                (first_id, "First".to_owned()),
                (second_id, "Second".to_owned())
            ]
        );
        assert!(
            database
                .playlist_options_for_track(Some(track_id), "Favorites")?
                .iter()
                .all(|(id, _, _)| *id != favorites_id)
        );
        Ok(())
    }

    #[test]
    fn playlist_context_queries_load_only_the_requested_track() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first_path = directory.path().join("first.flac");
        let second_path = directory.path().join("second.flac");
        let first = database.index_track(&sample_track(first_path.clone(), "First"))?;
        let second = database.index_track(&sample_track(second_path.clone(), "Second"))?;
        let playlist_id = database.create_playlist("Context")?;
        database.add_tracks_to_playlist(playlist_id, &[first, second])?;

        let context = database
            .playlist_track_context(playlist_id, second)?
            .expect("playlist track should exist");
        assert_eq!(context, (true, false, second_path));
        assert!(
            database
                .playlist_track_context(playlist_id, first)?
                .unwrap()
                .1
        );
        assert_eq!(
            database.playlist_menu_info(playlist_id)?,
            Some(("Context".to_owned(), true))
        );
        assert_eq!(database.playlist_menu_info(i64::MAX)?, None);
        assert_eq!(
            database.playlist_track_paths(playlist_id)?,
            vec![first_path, directory.path().join("second.flac")]
        );
        assert_eq!(
            database
                .playlist_tracks_by_ids(playlist_id, &[second, first, second])?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![first, second]
        );
        assert_eq!(
            database.playlist_track_context(playlist_id, i64::MAX)?,
            None
        );
        assert_eq!(
            database.playlist_track_position(playlist_id, first)?,
            Some(0)
        );
        assert_eq!(
            database.playlist_track_position(playlist_id, second)?,
            Some(1)
        );
        assert_eq!(
            database.playlist_track_position(playlist_id, i64::MAX)?,
            None
        );
        Ok(())
    }

    #[test]
    fn bulk_library_path_updates_only_change_matching_paths() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first_path = directory.path().join("first.flac");
        let second_path = directory.path().join("second.flac");
        let missing_path = directory.path().join("missing.flac");
        let first = database.index_track(&sample_track(first_path.clone(), "First"))?;
        let second = database.index_track(&sample_track(second_path.clone(), "Second"))?;

        assert_eq!(
            database.track_ids_for_paths(&[
                first_path.clone(),
                missing_path,
                second_path.clone()
            ])?,
            vec![Some(first), None, Some(second)]
        );
        assert_eq!(
            database.exclude_paths(&[first_path.clone(), second_path.clone()])?,
            2
        );
        assert!(database.track_by_id(first)?.is_none());
        assert!(database.track_by_id(second)?.is_none());
        assert_eq!(
            database.include_paths(&[first_path.clone(), second_path.clone()])?,
            2
        );
        assert_eq!(
            database.track_ids_for_paths(&[first_path, second_path])?,
            vec![None, None]
        );
        Ok(())
    }

    #[test]
    fn moving_playlist_tracks_swaps_only_adjacent_entries() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track_ids = Vec::new();
        for index in 0..4 {
            let path = directory.path().join(format!("move-{index}.flac"));
            track_ids.push(database.index_track(&sample_track(path, &format!("Move {index}")))?);
        }
        let playlist_id = database.create_playlist("Move")?;
        database.add_tracks_to_playlist(playlist_id, &track_ids)?;

        assert!(database.move_playlist_track(playlist_id, track_ids[2], true)?);
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![track_ids[0], track_ids[2], track_ids[1], track_ids[3]]
        );
        assert!(database.move_playlist_track(playlist_id, track_ids[2], false)?);
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            track_ids
        );
        assert!(!database.move_playlist_track(playlist_id, track_ids[0], true)?);
        assert!(!database.move_playlist_track(playlist_id, track_ids[3], false)?);
        Ok(())
    }

    #[test]
    fn playlist_reordering_shifts_only_the_affected_positions() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track_ids = Vec::new();
        for index in 0..5 {
            let path = directory.path().join(format!("track-{index}.flac"));
            track_ids.push(database.index_track(&sample_track(path, &format!("Track {index}")))?);
        }
        let playlist_id = database.create_playlist("Order")?;
        database.add_tracks_to_playlist(playlist_id, &track_ids)?;

        assert!(database.reorder_playlist_track(playlist_id, track_ids[0], 3)?);
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![
                track_ids[1],
                track_ids[2],
                track_ids[3],
                track_ids[0],
                track_ids[4]
            ]
        );
        assert!(database.reorder_playlist_track(playlist_id, track_ids[4], 1)?);
        assert_eq!(
            database
                .playlist_tracks(playlist_id)?
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![
                track_ids[1],
                track_ids[4],
                track_ids[2],
                track_ids[3],
                track_ids[0]
            ]
        );
        assert!(!database.reorder_playlist_track(playlist_id, track_ids[4], 1)?);
        Ok(())
    }

    #[test]
    fn removing_a_folder_preserves_tracks_in_remaining_nested_roots() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        let kept_root = root.join("Keep");
        let removed_path = root.join("Remove").join("removed.flac");
        let kept_path = kept_root.join("kept.flac");
        let outside_path = directory.path().join("Outside").join("outside.flac");

        database.index_track(&sample_track(removed_path, "Removed"))?;
        database.index_track(&sample_track(kept_path, "Kept"))?;
        database.index_track(&sample_track(outside_path, "Outside"))?;

        let removed = database.remove_path_except(&root, std::slice::from_ref(&kept_root))?;

        assert_eq!(removed, 1);
        assert!(database.search_tracks("removed", 10, 0)?.is_empty());
        assert_eq!(database.search_tracks("kept", 10, 0)?.len(), 1);
        assert_eq!(database.search_tracks("outside", 10, 0)?.len(), 1);
        assert_eq!(database.library_counts()?.0, 2);
        Ok(())
    }

    #[test]
    fn removing_last_track_cleans_orphaned_collections_and_search_entries() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("Music").join("orphaned.flac");
        let track = sample_track(path.clone(), "Orphaned Track");
        database.index_track(&track)?;

        assert_eq!(database.library_counts()?, (1, 2, 1, 2));
        assert_eq!(database.search_library("Neyva", 10)?.artists.len(), 2);

        assert_eq!(database.remove_path(&path, false)?, 1);

        assert_eq!(database.library_counts()?, (0, 0, 0, 0));
        let results = database.search_library("Neyva", 10)?;
        assert!(results.tracks.is_empty());
        assert!(results.artists.is_empty());
        assert!(results.albums.is_empty());
        assert!(results.genres.is_empty());

        for table in ["tracks_fts", "collection_fts"] {
            let count: i64 = database.connection.query_row(
                &format!("SELECT COUNT(*) FROM {table}"),
                [],
                |row| row.get(0),
            )?;
            assert_eq!(count, 0, "{table}");
        }
        Ok(())
    }

    #[test]
    fn applying_large_library_delta_removes_tracks_and_playlist_memberships() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut tracks = Vec::with_capacity(801);
        let mut removed_paths = Vec::with_capacity(802);

        for index in 0..800 {
            let path = root.join(format!("bulk-remove-{index:04}.flac"));
            removed_paths.push(path.to_string_lossy().into_owned());
            tracks.push(sample_track(
                path,
                &format!("Bulk Removal Track {index:04}"),
            ));
        }

        let retained_path = root.join("retained.flac");
        tracks.push(sample_track(retained_path.clone(), "Retained Track"));
        database.apply_library_delta(&tracks, &[])?;

        let retained_path = retained_path.to_string_lossy().into_owned();
        let retained_id: i64 = database.connection.query_row(
            "SELECT id FROM tracks WHERE file_path = ?1",
            [retained_path.as_str()],
            |row| row.get(0),
        )?;
        let playlist_id = database.create_playlist("Bulk Removal")?;
        let track_ids = {
            let mut statement = database
                .connection
                .prepare("SELECT id FROM tracks ORDER BY id")?;
            statement
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        assert_eq!(track_ids.len(), 801);
        database.add_tracks_to_playlist(playlist_id, &track_ids)?;

        let removed_standalone_path = root.join("bulk-remove-0000.flac");
        database.add_standalone_library_file(&removed_standalone_path, 1)?;
        database.add_standalone_library_file(&root.join("retained.flac"), 2)?;
        assert_eq!(
            database.standalone_library_files()?,
            vec![
                (removed_standalone_path.clone(), 1),
                (root.join("retained.flac"), 2),
            ]
        );

        removed_paths.push(removed_paths[0].clone());
        removed_paths.push(root.join("missing.flac").to_string_lossy().into_owned());
        assert_eq!(database.apply_library_delta(&[], &removed_paths)?, 800);

        let remaining_tracks: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get(0))?;
        assert_eq!(remaining_tracks, 1);
        let retained_tracks: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks WHERE id = ?1",
            [retained_id],
            |row| row.get(0),
        )?;
        assert_eq!(retained_tracks, 1);

        let remaining_playlist_tracks: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining_playlist_tracks, 1);
        let retained_playlist_track: i64 = database.connection.query_row(
            "SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |row| row.get(0),
        )?;
        assert_eq!(retained_playlist_track, retained_id);

        let search_index_rows: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM tracks_fts", [], |row| row.get(0))?;
        assert_eq!(search_index_rows, 1);
        assert!(database.search_tracks("Bulk Removal", 10, 0)?.is_empty());
        assert_eq!(database.search_tracks("Retained Track", 10, 0)?.len(), 1);

        let delete_trigger_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'trigger' AND name = 'tracks_fts_after_delete'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(delete_trigger_count, 1);

        let genre_delete_trigger_count: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'trigger' AND name = 'track_genres_fts_after_delete'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(genre_delete_trigger_count, 0);

        let follow_up_path = root.join("follow-up.flac");
        let follow_up_track_id =
            database.index_track(&sample_track(follow_up_path.clone(), "Follow-up Track"))?;
        let mut updated_follow_up = sample_track(follow_up_path.clone(), "Follow-up Track");
        updated_follow_up.genres = vec!["Alternative".to_owned()];
        assert_eq!(
            database.index_track(&updated_follow_up)?,
            follow_up_track_id
        );
        let follow_up_fts_genres: String = database.connection.query_row(
            "SELECT genres FROM tracks_fts WHERE rowid = ?1",
            [follow_up_track_id],
            |row| row.get(0),
        )?;
        assert_eq!(follow_up_fts_genres, "Alternative");

        assert_eq!(database.remove_path(&follow_up_path, false)?, 1);
        assert!(database.search_tracks("Follow-up", 10, 0)?.is_empty());

        let standalone_files = database.standalone_library_files()?;
        assert_eq!(standalone_files, vec![(root.join("retained.flac"), 2)]);
        let remaining_track_genres: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM track_genres", [], |row| row.get(0))?;
        assert_eq!(remaining_track_genres, 2);
        let remaining_track_artists: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM track_artists WHERE track_id = ?1",
            [retained_id],
            |row| row.get(0),
        )?;
        assert_eq!(remaining_track_artists, 1);
        Ok(())
    }

    #[test]
    fn replacing_track_metadata_cleans_only_unreferenced_collections() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("Music").join("updated.flac");
        database.index_track(&sample_track(path.clone(), "First Version"))?;

        let mut updated = sample_track(path, "Second Version");
        updated.artist = Some("Replacement Artist".to_owned());
        updated.album_artist = Some("Replacement Album Artist".to_owned());
        updated.album = Some("Replacement Album".to_owned());
        updated.genres = vec!["Replacement Genre".to_owned()];
        database.index_track(&updated)?;
        database.finalize_library_batch()?;

        assert_eq!(database.library_counts()?, (1, 2, 1, 1));
        assert!(database.search_library("Neyva", 10)?.artists.is_empty());
        assert!(database.search_library("Electronic", 10)?.genres.is_empty());
        assert_eq!(database.search_library("Replacement", 10)?.artists.len(), 2);
        assert_eq!(database.search_library("Replacement", 10)?.albums.len(), 1);
        assert_eq!(database.search_library("Replacement", 10)?.genres.len(), 1);
        assert_eq!(database.search_tracks("Second", 10, 0)?.len(), 1);
        assert!(database.search_tracks("First", 10, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn clearing_library_removes_tracks_and_metadata_but_keeps_playlists() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let track = database.index_track(&sample_track(
            directory.path().join("Music").join("song.flac"),
            "Clear Me",
        ))?;
        let excluded_path = directory.path().join("Music").join("excluded.flac");
        database.exclude_path(&excluded_path)?;
        assert!(database.is_path_excluded(&excluded_path)?);
        let playlist = database.create_playlist("Keep Playlist")?;
        database.add_track_to_playlist(playlist, track)?;

        let removed = database.clear_library()?;

        assert_eq!(removed, 1);
        assert!(database.search_tracks("", 10, 0)?.is_empty());
        assert_eq!(database.library_counts()?, (0, 0, 0, 0));
        assert!(!database.is_path_excluded(&excluded_path)?);
        let playlists = database.list_playlists()?;
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, "Keep Playlist");
        assert_eq!(playlists[0].track_count, 0);
        assert!(database.playlist_tracks(playlist)?.is_empty());
        Ok(())
    }

    #[test]
    fn excluding_a_track_keeps_the_file_and_clears_playlist_membership() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("kept-on-disk.flac");
        std::fs::write(&path, b"audio fixture")?;
        let track = database.index_track(&sample_track(path.clone(), "Keep On Disk"))?;
        let playlist = database.create_playlist("Keep Playlist")?;
        database.add_track_to_playlist(playlist, track)?;

        assert!(database.playlist_contains_track(playlist, track)?);
        assert!(database.exclude_path(&path)?);
        assert!(database.is_path_excluded(&path)?);
        assert!(database.track_by_id(track)?.is_none());
        assert!(database.playlist_tracks(playlist)?.is_empty());
        assert!(path.is_file());
        assert!(database.include_path(&path)?);
        assert!(!database.is_path_excluded(&path)?);
        Ok(())
    }

    #[test]
    fn library_scan_releases_the_database_write_lock_between_batches() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;
        let mut database = Database::open(&database_path)?;
        let mut scan = database.begin_library_scan()?;

        for index in 0..LIBRARY_SCAN_BATCH_SIZE {
            let path = root.join(format!("track-{index:06}.flac"));
            let track = sample_track(path, &format!("Track {index:06}"));
            scan.index_track(&track)?;
        }

        let mut external_connection = Connection::open(&database_path)?;
        external_connection.busy_timeout(Duration::from_millis(100))?;
        let writer = external_connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        writer.commit()?;

        scan.finish(&root)?;
        assert_eq!(
            database
                .search_tracks("", LIBRARY_SCAN_BATCH_SIZE, 0)?
                .len(),
            LIBRARY_SCAN_BATCH_SIZE
        );
        Ok(())
    }

    #[test]
    fn scan_transaction_removes_only_missing_files_under_its_root() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;
        let keep = root.join("keep.flac");
        let remove = root.join("remove.flac");
        let outside = directory.path().join("outside.flac");
        database.index_track(&sample_track(keep.clone(), "Keep"))?;
        database.index_track(&sample_track(remove, "Remove"))?;
        database.index_track(&sample_track(outside.clone(), "Outside"))?;

        let mut scan = database.begin_library_scan()?;
        scan.index_track(&sample_track(keep.clone(), "Keep"))?;
        let removed = scan.finish(&root)?;
        assert_eq!(removed, 1);
        assert_eq!(database.search_tracks("outside", 10, 0)?.len(), 1);
        assert_eq!(database.search_tracks("remove", 10, 0)?.len(), 0);
        Ok(())
    }

    #[test]
    fn refuses_a_database_with_a_newer_schema() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("future.sqlite3");
        let connection = rusqlite::Connection::open(&path)?;
        connection.pragma_update(None, "user_version", 99)?;
        drop(connection);
        assert!(Database::open(&path).is_err());
        Ok(())
    }

    #[test]
    fn unified_search_returns_indexed_tracks_and_collection_entities() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track = sample_track(directory.path().join("song.flac"), "Midnight Signals");
        track.artist = Some("Neyva Artist".to_owned());
        track.album_artist = Some("Neyva Artist".to_owned());
        track.album = Some("Neyva Album".to_owned());
        track.genres = vec!["Neyva Ambient".to_owned()];
        database.index_track(&track)?;

        let playlist_id = database.create_playlist("Neyva Mix")?;
        let track_id = database.search_tracks("Midnight", 1, 0)?[0].id;
        database.add_track_to_playlist(playlist_id, track_id)?;
        database.get_or_create_playlist("Favorites")?;

        let results = database.search_library("Neyva", 10)?;
        assert_eq!(results.tracks.len(), 1);
        assert_eq!(results.tracks[0].title, "Midnight Signals");
        assert_eq!(results.artists.len(), 1);
        assert_eq!(results.artists[0].name, "Neyva Artist");
        assert_eq!(results.albums.len(), 1);
        assert_eq!(results.albums[0].name, "Neyva Album");
        assert_eq!(results.genres.len(), 1);
        assert_eq!(results.genres[0].name, "Neyva Ambient");
        assert_eq!(results.playlists.len(), 1);
        assert_eq!(results.playlists[0].name, "Neyva Mix");

        database.connection.execute(
            "UPDATE artists SET name = 'Renamed Artist' WHERE name = 'Neyva Artist'",
            [],
        )?;
        database.connection.execute(
            "UPDATE albums SET title = 'Neyva Album Renamed' WHERE title = 'Neyva Album'",
            [],
        )?;
        database.connection.execute(
            "UPDATE genres SET name = 'Neyva Genre Renamed' WHERE name = 'Neyva Ambient'",
            [],
        )?;

        assert!(
            database
                .search_library("Neyva Artist", 10)?
                .artists
                .is_empty()
        );
        let renamed_artist = database.search_library("Renamed", 10)?;
        assert_eq!(renamed_artist.artists[0].name, "Renamed Artist");
        assert_eq!(renamed_artist.albums[0].name, "Neyva Album Renamed");
        assert_eq!(renamed_artist.genres[0].name, "Neyva Genre Renamed");
        Ok(())
    }

    #[test]
    fn collection_search_index_tracks_playlist_renames_and_deletions() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let playlist_id = database.create_playlist("Quiet Sessions")?;
        assert_eq!(database.search_library("Quiet", 10)?.playlists.len(), 1);
        database.rename_playlist(playlist_id, "Focused Sessions")?;
        assert!(database.search_library("Quiet", 10)?.playlists.is_empty());
        assert_eq!(
            database.search_library("Focused", 10)?.playlists[0].name,
            "Focused Sessions"
        );
        assert!(database.delete_playlist(playlist_id)?);
        assert!(database.search_library("Focused", 10)?.playlists.is_empty());
        Ok(())
    }

    #[test]
    fn orphan_collection_cleanup_removes_rowid_mappings() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("Music").join("mapping-test.flac");
        let mut track = sample_track(path.clone(), "Mapping Test Track");
        track.artist = Some("Mapping Test Artist".to_owned());
        track.album_artist = track.artist.clone();
        track.album = Some("Mapping Test Album".to_owned());
        track.genres = vec!["Mapping Test Genre".to_owned()];
        database.apply_library_delta(&[track], &[])?;

        let playlist_id = database.create_playlist("Mapping Test Playlist")?;
        let mapped_entities: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM collection_fts_entities",
            [],
            |row| row.get(0),
        )?;
        let indexed_entities: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM collection_fts", [], |row| row.get(0))?;
        assert_eq!(mapped_entities, 4);
        assert_eq!(indexed_entities, mapped_entities);

        let removed_path = path.to_string_lossy().into_owned();
        assert_eq!(database.apply_library_delta(&[], &[removed_path])?, 1);

        let mapped_entities: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM collection_fts_entities",
            [],
            |row| row.get(0),
        )?;
        let indexed_entities: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM collection_fts", [], |row| row.get(0))?;
        assert_eq!(mapped_entities, 1);
        assert_eq!(indexed_entities, mapped_entities);
        let orphaned_results = database.search_library("Mapping Test", 10)?;
        assert!(orphaned_results.artists.is_empty());
        assert!(orphaned_results.albums.is_empty());
        assert!(orphaned_results.genres.is_empty());
        assert_eq!(orphaned_results.playlists.len(), 1);
        assert_eq!(orphaned_results.playlists[0].name, "Mapping Test Playlist");

        assert!(database.delete_playlist(playlist_id)?);
        let mapped_entities: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM collection_fts_entities",
            [],
            |row| row.get(0),
        )?;
        let indexed_entities: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM collection_fts", [], |row| row.get(0))?;
        assert_eq!(mapped_entities, 0);
        assert_eq!(indexed_entities, mapped_entities);
        Ok(())
    }

    #[test]
    fn collection_search_uses_the_fts_virtual_table() -> Result<()> {
        let directory = tempdir()?;
        let database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut statement = database.connection.prepare(
            "EXPLAIN QUERY PLAN
             SELECT CAST(collection_fts.entity_id AS INTEGER), rank
             FROM collection_fts
             JOIN artists a
               ON a.id = CAST(collection_fts.entity_id AS INTEGER)
             WHERE collection_fts MATCH ?1 AND entity_type = 'artist'
             ORDER BY rank
             LIMIT 10",
        )?;
        let plan = statement
            .query_map(["\"Neyva\"*"], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(plan.contains("VIRTUAL TABLE INDEX"), "{plan}");
        Ok(())
    }

    #[test]
    fn search_index_maintenance_incrementally_merges_fts_entries() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;

        for index in 0..16 {
            let artist = format!("Incremental Artist {index:02}");
            let mut track = sample_track(
                directory
                    .path()
                    .join(format!("incremental-{index:02}.flac")),
                &format!("Incremental Track {index:02}"),
            );
            track.artist = Some(artist.clone());
            track.album_artist = Some(artist);
            track.album = Some(format!("Incremental Album {index:02}"));
            track.genres = vec!["Incremental Genre".to_owned()];
            database.index_track(&track)?;
        }

        for index in 0..8 {
            database.create_playlist(&format!("Incremental Mix {index:02}"))?;
        }

        super::maintain_search_indexes(
            &database.connection,
            super::TRACK_FTS_MAINTENANCE_THRESHOLD,
            super::COLLECTION_FTS_MAINTENANCE_THRESHOLD,
        );

        assert_eq!(database.search_tracks("Incremental", 100, 0)?.len(), 16);
        let results = database.search_library("Incremental", 100)?;
        assert_eq!(results.tracks.len(), 16);
        assert_eq!(results.artists.len(), 16);
        assert_eq!(results.albums.len(), 16);
        assert_eq!(results.genres.len(), 1);
        assert_eq!(results.playlists.len(), 8);

        database.connection.execute(
            "INSERT INTO tracks_fts(tracks_fts) VALUES('integrity-check')",
            [],
        )?;
        database.connection.execute(
            "INSERT INTO collection_fts(collection_fts) VALUES('integrity-check')",
            [],
        )?;
        Ok(())
    }

    #[test]
    fn resolves_now_playing_collection_links_without_loading_all_collections() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;

        for (index, artist_name) in ["Artist A", "Artist B"].into_iter().enumerate() {
            let mut track = sample_track(
                root.join(format!("shared-album-{index}.flac")),
                "Shared Album Track",
            );
            track.artist = Some(artist_name.to_owned());
            track.album_artist = Some(artist_name.to_owned());
            track.album = Some("Shared Album".to_owned());
            database.index_track(&track)?;
        }

        let artist = database
            .find_artist_for_now_playing("Missing Artist, Artist B")?
            .expect("Now Playing artist should resolve by exact name");
        assert_eq!(artist.name, "Artist B");
        assert_eq!(artist.track_count, 1);

        let album = database
            .find_album_for_now_playing("Shared Album", "Artist B")?
            .expect("Album should resolve using its displayed artist");
        assert_eq!(album.artist, "Artist B");
        assert_eq!(album.track_count, 1);
        assert_eq!(
            database.find_album_for_now_playing("Shared Album", "Unrelated Artist")?,
            None
        );
        assert_eq!(
            database.find_album_for_now_playing("Shared Album Track", "Artist A")?,
            None
        );
        Ok(())
    }

    #[test]
    fn uses_a_unique_now_playing_album_title_when_artist_metadata_differs() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut track = sample_track(directory.path().join("unique.flac"), "Unique Track");
        track.artist = Some("Track Artist".to_owned());
        track.album_artist = Some("Album Artist".to_owned());
        track.album = Some("Unique Album".to_owned());
        database.index_track(&track)?;

        let album = database
            .find_album_for_now_playing("Unique Album", "Track Artist")?
            .expect("Unique album title should resolve despite track artist metadata");
        assert_eq!(album.artist, "Album Artist");
        assert_eq!(album.track_count, 1);
        Ok(())
    }

    #[test]
    fn entity_track_pages_preserve_order_without_gaps() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;

        for index in (0..205).rev() {
            let mut track =
                sample_track(root.join(format!("track-{index:03}.flac")), "Shared Track");
            track.artist = Some("Shared Artist".to_owned());
            track.album_artist = Some("Shared Artist".to_owned());
            track.album = Some("Shared Album".to_owned());
            track.genres = vec!["Shared Genre".to_owned()];
            track.disc_number = Some(1);
            track.track_number = Some((index + 1) as u32);
            database.index_track(&track)?;
        }

        fn collect_pages<F>(mut load_page: F) -> Result<Vec<String>>
        where
            F: FnMut(usize, usize) -> Result<Vec<LibraryTrack>>,
        {
            let mut paths = Vec::new();
            loop {
                let page = load_page(100, paths.len())?;
                let reached_end = page.len() < 100;
                paths.extend(page.into_iter().map(|track| track.file_path));
                if reached_end {
                    return Ok(paths);
                }
            }
        }

        let artist_id = database
            .list_artists()?
            .into_iter()
            .find(|artist| artist.name == "Shared Artist")
            .unwrap()
            .id;
        let album_id = database
            .list_albums()?
            .into_iter()
            .find(|album| album.name == "Shared Album")
            .unwrap()
            .id;
        let genre_id = database
            .list_genres()?
            .into_iter()
            .find(|genre| genre.name == "Shared Genre")
            .unwrap()
            .id;
        let expected = (0..205)
            .map(|index| root.join(format!("track-{index:03}.flac")))
            .map(|path| path_to_database_key(&path))
            .collect::<Vec<_>>();

        assert_eq!(
            collect_pages(|limit, offset| database.tracks_by_artist(artist_id, limit, offset))?,
            expected
        );
        assert_eq!(
            collect_pages(|limit, offset| database.tracks_by_album(album_id, limit, offset))?,
            expected
        );
        assert_eq!(
            collect_pages(|limit, offset| database.tracks_by_genre(genre_id, limit, offset))?,
            expected
        );
        Ok(())
    }

    #[test]
    fn collection_listing_pages_use_stable_keyset_cursors() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;

        for (artist, album, genre) in [
            ("Artist C", "Album C", "Genre C"),
            ("Artist A", "Album A", "Genre A"),
            ("Artist B", "Album B", "Genre B"),
        ] {
            index_collection_artwork_track(&mut database, &root, artist, album, genre)?;
        }

        let mut second_album_a_track =
            sample_track(root.join("album-a-track-2.flac"), "Album A Bonus");
        second_album_a_track.artist = Some("Artist A".to_owned());
        second_album_a_track.album_artist = Some("Artist A".to_owned());
        second_album_a_track.album = Some("Album A".to_owned());
        second_album_a_track.genres = vec!["Genre A".to_owned()];
        second_album_a_track.track_number = Some(2);
        database.index_track(&second_album_a_track)?;

        let mut same_title_different_artist =
            sample_track(root.join("album-b-artist-d.flac"), "Album B Bonus");
        same_title_different_artist.artist = Some("Artist D".to_owned());
        same_title_different_artist.album_artist = Some("Artist D".to_owned());
        same_title_different_artist.album = Some("Album B".to_owned());
        same_title_different_artist.genres = vec!["Genre D".to_owned()];
        database.index_track(&same_title_different_artist)?;

        let artists_first = database.list_artists_page(2, None)?;
        assert_eq!(
            artists_first
                .iter()
                .map(|entity| entity.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Artist A", "Artist B"]
        );
        assert_eq!(artists_first[0].track_count, 2);
        let artist_cursor = artists_first.last().unwrap();
        let artists_second =
            database.list_artists_page(2, Some((&artist_cursor.name, artist_cursor.id)))?;
        assert_eq!(
            artists_second
                .iter()
                .map(|entity| entity.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Artist C", "Artist D"]
        );
        let last_artist = artists_second.last().unwrap();
        assert!(
            database
                .list_artists_page(2, Some((&last_artist.name, last_artist.id)))?
                .is_empty()
        );

        let albums_first = database.list_albums_with_artwork_page(2, None)?;
        assert_eq!(
            albums_first
                .iter()
                .map(|album| album.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Album A", "Album B"]
        );
        assert_eq!(albums_first[0].track_count, 2);
        assert_eq!(albums_first[0].artist, "Artist A");
        assert!(albums_first[0].first_track_path.ends_with("Album_A.flac"));
        let album_cursor = albums_first.last().unwrap();
        let albums_second = database
            .list_albums_with_artwork_page(3, Some((&album_cursor.name, album_cursor.id)))?;
        assert_eq!(
            albums_second
                .iter()
                .map(|album| album.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Album B", "Album C"]
        );
        assert_eq!(albums_second[0].artist, "Artist D");
        assert_eq!(albums_second[1].artist, "Artist C");
        assert_eq!(
            database
                .list_albums_page(2, None)?
                .iter()
                .map(|album| (album.name.as_str(), album.track_count))
                .collect::<Vec<_>>(),
            vec![("Album A", 2), ("Album B", 1)]
        );
        let entity_album_cursor = database.list_albums_page(2, None)?.pop().unwrap();
        assert_eq!(
            database
                .list_albums_page(3, Some((&entity_album_cursor.name, entity_album_cursor.id)))?
                .iter()
                .map(|album| album.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Album B", "Album C"]
        );

        let genres_first = database.list_genres_page(2, None)?;
        assert_eq!(
            genres_first
                .iter()
                .map(|entity| entity.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Genre A", "Genre B"]
        );
        assert_eq!(genres_first[0].track_count, 2);
        let genre_cursor = genres_first.last().unwrap();
        let genres_second =
            database.list_genres_page(2, Some((&genre_cursor.name, genre_cursor.id)))?;
        assert_eq!(
            genres_second
                .iter()
                .map(|entity| entity.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Genre C", "Genre D"]
        );
        Ok(())
    }

    #[test]
    fn migrates_version_twelve_database_for_playlist_and_artist_query_indexes() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let database = Database::open(&database_path)?;
        drop(database);

        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "DROP INDEX idx_playlist_tracks_track_id;
             DROP TRIGGER IF EXISTS tracks_fts_after_insert;
             DROP TRIGGER IF EXISTS tracks_fts_after_update;
             DROP TRIGGER IF EXISTS track_genres_fts_after_insert;
             DROP TRIGGER IF EXISTS track_genres_fts_after_delete;
             CREATE TRIGGER tracks_fts_after_insert
                AFTER INSERT ON tracks BEGIN SELECT 1; END;
             CREATE TRIGGER tracks_fts_after_update
                AFTER UPDATE OF title ON tracks BEGIN SELECT 1; END;
             CREATE TRIGGER track_genres_fts_after_insert
                AFTER INSERT ON track_genres BEGIN SELECT 1; END;
             CREATE TRIGGER track_genres_fts_after_delete
                AFTER DELETE ON track_genres BEGIN SELECT 1; END;
             DROP TABLE collection_fts_entities;
             DROP TABLE standalone_library_files;
             DELETE FROM schema_migrations WHERE version IN (13, 14, 15, 16, 17, 18, 19);
             PRAGMA user_version = 12;",
        )?;
        drop(connection);

        let database = Database::open(&database_path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);

        let playlist_index: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index' AND name = 'idx_playlist_tracks_track_id'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(playlist_index, 1);

        let playlist_plan = database
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT playlist_id FROM playlist_tracks WHERE track_id = ?1",
            )?
            .query_map([1_i64], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            playlist_plan.contains("idx_playlist_tracks_track_id"),
            "{playlist_plan}"
        );

        let remaining_triggers = database
            .connection
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'trigger' AND name LIKE '%fts%'",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(remaining_triggers.contains(&"tracks_fts_after_delete".to_owned()));
        for removed in [
            "tracks_fts_after_insert",
            "tracks_fts_after_update",
            "track_genres_fts_after_insert",
            "track_genres_fts_after_delete",
        ] {
            assert!(!remaining_triggers.iter().any(|name| name == removed));
        }

        let artist_plan = database
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 WITH artist_track_ids AS (
                    SELECT id FROM tracks WHERE artist_id = ?1
                    UNION
                    SELECT track_id FROM track_artists WHERE artist_id = ?1
                    UNION
                    SELECT t.id
                    FROM albums al
                    JOIN tracks t ON t.album_id = al.id
                    WHERE al.artist_id = ?1
                 )
                 SELECT t.id
                 FROM tracks t
                 JOIN artist_track_ids ati ON ati.id = t.id
                 ORDER BY t.album_id, t.disc_number, t.track_number,
                          t.title COLLATE NEYVA_NOCASE, t.file_path
                 LIMIT ?2 OFFSET ?3",
            )?
            .query_map(params![1_i64, 50_i64, 0_i64], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");

        for index in [
            "idx_tracks_artist_id",
            "idx_track_artists_artist_id",
            "idx_albums_artist_id",
            "idx_tracks_album_id",
        ] {
            assert!(artist_plan.contains(index), "{artist_plan}");
        }
        assert!(!artist_plan.contains("SCAN t"), "{artist_plan}");

        Ok(())
    }

    #[test]
    fn migrates_version_fourteen_and_invalidates_cached_metadata() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let root = directory.path().join("Music");
        let path = root.join("song.flac");
        let mut database = Database::open(&database_path)?;
        database.index_track(&sample_track(path.clone(), "Original Edition"))?;
        database.connection.execute(
            "INSERT INTO library_directories (path, modified_at_unix_ns)
             VALUES (?1, ?2)",
            params![super::path_to_database_key(&root), 1_i64],
        )?;
        drop(database);

        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "UPDATE tracks SET metadata_version = 1;
             DROP TABLE collection_fts_entities;
             DROP TABLE standalone_library_files;
             DELETE FROM schema_migrations WHERE version IN (15, 16, 17, 18, 19);
             PRAGMA user_version = 14;",
        )?;
        drop(connection);

        let database = Database::open(&database_path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);

        let outdated_tracks: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM tracks WHERE metadata_version = 0",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(outdated_tracks, 1);

        let cached_directories: i64 = database.connection.query_row(
            "SELECT COUNT(*) FROM library_directories",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(cached_directories, 0);

        let snapshot = database.file_metadata_snapshot_in_directory(&root)?;
        let state = snapshot
            .get(&super::path_to_database_key(&path))
            .expect("track snapshot should remain available");
        assert!(!state.is_unchanged(1_024, Some(1_700_000_000_000_000_000)));
        Ok(())
    }

    #[test]
    fn database_uses_unicode_sorting_and_fts_prefix_indexes() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut accented = sample_track(directory.path().join("accented.flac"), "Accented");
        accented.artist = Some("Édith Piaf".to_owned());
        accented.album_artist = Some("Édith Piaf".to_owned());
        accented.album = Some("La Vie".to_owned());
        let mut cyrillic = sample_track(directory.path().join("cyrillic.flac"), "Cyrillic");
        cyrillic.artist = Some("Мумий Тролль".to_owned());
        cyrillic.album_artist = Some("Мумий Тролль".to_owned());
        cyrillic.album = Some("Морская".to_owned());
        database.index_track(&accented)?;
        database.index_track(&cyrillic)?;

        let matched_artist: i64 = database.connection.query_row(
            "SELECT id FROM artists WHERE name = ?1 COLLATE NEYVA_NOCASE",
            ["ÉDITH PIAF"],
            |row| row.get(0),
        )?;
        let stored_artist: String = database.connection.query_row(
            "SELECT name FROM artists WHERE id = ?1",
            [matched_artist],
            |row| row.get(0),
        )?;
        assert_eq!(stored_artist, "Édith Piaf");

        let sorted_artists = database
            .connection
            .prepare("SELECT name FROM artists ORDER BY name COLLATE NEYVA_NOCASE")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(sorted_artists, vec!["Édith Piaf", "Мумий Тролль"]);

        for table in ["tracks_fts", "collection_fts"] {
            let sql: String = database.connection.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )?;
            assert!(sql.contains("prefix = '2 3'"), "{sql}");
        }

        let cache_size: i64 =
            database
                .connection
                .pragma_query_value(None, "cache_size", |row| row.get(0))?;
        let temp_store: i64 =
            database
                .connection
                .pragma_query_value(None, "temp_store", |row| row.get(0))?;
        assert_eq!(cache_size, -16_384);
        assert_eq!(temp_store, 2);
        Ok(())
    }

    #[test]
    fn migrates_version_eleven_database_with_collection_listing_indexes() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let mut database = Database::open(&database_path)?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;
        index_collection_artwork_track(
            &mut database,
            &root,
            "Migration Artist",
            "Migration Album",
            "Migration Genre",
        )?;
        drop(database);

        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "DROP INDEX idx_artists_name;
             DROP INDEX idx_albums_title;
             DROP INDEX idx_genres_name;
             DROP INDEX idx_playlist_tracks_track_id;
             DROP TABLE collection_fts_entities;
             DROP TABLE standalone_library_files;
             DELETE FROM schema_migrations WHERE version IN (12, 13, 14, 15, 16, 17, 18, 19);
             PRAGMA user_version = 11;",
        )?;
        drop(connection);

        let database = Database::open(&database_path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        for index in ["idx_artists_name", "idx_albums_title", "idx_genres_name"] {
            let exists: i64 = database.connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )?;
            assert_eq!(exists, 1, "{index}");
        }

        let artist_plan_sql = "EXPLAIN QUERY PLAN
            WITH artist_page AS MATERIALIZED (
                SELECT a.id, a.name
                FROM artists AS a INDEXED BY idx_artists_name
                WHERE (
                    EXISTS (SELECT 1 FROM tracks t WHERE t.artist_id = a.id)
                    OR EXISTS (SELECT 1 FROM track_artists ta WHERE ta.artist_id = a.id)
                    OR EXISTS (
                        SELECT 1 FROM albums al
                        JOIN tracks t ON t.album_id = al.id
                        WHERE al.artist_id = a.id
                    )
                )
                AND a.name COLLATE NEYVA_NOCASE >= 'A'
                AND (
                    a.name COLLATE NEYVA_NOCASE > 'A'
                    OR (a.name COLLATE NEYVA_NOCASE = 'A' AND a.id > 0)
                )
                ORDER BY a.name COLLATE NEYVA_NOCASE, a.id
                LIMIT 10
            )
            SELECT page.id, page.name,
                (SELECT COUNT(*) FROM (
                    SELECT t.id AS track_id FROM tracks t WHERE t.artist_id = page.id
                    UNION
                    SELECT ta.track_id FROM track_artists ta WHERE ta.artist_id = page.id
                    UNION
                    SELECT t.id FROM albums al
                    JOIN tracks t ON t.album_id = al.id
                    WHERE al.artist_id = page.id
                ))
            FROM artist_page page
            ORDER BY page.name COLLATE NEYVA_NOCASE, page.id";
        let artist_plan = database
            .connection
            .prepare(artist_plan_sql)?
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            artist_plan.contains("SEARCH a USING COVERING INDEX idx_artists_name"),
            "{artist_plan}"
        );
        assert!(
            artist_plan.contains("SEARCH t USING COVERING INDEX idx_tracks_artist_id"),
            "{artist_plan}"
        );
        assert!(
            artist_plan.contains("SEARCH ta USING COVERING INDEX idx_track_artists_artist_id"),
            "{artist_plan}"
        );

        let album_plan_sql = "EXPLAIN QUERY PLAN
            WITH album_page AS MATERIALIZED (
                SELECT al.id, al.title, al.artist_id
                FROM albums AS al INDEXED BY idx_albums_title
                WHERE EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = al.id)
                    AND al.title COLLATE NEYVA_NOCASE >= 'A'
                    AND (
                        al.title COLLATE NEYVA_NOCASE > 'A'
                        OR (al.title COLLATE NEYVA_NOCASE = 'A' AND al.id > 0)
                    )
                ORDER BY al.title COLLATE NEYVA_NOCASE, al.id
                LIMIT 10
            ),
            ranked_tracks AS MATERIALIZED (
                SELECT
                    t.album_id,
                    t.file_path,
                    t.artist_id,
                    COUNT(*) OVER (PARTITION BY t.album_id) AS track_count,
                    ROW_NUMBER() OVER (
                        PARTITION BY t.album_id
                        ORDER BY t.disc_number, t.track_number, t.title COLLATE NEYVA_NOCASE, t.file_path
                    ) AS track_position
                FROM album_page AS page
                CROSS JOIN tracks AS t INDEXED BY idx_tracks_album_id
                WHERE t.album_id = page.id
            )
            SELECT page.id, page.title,
                COALESCE(album_artist.name, first_artist.name, 'Various artists'),
                first_track.track_count, first_track.file_path
            FROM album_page AS page
            JOIN ranked_tracks AS first_track
                ON first_track.album_id = page.id AND first_track.track_position = 1
            LEFT JOIN artists AS album_artist ON album_artist.id = page.artist_id
            LEFT JOIN artists AS first_artist ON first_artist.id = first_track.artist_id
            ORDER BY page.title COLLATE NEYVA_NOCASE, page.id";
        let album_plan = database
            .connection
            .prepare(album_plan_sql)?
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            album_plan.contains("SEARCH al USING INDEX idx_albums_title"),
            "{album_plan}"
        );
        assert!(
            album_plan.contains("SEARCH t USING INDEX idx_tracks_album_id"),
            "{album_plan}"
        );

        let genre_plan_sql = "EXPLAIN QUERY PLAN
            WITH genre_page AS MATERIALIZED (
                SELECT g.id, g.name
                FROM genres AS g INDEXED BY idx_genres_name
                WHERE EXISTS (
                    SELECT 1 FROM track_genres tg WHERE tg.genre_id = g.id
                )
                    AND g.name COLLATE NEYVA_NOCASE >= 'A'
                    AND (
                        g.name COLLATE NEYVA_NOCASE > 'A'
                        OR (g.name COLLATE NEYVA_NOCASE = 'A' AND g.id > 0)
                    )
                ORDER BY g.name COLLATE NEYVA_NOCASE, g.id
                LIMIT 10
            )
            SELECT page.id, page.name,
                (SELECT COUNT(*) FROM track_genres tg WHERE tg.genre_id = page.id)
            FROM genre_page AS page
            ORDER BY page.name COLLATE NEYVA_NOCASE, page.id";
        let genre_plan = database
            .connection
            .prepare(genre_plan_sql)?
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            genre_plan.contains("SEARCH g USING COVERING INDEX idx_genres_name"),
            "{genre_plan}"
        );
        assert!(
            genre_plan.contains("SEARCH tg USING COVERING INDEX idx_track_genres_genre_id"),
            "{genre_plan}"
        );
        Ok(())
    }

    #[test]
    fn migrates_version_ten_database_with_track_listing_index() -> Result<()> {
        let directory = tempdir()?;
        let database_path = directory.path().join("library.sqlite3");
        let mut database = Database::open(&database_path)?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;

        let first = sample_track(root.join("z.flac"), "Shared Title");
        let mut second = sample_track(root.join("a.flac"), "Shared Title");
        second.title = "shared title".to_owned();
        let third = sample_track(root.join("m.flac"), "Alpha");
        database.index_track(&first)?;
        database.index_track(&second)?;
        database.index_track(&third)?;
        drop(database);

        let connection = Connection::open(&database_path)?;
        connection.execute_batch(
            "DROP INDEX idx_tracks_title_file_path;
             DROP INDEX idx_artists_name;
             DROP INDEX idx_albums_title;
             DROP INDEX idx_genres_name;
             DROP INDEX idx_playlist_tracks_track_id;
             DROP TABLE collection_fts_entities;
             DROP TABLE standalone_library_files;
             DELETE FROM schema_migrations WHERE version IN (11, 12, 13, 14, 15, 16, 17, 18, 19);
             PRAGMA user_version = 10;",
        )?;
        drop(connection);

        let database = Database::open(&database_path)?;
        assert_eq!(database.schema_version()?, DATABASE_SCHEMA_VERSION);
        let index_sql: Option<String> = database.connection.query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND name = 'idx_tracks_title_file_path'",
            [],
            |row| row.get(0),
        )?;
        assert!(
            index_sql
                .as_deref()
                .is_some_and(|sql| sql.contains("title COLLATE NEYVA_NOCASE, file_path"))
        );

        let indexed_track_select = TRACK_SELECT.replacen(
            "FROM tracks t",
            "FROM tracks t INDEXED BY idx_tracks_title_file_path",
            1,
        );
        let plan_sql = format!(
            "EXPLAIN QUERY PLAN {indexed_track_select}
             ORDER BY t.title COLLATE NEYVA_NOCASE, t.file_path
             LIMIT 100"
        );
        let mut statement = database.connection.prepare(&plan_sql)?;
        let plan = statement
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(
            plan.lines().next().is_some_and(|detail| {
                detail.contains("SCAN t USING INDEX idx_tracks_title_file_path")
            }),
            "{plan}"
        );

        let tracks = database.search_tracks("", 10, 0)?;
        let actual_paths = tracks
            .into_iter()
            .map(|track| track.file_path)
            .collect::<Vec<_>>();
        let expected_paths = [
            root.join("m.flac"),
            root.join("a.flac"),
            root.join("z.flac"),
        ]
        .into_iter()
        .map(|path| path_to_database_key(&path))
        .collect::<Vec<_>>();
        assert_eq!(actual_paths, expected_paths);
        Ok(())
    }

    #[test]
    fn artist_search_uses_the_album_artist_index() -> Result<()> {
        let directory = tempdir()?;
        let database = Database::open(&directory.path().join("library.sqlite3"))?;
        let mut statement = database
            .connection
            .prepare("EXPLAIN QUERY PLAN SELECT id FROM albums WHERE artist_id = ?1")?;
        let plan = statement
            .query_map([1_i64], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        assert!(plan.contains("idx_albums_artist_id"), "{plan}");
        Ok(())
    }

    #[test]
    #[ignore = "performance benchmark; run with scripts/benchmark-library.sh"]
    fn benchmarks_library_queries_at_scale() -> Result<()> {
        use std::time::Instant;

        fn write_benchmark_wave(path: &Path, payload_len: usize) -> Result<()> {
            use std::io::Write;

            let channels = 2_u16;
            let sample_rate = 44_100_u32;
            let bits_per_sample = 16_u16;
            let payload_len_u32 = u32::try_from(payload_len)?;
            let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
            let block_align = channels * bits_per_sample / 8;
            let mut file = std::fs::File::create(path)?;
            file.write_all(b"RIFF")?;
            file.write_all(&(36_u32 + payload_len_u32).to_le_bytes())?;
            file.write_all(b"WAVEfmt ")?;
            file.write_all(&16_u32.to_le_bytes())?;
            file.write_all(&1_u16.to_le_bytes())?;
            file.write_all(&channels.to_le_bytes())?;
            file.write_all(&sample_rate.to_le_bytes())?;
            file.write_all(&byte_rate.to_le_bytes())?;
            file.write_all(&block_align.to_le_bytes())?;
            file.write_all(&bits_per_sample.to_le_bytes())?;
            file.write_all(b"data")?;
            file.write_all(&payload_len_u32.to_le_bytes())?;
            file.write_all(&vec![0_u8; payload_len])?;
            Ok(())
        }

        for target in [1_000_usize, 5_000, 10_000] {
            let filesystem_directory = tempdir()?;
            let filesystem_root = filesystem_directory.path().join("Music");
            std::fs::create_dir_all(&filesystem_root)?;

            let fixture_creation_started = Instant::now();
            for index in 0..target {
                let artist_directory = filesystem_root.join(format!("Artist {:04}", index / 100));
                if index % 100 == 0 {
                    std::fs::create_dir_all(&artist_directory)?;
                }
                write_benchmark_wave(
                    &artist_directory.join(format!("Track {index:06}.wav")),
                    4_096,
                )?;
            }
            let fixture_creation_elapsed = fixture_creation_started.elapsed();

            let database_open_started = Instant::now();
            let mut filesystem_database =
                Database::open(&filesystem_directory.path().join("filesystem-scan.sqlite3"))?;
            let database_open_elapsed = database_open_started.elapsed();

            let initial_scan_started = Instant::now();
            let initial_summary =
                crate::library::scanner::scan_root(&mut filesystem_database, &filesystem_root)?;
            let initial_scan_elapsed = initial_scan_started.elapsed();
            assert_eq!(initial_summary.discovered, target);
            assert_eq!(initial_summary.indexed, target);
            assert_eq!(initial_summary.failed, 0);
            assert_eq!(initial_summary.unchanged, 0);
            assert_eq!(initial_summary.removed, 0);

            let unchanged_scan_started = Instant::now();
            let unchanged_summary = crate::library::scanner::scan_root_incremental(
                &mut filesystem_database,
                &filesystem_root,
            )?;
            let unchanged_scan_elapsed = unchanged_scan_started.elapsed();
            assert_eq!(unchanged_summary.discovered, target);
            assert_eq!(unchanged_summary.indexed, 0);
            assert_eq!(unchanged_summary.failed, 0);
            assert_eq!(unchanged_summary.unchanged, target);
            assert_eq!(unchanged_summary.removed, 0);

            let changed_track_path = filesystem_root.join("Artist 0000/Track 000000.wav");
            write_benchmark_wave(&changed_track_path, 8_192)?;
            let changed_scan_started = Instant::now();
            let changed_summary = crate::library::scanner::scan_root_incremental(
                &mut filesystem_database,
                &filesystem_root,
            )?;
            let changed_scan_elapsed = changed_scan_started.elapsed();
            assert_eq!(changed_summary.discovered, target);
            assert_eq!(changed_summary.indexed, 1);
            assert_eq!(changed_summary.failed, 0);
            assert_eq!(changed_summary.unchanged, target - 1);
            assert_eq!(changed_summary.removed, 0);
            assert_eq!(
                filesystem_database.library_counts()?.0,
                i64::try_from(target)?
            );

            let target_count = u32::try_from(target)?;
            let target_as_f64 = f64::from(target_count);
            let initial_tracks_per_second =
                target_as_f64 / initial_scan_elapsed.as_secs_f64().max(f64::EPSILON);
            let unchanged_tracks_per_second =
                target_as_f64 / unchanged_scan_elapsed.as_secs_f64().max(f64::EPSILON);

            eprintln!(
                "filesystem_scan tracks={target} directories={} fixture_create={fixture_creation_elapsed:?} database_open={database_open_elapsed:?} initial_scan={initial_scan_elapsed:?} initial_tracks_per_sec={initial_tracks_per_second:.0} initial_indexed={} unchanged_scan={unchanged_scan_elapsed:?} unchanged_tracks_per_sec={unchanged_tracks_per_second:.0} unchanged_tracks={} one_file_change_scan={changed_scan_elapsed:?} changed_indexed={} unchanged_after_change={}",
                target / 100,
                initial_summary.indexed,
                unchanged_summary.unchanged,
                changed_summary.indexed,
                changed_summary.unchanged,
            );
        }

        let directory = tempdir()?;
        let root = directory.path().join("Music");
        std::fs::create_dir_all(&root)?;
        let mut database = Database::open(&directory.path().join("benchmark.sqlite3"))?;
        let mut indexed = 0_usize;

        for target in [1_000_usize, 10_000, 50_000, 100_000, 250_000, 500_000] {
            let indexing_started = Instant::now();
            let mut scan = database.begin_library_scan()?;
            for index in 0..indexed {
                scan.remember_file(&root.join(format!("track-{index:06}.flac")))?;
            }
            for index in indexed..target {
                let artist = format!("Benchmark Artist {}", index / 1_000);
                let album = format!("Benchmark Album {}", index / 12);
                let path = root.join(format!("track-{index:06}.flac"));
                let mut track = sample_track(path, &format!("Benchmark Track {index:06}"));
                track.artist = Some(artist.clone());
                track.album_artist = Some(artist);
                track.album = Some(album);
                track.genres = if index % 2 == 0 {
                    vec!["Electronic".to_owned(), "Ambient".to_owned()]
                } else {
                    vec!["Rock".to_owned(), "Alternative".to_owned()]
                };
                track.track_number = Some((index % 12 + 1) as u32);
                scan.index_track(&track)?;
            }
            scan.finish(&root)?;
            let indexing_elapsed = indexing_started.elapsed();
            indexed = target;

            let listing_started = Instant::now();
            let listing = database.search_tracks("", 100, 0)?;
            let listing_elapsed = listing_started.elapsed();
            assert_eq!(listing.len(), 100);

            let search_started = Instant::now();
            let page = database.search_tracks("benchmark", 100, 0)?;
            let search_elapsed = search_started.elapsed();
            assert_eq!(page.len(), 100);

            let selective_query = format!("{:03}", (target - 1) / 1_000);
            let selective_search_started = Instant::now();
            let selective_search = database.search_tracks(&selective_query, 100, 0)?;
            let selective_search_elapsed = selective_search_started.elapsed();
            assert_eq!(selective_search.len(), 100);

            let short_search_started = Instant::now();
            let short_search = database.search_tracks("B", 100, 0)?;
            let short_search_elapsed = short_search_started.elapsed();
            assert_eq!(short_search.len(), 100);

            let short_unified_started = Instant::now();
            let short_unified = database.search_library("B", 10)?;
            let short_unified_elapsed = short_unified_started.elapsed();
            assert!(!short_unified.tracks.is_empty());
            assert!(!short_unified.artists.is_empty());

            let artist_id: i64 = database.connection.query_row(
                "SELECT id FROM artists WHERE name = 'Benchmark Artist 0'",
                [],
                |row| row.get(0),
            )?;
            let artist_page_started = Instant::now();
            let artist_page = database.tracks_by_artist_page(artist_id, 100, None)?;
            let artist_page_elapsed = artist_page_started.elapsed();
            assert_eq!(artist_page.tracks.len(), 100);
            let legacy_artist_page = database.tracks_by_artist(artist_id, 100, 0)?;
            assert_eq!(
                artist_page
                    .tracks
                    .iter()
                    .map(|track| track.id)
                    .collect::<Vec<_>>(),
                legacy_artist_page
                    .iter()
                    .map(|track| track.id)
                    .collect::<Vec<_>>()
            );

            let unified_query = format!("Benchmark Artist {}", target / 2_000);
            let unified_started = Instant::now();
            let unified = database.search_library(&unified_query, 10)?;
            let unified_elapsed = unified_started.elapsed();
            assert!(!unified.tracks.is_empty());
            assert!(!unified.artists.is_empty());
            assert!(!unified.albums.is_empty());

            let artists_started = Instant::now();
            let artists = database.list_artists_page(101, None)?;
            let artists_elapsed = artists_started.elapsed();

            let albums_started = Instant::now();
            let albums = database.list_albums_with_artwork_page(101, None)?;
            let albums_elapsed = albums_started.elapsed();

            let genres_started = Instant::now();
            let genres = database.list_genres_page(101, None)?;
            let genres_elapsed = genres_started.elapsed();

            let (_, artist_count, album_count, genre_count) = database.library_counts()?;
            assert_eq!(artists.len(), 101.min(artist_count as usize));
            assert_eq!(albums.len(), 101.min(album_count as usize));
            assert_eq!(genres.len(), 101.min(genre_count as usize));

            eprintln!(
                "tracks={target} index_and_finalize={indexing_elapsed:?} list_100={listing_elapsed:?} search_100={search_elapsed:?} search_3_char_1000_matches={selective_search_elapsed:?} search_1_char_100={short_search_elapsed:?} unified_search_1_char={short_unified_elapsed:?} large_artist_page_100={artist_page_elapsed:?} unified_search={unified_elapsed:?} unified_counts=({},{},{},{},{}) artists_total={artist_count} artists_page_101={} artists_query={artists_elapsed:?} albums_total={album_count} albums_page_101={} albums_query={albums_elapsed:?} genres_total={genre_count} genres_page_101={} genres_query={genres_elapsed:?}",
                unified.tracks.len(),
                unified.artists.len(),
                unified.albums.len(),
                unified.genres.len(),
                unified.playlists.len(),
                artists.len(),
                albums.len(),
                genres.len(),
            );

            if target == 500_000 {
                let deep_offset_started = Instant::now();
                let deep_page = database.search_tracks("", 100, 400_000)?;
                let deep_offset_elapsed = deep_offset_started.elapsed();
                assert_eq!(deep_page.len(), 100);

                let unchanged_scan_started = Instant::now();
                let mut unchanged_scan = database.begin_library_scan()?;
                for index in 0..indexed {
                    unchanged_scan.remember_file(&root.join(format!("track-{index:06}.flac")))?;
                }
                let unchanged_scan_removed = unchanged_scan.finish(&root)?;
                let unchanged_scan_elapsed = unchanged_scan_started.elapsed();
                assert_eq!(unchanged_scan_removed, 0);

                for index in 0..2 {
                    let mut track = sample_track(
                        root.join(format!("compilation-{index}.flac")),
                        &format!("Compilation Track {index}"),
                    );
                    track.artist = Some(format!("Compilation Performer {index}"));
                    track.album_artist = track.artist.clone();
                    track.album = Some("Benchmark Compilation".to_owned());
                    track.track_number = Some(index + 1);
                    database.index_track(&track)?;
                }
                let mut compilation_track =
                    sample_track(root.join("compilation-2.flac"), "Compilation Track 2");
                compilation_track.artist = Some("Compilation Performer 2".to_owned());
                compilation_track.album_artist = compilation_track.artist.clone();
                compilation_track.album = Some("Benchmark Compilation".to_owned());
                compilation_track.track_number = Some(3);
                let compilation_started = Instant::now();
                database.index_track(&compilation_track)?;
                let compilation_elapsed = compilation_started.elapsed();
                assert_eq!(database.search_tracks("Various", 10, 0)?.len(), 3);

                let deletion_playlist = database.create_playlist("Benchmark Deletion")?;
                let deletion_ids = {
                    let mut statement = database
                        .connection
                        .prepare("SELECT id FROM tracks ORDER BY id LIMIT 100000")?;
                    statement
                        .query_map([], |row| row.get::<_, i64>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                assert_eq!(deletion_ids.len(), 100_000);
                database.add_tracks_to_playlist(deletion_playlist, &deletion_ids)?;
                let deletion_paths = (0..100_000)
                    .map(|index| {
                        super::path_to_database_key(&root.join(format!("track-{index:06}.flac")))
                    })
                    .collect::<Vec<_>>();
                let deletion_started = Instant::now();

                let transaction_started = Instant::now();
                let transaction = database.connection.transaction()?;
                let transaction_elapsed = transaction_started.elapsed();

                let track_id_staging_started = Instant::now();
                stage_library_delta_removed_tracks(&transaction, &deletion_paths)?;
                let track_id_staging_elapsed = track_id_staging_started.elapsed();

                let fts_and_relations_delete_started = Instant::now();
                prepare_staged_library_track_deletion(&transaction)?;
                let fts_and_relations_delete_elapsed = fts_and_relations_delete_started.elapsed();

                let track_delete_started = Instant::now();
                let removed = delete_staged_library_tracks(&transaction)?;
                let track_delete_elapsed = track_delete_started.elapsed();

                let staged_ids_cleanup_started = Instant::now();
                clear_staged_library_delta_removed_tracks(&transaction)?;
                let staged_ids_cleanup_elapsed = staged_ids_cleanup_started.elapsed();

                let compilation_merge_started = Instant::now();
                let changed_track_ids = merge_compilation_albums(&transaction)?;
                let compilation_merge_elapsed = compilation_merge_started.elapsed();

                let changed_track_fts_started = Instant::now();
                refresh_track_search_index_entries_with_credits(&transaction, &changed_track_ids)?;
                let changed_track_fts_elapsed = changed_track_fts_started.elapsed();

                let orphan_cleanup_started = Instant::now();
                let removed_collections = cleanup_orphan_collections(&transaction)?;
                let orphan_cleanup_elapsed = orphan_cleanup_started.elapsed();

                let transaction_commit_started = Instant::now();
                transaction.commit()?;
                let transaction_commit_elapsed = transaction_commit_started.elapsed();

                let post_commit_maintenance_started = Instant::now();
                database.maintain_after_write(
                    removed.saturating_add(changed_track_ids.len()),
                    removed_collections.0 + removed_collections.1 + removed_collections.2,
                );
                let post_commit_maintenance_elapsed = post_commit_maintenance_started.elapsed();
                let deletion_elapsed = deletion_started.elapsed();

                assert_eq!(removed, 100_000);
                assert!(
                    database
                        .playlist_summary_by_id(deletion_playlist)?
                        .is_some_and(|playlist| playlist.track_count == 0)
                );

                eprintln!(
                    "deep_offset_400k={deep_offset_elapsed:?} unchanged_rescan={unchanged_scan_elapsed:?} compilation_merge_trigger_track={compilation_elapsed:?} delete_100k_total={deletion_elapsed:?} delete_transaction_begin={transaction_elapsed:?} delete_track_id_staging={track_id_staging_elapsed:?} delete_fts_and_dependent_rows={fts_and_relations_delete_elapsed:?} delete_tracks_parent_restore_triggers={track_delete_elapsed:?} delete_staged_ids_cleanup={staged_ids_cleanup_elapsed:?} delete_compilation_merge={compilation_merge_elapsed:?} delete_changed_track_fts={changed_track_fts_elapsed:?} delete_orphan_collection_cleanup={orphan_cleanup_elapsed:?} delete_transaction_commit={transaction_commit_elapsed:?} delete_post_commit_fts_maintenance={post_commit_maintenance_elapsed:?}"
                );
            }
        }

        Ok(())
    }
    #[test]
    fn standalone_file_tracking_cascades_with_library_membership() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let path = directory.path().join("standalone.flac");
        let track_id = database.index_track(&sample_track(path.clone(), "Standalone"))?;

        database.add_standalone_library_file(&path, 42)?;
        assert_eq!(
            database.standalone_library_files()?,
            vec![(path.clone(), 42)]
        );

        assert!(database.exclude_path(&path)?);
        assert!(database.standalone_library_files()?.is_empty());
        assert!(database.track_by_id(track_id)?.is_none());
        Ok(())
    }

    #[test]
    fn standalone_file_survives_removal_of_its_parent_library_root() -> Result<()> {
        let directory = tempdir()?;
        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let root = directory.path().join("Music");
        let path = root.join("track.flac");
        let track_id = database.index_track(&sample_track(path.clone(), "Standalone"))?;
        database.add_standalone_library_file(&path, 42)?;

        database.remove_path_except(&root, &[])?;

        assert_eq!(database.track_id_for_path(&path)?, Some(track_id));
        assert_eq!(database.standalone_library_files()?, vec![(path, 42)]);
        Ok(())
    }
}
