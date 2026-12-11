use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::database::{Database, LibraryScanTransaction, path_to_database_key};
use crate::library::metadata;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanSummary {
    pub discovered: usize,
    pub indexed: usize,
    pub failed: usize,
    pub unchanged: usize,
    pub removed: usize,
}

const INDEX_BATCH_SIZE: usize = 128;

const AUDIO_EXTENSIONS: &[&str] = &[
    "aac", "aif", "aiff", "caf", "flac", "m4a", "m4b", "mka", "mp1", "mp2", "mp3", "mp4", "oga",
    "ogg", "opus", "wav", "wave", "weba", "webm",
];

pub(crate) fn is_audio_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            let extension = extension.to_ascii_lowercase();
            AUDIO_EXTENSIONS.contains(&extension.as_str())
        })
}

pub(crate) fn scan_root(database: &mut Database, root: &Path) -> Result<ScanSummary> {
    scan_root_with_mode(database, root, false)
}

pub(crate) fn scan_root_incremental(database: &mut Database, root: &Path) -> Result<ScanSummary> {
    scan_root_with_mode(database, root, true)
}

fn scan_root_with_mode(
    database: &mut Database,
    root: &Path,
    incremental: bool,
) -> Result<ScanSummary> {
    let root = root
        .canonicalize()
        .with_context(|| format!("Failed to resolve music folder {}", root.display()))?;
    if !root.is_dir() {
        anyhow::bail!("Music folder is not a directory: {}", root.display());
    }

    let mut transaction = database.begin_library_scan()?;
    let mut summary = ScanSummary::default();
    scan_root_directory(&mut transaction, &root, &mut summary, incremental)?;
    summary.removed = transaction.finish(&root)?;
    tracing::info!(
        root = %root.display(),
        incremental,
        discovered = summary.discovered,
        indexed = summary.indexed,
        failed = summary.failed,
        unchanged = summary.unchanged,
        removed = summary.removed,
        "Music library scan completed"
    );
    Ok(summary)
}

pub(crate) fn refresh_root(database: &mut Database, root: &Path) -> Result<ScanSummary> {
    scan_root(database, root)
}

pub(crate) fn index_directory(database: &mut Database, directory: &Path) -> Result<ScanSummary> {
    let directory = directory
        .canonicalize()
        .with_context(|| format!("Failed to resolve directory {}", directory.display()))?;
    let mut summary = ScanSummary::default();
    let mut batch = Vec::with_capacity(INDEX_BATCH_SIZE);
    index_directory_recursive(database, &directory, &mut batch, &mut summary)?;
    flush_index_batch(database, &mut batch, &mut summary, true)?;
    Ok(summary)
}

pub(crate) fn index_file(database: &mut Database, path: &Path) -> Result<bool> {
    let summary = index_files(database, &[path.to_path_buf()])?;
    if summary.failed > 0 {
        anyhow::bail!("Could not index changed audio file {}", path.display());
    }
    Ok(summary.indexed > 0)
}

pub(crate) fn register_standalone_library_track(
    database: &mut Database,
    path: &Path,
) -> Result<()> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Failed to resolve audio file {}", path.display()))?;
    if !is_audio_candidate(&path) {
        anyhow::bail!("Unsupported audio file: {}", path.display());
    }
    if database.track_id_for_path(&path)?.is_none() {
        anyhow::bail!("The selected audio file is not indexed in the Library");
    }

    let parent = path
        .parent()
        .context("The selected audio file has no parent directory")?;
    let device_id = fs::metadata(parent)
        .with_context(|| {
            format!(
                "Failed to inspect audio file directory {}",
                parent.display()
            )
        })?
        .dev();
    database.add_standalone_library_file(&path, device_id)
}

pub(crate) fn add_track_to_library(database: &mut Database, path: &Path) -> Result<bool> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Failed to resolve audio file {}", path.display()))?;
    if !is_audio_candidate(&path) {
        anyhow::bail!("Unsupported audio file: {}", path.display());
    }

    database.include_path(&path)?;
    if database.track_id_for_path(&path)?.is_some() {
        register_standalone_library_track(database, &path)?;
        return Ok(false);
    }

    let indexed = index_file(database, &path)?;
    if database.track_id_for_path(&path)?.is_none() {
        anyhow::bail!("The selected audio file could not be added to the Library");
    }
    register_standalone_library_track(database, &path)?;
    Ok(indexed)
}

pub(crate) fn index_files(database: &mut Database, paths: &[PathBuf]) -> Result<ScanSummary> {
    let mut grouped_paths: BTreeMap<PathBuf, Vec<(PathBuf, fs::Metadata)>> = BTreeMap::new();
    let mut summary = ScanSummary::default();

    for path in paths {
        if !is_audio_candidate(path) {
            continue;
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                summary.failed += 1;
                tracing::warn!(path = %path.display(), %error, "Could not inspect a changed audio file");
                continue;
            }
        };
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                summary.failed += 1;
                tracing::warn!(path = %path.display(), %error, "Could not resolve a changed audio file");
                continue;
            }
        };
        let Some(directory) = path.parent() else {
            continue;
        };
        grouped_paths
            .entry(directory.to_path_buf())
            .or_default()
            .push((path, metadata));
    }

    let mut batch = Vec::with_capacity(INDEX_BATCH_SIZE);
    for (directory, files) in grouped_paths {
        let snapshot = database.file_metadata_snapshot_in_directory(&directory)?;
        for (path, file_metadata) in files {
            summary.discovered += 1;
            if database.is_path_excluded(&path)? {
                continue;
            }
            let modified_at_unix_ns = file_metadata
                .modified()
                .ok()
                .and_then(system_time_to_unix_nanos);
            let path_key = path_to_database_key(&path);
            if snapshot
                .get(&path_key)
                .is_some_and(|state| state.is_unchanged(file_metadata.len(), modified_at_unix_ns))
            {
                summary.unchanged += 1;
                continue;
            }

            match metadata::extract(&path) {
                Ok(track) => {
                    batch.push(track);
                    if batch.len() >= INDEX_BATCH_SIZE {
                        flush_index_batch(database, &mut batch, &mut summary, false)?;
                    }
                }
                Err(error) => {
                    summary.failed += 1;
                    tracing::warn!(path = %path.display(), %error, "Could not read changed audio metadata");
                }
            }
        }
    }

    flush_index_batch(database, &mut batch, &mut summary, true)?;
    Ok(summary)
}

pub(crate) fn remove_path(database: &mut Database, path: &Path, directory: bool) -> Result<usize> {
    database.remove_path(path, directory)
}

fn system_time_to_unix_nanos(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).ok(),
        Err(error) => i64::try_from(error.duration().as_nanos())
            .ok()
            .map(|nanoseconds| -nanoseconds),
    }
}

fn directory_mtime(directory: &Path) -> Option<i64> {
    fs::metadata(directory)
        .ok()?
        .modified()
        .ok()
        .and_then(system_time_to_unix_nanos)
}

fn scan_root_directory(
    transaction: &mut LibraryScanTransaction<'_>,
    directory: &Path,
    summary: &mut ScanSummary,
    incremental: bool,
) -> Result<()> {
    if incremental && transaction.directory_is_unchanged(directory, directory_mtime(directory))? {
        tracing::trace!(
            path = %directory.display(),
            "Verifying file metadata in an unchanged library directory"
        );
    }
    let mut snapshot = Some(transaction.file_metadata_snapshot_in_directory(directory)?);
    let entries = fs::read_dir(directory)
        .with_context(|| format!("Failed to read music folder {}", directory.display()))?;
    let mut child_directories = Vec::new();

    for entry in entries {
        let entry =
            entry.with_context(|| format!("Failed to read an entry in {}", directory.display()))?;
        let path: PathBuf = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            child_directories.push(path);
            continue;
        }
        if !file_type.is_file() || !is_audio_candidate(&path) {
            continue;
        }

        summary.discovered += 1;
        if transaction.is_path_excluded(&path)? {
            continue;
        }
        let file_metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                summary.failed += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let modified_at_unix_ns = file_metadata
            .modified()
            .ok()
            .and_then(system_time_to_unix_nanos);
        let path_key = path_to_database_key(&path);
        if snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.remove(&path_key))
            .is_some_and(|state| state.is_unchanged(file_metadata.len(), modified_at_unix_ns))
        {
            transaction.remember_file(&path)?;
            summary.unchanged += 1;
            continue;
        }

        match metadata::extract(&path) {
            Ok(track) => {
                transaction.index_track(&track)?;
                summary.indexed += 1;
            }
            Err(error) => {
                transaction.remember_file(&path)?;
                summary.failed += 1;
                tracing::warn!(path = %path.display(), %error, "Could not read audio metadata");
            }
        }
    }

    drop(snapshot);
    for child_directory in child_directories {
        scan_root_directory(transaction, &child_directory, summary, incremental)?;
    }
    transaction.remember_directory(directory, directory_mtime(directory))?;

    Ok(())
}

fn index_directory_recursive(
    database: &mut Database,
    directory: &Path,
    batch: &mut Vec<crate::database::ScannedTrack>,
    summary: &mut ScanSummary,
) -> Result<()> {
    let snapshot = database.file_metadata_snapshot_in_directory(directory)?;
    let entries = fs::read_dir(directory)
        .with_context(|| format!("Failed to read library directory {}", directory.display()))?;
    let mut child_directories = Vec::new();

    for entry in entries {
        let entry =
            entry.with_context(|| format!("Failed to read an entry in {}", directory.display()))?;
        let path: PathBuf = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            child_directories.push(path);
            continue;
        }
        if !file_type.is_file() || !is_audio_candidate(&path) {
            continue;
        }

        summary.discovered += 1;
        if database.is_path_excluded(&path)? {
            continue;
        }
        let file_metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                summary.failed += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let modified_at_unix_ns = file_metadata
            .modified()
            .ok()
            .and_then(system_time_to_unix_nanos);
        let path_key = path_to_database_key(&path);
        if snapshot
            .get(&path_key)
            .is_some_and(|state| state.is_unchanged(file_metadata.len(), modified_at_unix_ns))
        {
            summary.unchanged += 1;
            continue;
        }

        match metadata::extract(&path) {
            Ok(track) => {
                batch.push(track);
                if batch.len() >= INDEX_BATCH_SIZE {
                    flush_index_batch(database, batch, summary, false)?;
                }
            }
            Err(error) => {
                summary.failed += 1;
                tracing::warn!(path = %path.display(), %error, "Could not index audio file");
            }
        }
    }

    drop(snapshot);
    for child_directory in child_directories {
        index_directory_recursive(database, &child_directory, batch, summary)?;
    }

    Ok(())
}

fn flush_index_batch(
    database: &mut Database,
    batch: &mut Vec<crate::database::ScannedTrack>,
    summary: &mut ScanSummary,
    finalize: bool,
) -> Result<()> {
    if batch.is_empty() {
        if finalize && summary.indexed > 0 {
            database.finalize_library_batch()?;
        }
        return Ok(());
    }
    let indexed = batch.len();
    if finalize {
        database.apply_library_delta(batch, &[])?;
    } else {
        database.apply_library_batch(batch)?;
    }
    batch.clear();
    summary.indexed += indexed;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    use anyhow::Result;
    use tempfile::tempdir;

    use super::{
        add_track_to_library, index_directory, index_file, is_audio_candidate, refresh_root,
        scan_root, scan_root_incremental,
    };
    use crate::database::Database;

    fn write_test_wave(path: &std::path::Path) -> Result<()> {
        let channels = 2_u16;
        let sample_rate = 44_100_u32;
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
    fn recognizes_common_audio_extensions_case_insensitively() {
        assert!(is_audio_candidate(std::path::Path::new("track.FLAC")));
        assert!(is_audio_candidate(std::path::Path::new("track.mp3")));
        assert!(is_audio_candidate(std::path::Path::new("concert.mka")));
        assert!(is_audio_candidate(std::path::Path::new("disc.mp1")));
        assert!(!is_audio_candidate(std::path::Path::new("cover.jpg")));
        assert!(is_audio_candidate(std::path::Path::new("stream.opus")));
        assert!(!is_audio_candidate(std::path::Path::new("track")));
    }

    #[test]
    fn recursively_indexes_supported_files_and_prunes_missing_tracks() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        let nested = root.join("Live");
        fs::create_dir_all(&nested)?;
        let wave = nested.join("Concert.wav");
        write_test_wave(&wave)?;
        fs::write(root.join("notes.txt"), "not music")?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first = scan_root(&mut database, &root)?;
        assert_eq!(first.discovered, 1);
        assert_eq!(first.indexed, 1);
        assert_eq!(first.unchanged, 0);
        assert_eq!(database.search_tracks("concert", 10, 0)?.len(), 1);

        let repeated = scan_root(&mut database, &root)?;
        assert_eq!(repeated.indexed, 0);
        assert_eq!(repeated.unchanged, 1);

        fs::remove_file(&wave)?;
        let second = scan_root(&mut database, &root)?;
        assert_eq!(second.removed, 1);
        assert!(database.search_tracks("concert", 10, 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn manual_refresh_only_indexes_new_tracks_and_removes_missing_tracks() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        fs::create_dir_all(&root)?;

        let existing = root.join("Existing.wav");
        let removed = root.join("Removed.wav");
        let outside_root = directory.path().join("Music Archive");
        let outside = outside_root.join("Outside.wav");
        fs::create_dir_all(&outside_root)?;
        write_test_wave(&existing)?;
        write_test_wave(&removed)?;
        write_test_wave(&outside)?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        scan_root(&mut database, &root)?;
        scan_root(&mut database, &outside_root)?;
        let original_size = fs::metadata(&existing)?.len();

        let mut existing_file = fs::OpenOptions::new().append(true).open(&existing)?;
        existing_file.write_all(b"changed while Neyva was closed")?;
        fs::remove_file(&removed)?;

        let added_directory = root.join("New Folder");
        fs::create_dir_all(&added_directory)?;
        let added = added_directory.join("Added.wav");
        write_test_wave(&added)?;

        let summary = refresh_root(&mut database, &root)?;

        assert_eq!(summary.discovered, 2);
        assert_eq!(summary.indexed, 2);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.removed, 1);
        assert_eq!(database.search_tracks("existing", 10, 0)?.len(), 1);
        assert_eq!(database.search_tracks("added", 10, 0)?.len(), 1);
        assert!(database.search_tracks("removed", 10, 0)?.is_empty());
        assert_eq!(database.search_tracks("outside", 10, 0)?.len(), 1);
        assert!(
            database.search_tracks("existing", 10, 0)?[0]
                .file_size_bytes
                .is_some_and(|size| size > original_size)
        );
        Ok(())
    }

    #[test]
    fn excluded_tracks_stay_out_of_scans_until_explicitly_included() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        fs::create_dir_all(&root)?;
        let wave = root.join("ignored.wav");
        write_test_wave(&wave)?;
        let wave = wave.canonicalize()?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        assert!(index_file(&mut database, &wave)?);
        assert_eq!(database.search_tracks("ignored", 10, 0)?.len(), 1);

        assert!(database.exclude_path(&wave)?);
        assert!(database.is_path_excluded(&wave)?);
        assert_eq!(database.search_tracks("ignored", 10, 0)?.len(), 0);
        assert!(!index_file(&mut database, &wave)?);

        let scan = scan_root(&mut database, &root)?;
        assert_eq!(scan.indexed, 0);
        assert_eq!(scan.unchanged, 0);
        assert_eq!(database.search_tracks("ignored", 10, 0)?.len(), 0);

        assert!(database.include_path(&wave)?);
        assert!(!database.is_path_excluded(&wave)?);
        assert!(index_file(&mut database, &wave)?);
        assert_eq!(database.search_tracks("ignored", 10, 0)?.len(), 1);
        assert!(wave.is_file());
        Ok(())
    }

    #[test]
    fn changed_file_batch_only_reindexes_files_in_the_event_set() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        fs::create_dir_all(&root)?;
        let first = root.join("First.wav");
        let second = root.join("Second.wav");
        let third = root.join("Third.wav");
        for path in [&first, &second, &third] {
            write_test_wave(path)?;
        }

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        scan_root(&mut database, &root)?;

        let mut changed = fs::OpenOptions::new().append(true).open(&second)?;
        changed.write_all(b"updated tag data")?;

        let summary = super::index_files(&mut database, std::slice::from_ref(&second))?;
        assert_eq!(summary.discovered, 1);
        assert_eq!(summary.indexed, 1);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(database.library_counts()?.0, 3);
        Ok(())
    }

    #[test]
    fn incremental_scan_skips_unchanged_directories_and_tracks_nested_changes() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        let album = root.join("Artist").join("Album");
        fs::create_dir_all(&album)?;
        let first = root.join("Root Track.wav");
        let second = album.join("Album Track.wav");
        write_test_wave(&first)?;
        write_test_wave(&second)?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let initial = scan_root(&mut database, &root)?;
        assert_eq!(initial.indexed, 2);

        let unchanged = scan_root_incremental(&mut database, &root)?;
        assert_eq!(unchanged.discovered, 2);
        assert_eq!(unchanged.indexed, 0);
        assert_eq!(unchanged.unchanged, 2);
        assert_eq!(unchanged.removed, 0);

        let added = album.join("Added Track.wav");
        write_test_wave(&added)?;
        let after_add = scan_root_incremental(&mut database, &root)?;
        assert_eq!(after_add.discovered, 3);
        assert_eq!(after_add.indexed, 1);
        assert_eq!(after_add.unchanged, 2);
        assert_eq!(database.search_tracks("Added Track", 10, 0)?.len(), 1);

        fs::remove_file(&second)?;
        let after_remove = scan_root_incremental(&mut database, &root)?;
        assert_eq!(after_remove.discovered, 2);
        assert_eq!(after_remove.unchanged, 2);
        assert_eq!(after_remove.removed, 1);
        assert!(database.search_tracks("Album Track", 10, 0)?.is_empty());
        assert_eq!(database.search_tracks("Root Track", 10, 0)?.len(), 1);

        Ok(())
    }

    #[test]
    fn incremental_scan_detects_file_metadata_changes_without_directory_mtime_changes() -> Result<()>
    {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        fs::create_dir_all(&root)?;
        let wave = root.join("Metadata Only.wav");
        write_test_wave(&wave)?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        assert_eq!(scan_root(&mut database, &root)?.indexed, 1);

        let root_modified = fs::metadata(&root)?.modified()?;
        let file_modified = fs::metadata(&wave)?.modified()?;
        File::open(&wave)?
            .set_times(fs::FileTimes::new().set_modified(file_modified + Duration::from_secs(2)))?;
        File::open(&root)?.set_times(fs::FileTimes::new().set_modified(root_modified))?;

        let summary = scan_root_incremental(&mut database, &root)?;
        assert_eq!(summary.discovered, 1);
        assert_eq!(summary.indexed, 1);
        assert_eq!(summary.unchanged, 0);
        assert_eq!(database.search_tracks("Metadata Only", 10, 0)?.len(), 1);
        Ok(())
    }

    #[test]
    fn directory_import_batches_tracks_and_skips_unchanged_files() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        fs::create_dir_all(&root)?;
        for index in 0..130 {
            write_test_wave(&root.join(format!("Track {index}.wav")))?;
        }

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        let first = index_directory(&mut database, &root)?;
        assert_eq!(first.discovered, 130);
        assert_eq!(first.indexed, 130);
        assert_eq!(first.unchanged, 0);

        let repeated = index_directory(&mut database, &root)?;
        assert_eq!(repeated.indexed, 0);
        assert_eq!(repeated.unchanged, 130);
        Ok(())
    }

    #[test]
    fn watcher_directory_scans_do_not_prune_other_folders() -> Result<()> {
        let directory = tempdir()?;
        let root = directory.path().join("Music");
        let other = directory.path().join("Other");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&other)?;
        let wave = root.join("new.wav");
        let other_wave = other.join("other.wav");
        write_test_wave(&wave)?;
        write_test_wave(&other_wave)?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        scan_root(&mut database, &other)?;
        index_directory(&mut database, &root)?;
        assert_eq!(database.search_tracks("other", 10, 0)?.len(), 1);
        assert_eq!(database.search_tracks("new", 10, 0)?.len(), 1);
        Ok(())
    }
    #[test]
    fn single_track_import_indexes_only_the_selected_file() -> Result<()> {
        let directory = tempdir()?;
        let selected = directory.path().join("Selected.wav");
        let sibling = directory.path().join("Sibling.wav");
        write_test_wave(&selected)?;
        write_test_wave(&sibling)?;
        let selected = selected.canonicalize()?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        assert!(add_track_to_library(&mut database, &selected)?);
        assert_eq!(database.search_tracks("Selected", 10, 0)?.len(), 1);
        assert!(database.search_tracks("Sibling", 10, 0)?.is_empty());
        let expected_device = fs::metadata(selected.parent().unwrap())?.dev();
        assert_eq!(
            database.standalone_library_files()?,
            vec![(selected, expected_device)]
        );
        Ok(())
    }
}
