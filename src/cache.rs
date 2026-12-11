use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use anyhow::{Context, Result};
use directories::ProjectDirs;

static CACHE_IO_LOCK: RwLock<()> = RwLock::new(());

pub(crate) fn cache_io_read_guard() -> RwLockReadGuard<'static, ()> {
    CACHE_IO_LOCK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cache_io_write_guard() -> RwLockWriteGuard<'static, ()> {
    CACHE_IO_LOCK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn managed_cache_paths_in(cache_dir: &Path) -> Vec<PathBuf> {
    [
        "artwork",
        "artist-artwork",
        "artist-artwork-v4",
        "notification-artwork",
        "waveform",
        "online-metadata.sqlite3",
        "online-metadata.sqlite3-wal",
        "online-metadata.sqlite3-shm",
        "online-metadata",
    ]
    .into_iter()
    .map(|name| cache_dir.join(name))
    .collect()
}

fn cache_directory() -> Result<PathBuf> {
    ProjectDirs::from("io", "github", "Neyva")
        .map(|directories| directories.cache_dir().to_path_buf())
        .context("Could not determine the Neyva cache directory")
}

fn path_size(path: &Path) -> Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not inspect {}", path.display()));
        }
    };

    if metadata.file_type().is_symlink() {
        return Ok(0);
    }

    if metadata.is_file() {
        return Ok(metadata.len());
    }

    if !metadata.is_dir() {
        return Ok(0);
    }

    let entries =
        fs::read_dir(path).with_context(|| format!("Could not read {}", path.display()))?;
    let mut size = 0_u64;
    for entry in entries {
        size = size.saturating_add(path_size(&entry?.path())?);
    }
    Ok(size)
}

fn cache_size_in(cache_dir: &Path) -> Result<u64> {
    let mut total = 0_u64;
    for path in managed_cache_paths_in(cache_dir) {
        total = total.saturating_add(path_size(&path)?);
    }
    Ok(total)
}

pub fn cache_size() -> Result<u64> {
    let _guard = cache_io_read_guard();
    cache_size_in(&cache_directory()?)
}

fn remove_managed_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not inspect {}", path.display()));
        }
    };

    if metadata.file_type().is_symlink() || metadata.is_file() {
        fs::remove_file(path).with_context(|| format!("Could not remove {}", path.display()))?;
    } else if metadata.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("Could not remove {}", path.display()))?;
    }

    Ok(())
}

fn clear_cache_in(cache_dir: &Path) -> Result<u64> {
    let paths = managed_cache_paths_in(cache_dir);
    let size_before = cache_size_in(cache_dir)?;
    for path in paths {
        remove_managed_path(&path)?;
    }
    fs::create_dir_all(cache_dir.join("artwork")).with_context(|| {
        format!(
            "Could not recreate artwork cache in {}",
            cache_dir.display()
        )
    })?;
    fs::create_dir_all(cache_dir.join("artist-artwork")).with_context(|| {
        format!(
            "Could not recreate artist artwork cache in {}",
            cache_dir.display()
        )
    })?;
    Ok(size_before)
}

pub fn clear_cache() -> Result<u64> {
    let started = Instant::now();
    let _guard = cache_io_write_guard();
    let freed =
        crate::library::remote_cache::with_cache_closed(|| clear_cache_in(&cache_directory()?))?;
    crate::library::metadata::clear_duration_cache();
    crate::library::tagged_metadata::clear_cache();
    crate::audio::clear_source_quality_cache();
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Application cache cleared"
    );
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use tempfile::tempdir;

    use super::{clear_cache_in, managed_cache_paths_in, path_size, remove_managed_path};

    #[test]
    fn cache_paths_are_unique_and_scoped_to_disposable_application_data() {
        let directory = tempdir().unwrap();
        let paths = managed_cache_paths_in(directory.path());
        for name in [
            "artwork",
            "artist-artwork",
            "artist-artwork-v4",
            "notification-artwork",
            "waveform",
            "online-metadata.sqlite3",
            "online-metadata.sqlite3-wal",
            "online-metadata.sqlite3-shm",
            "online-metadata",
        ] {
            assert!(paths.contains(&directory.path().join(name)));
        }
        assert!(
            paths
                .iter()
                .enumerate()
                .all(|(index, path)| !paths[index + 1..].contains(path))
        );
        assert!(!paths.contains(&directory.path().join("fonts")));
        assert!(!paths.contains(&directory.path().join("icon-themes")));
        assert!(!paths.contains(&directory.path().join("neyva.sqlite3")));
    }

    #[test]
    fn clears_only_managed_application_cache_paths() {
        let directory = tempdir().unwrap();
        let cache_dir = directory.path().join("neyva");
        let artwork_dir = cache_dir.join("artwork");
        let artist_artwork_dir = cache_dir.join("artist-artwork");
        let metadata_dir = cache_dir.join("online-metadata");
        let waveform_dir = cache_dir.join("waveform");
        fs::create_dir_all(&artwork_dir).unwrap();
        fs::create_dir_all(&artist_artwork_dir).unwrap();
        fs::create_dir_all(&metadata_dir).unwrap();
        fs::create_dir_all(&waveform_dir).unwrap();
        fs::write(artwork_dir.join("cover.jpg"), [1_u8; 16]).unwrap();
        fs::write(cache_dir.join("online-metadata.sqlite3"), [2_u8; 32]).unwrap();
        fs::write(metadata_dir.join("entry.json"), [3_u8; 8]).unwrap();
        fs::write(waveform_dir.join("waveform-cache.sqlite3"), [4_u8; 64]).unwrap();
        let library_db = cache_dir.join("neyva.sqlite3");
        let bundled_font = cache_dir.join("fonts").join("51.0").join("AdwaitaSans.ttf");
        let bundled_icon = cache_dir
            .join("icon-themes")
            .join("Neyva-Adwaita-51.0")
            .join("index.theme");
        fs::write(cache_dir.join("keep.txt"), b"keep").unwrap();
        fs::write(&library_db, b"user library state").unwrap();
        fs::create_dir_all(bundled_font.parent().unwrap()).unwrap();
        fs::create_dir_all(bundled_icon.parent().unwrap()).unwrap();
        fs::write(&bundled_font, b"bundled font").unwrap();
        fs::write(&bundled_icon, b"bundled icon theme").unwrap();

        let freed = clear_cache_in(&cache_dir).unwrap();

        assert_eq!(freed, 120);
        assert!(cache_dir.join("keep.txt").is_file());
        assert!(library_db.is_file());
        assert!(bundled_font.is_file());
        assert!(bundled_icon.is_file());
        assert!(artwork_dir.is_dir());
        assert!(artist_artwork_dir.is_dir());
        assert!(!metadata_dir.exists());
        assert!(!waveform_dir.exists());
        assert!(!cache_dir.join("online-metadata.sqlite3").exists());
    }

    #[test]
    fn cache_size_does_not_follow_symbolic_links() {
        let directory = tempdir().unwrap();
        let external = directory.path().join("external");
        let cache = directory.path().join("cache");
        fs::create_dir_all(&external).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(external.join("keep.bin"), [1_u8; 32]).unwrap();
        std::os::unix::fs::symlink(&external, cache.join("external")).unwrap();
        assert_eq!(path_size(&cache).unwrap(), 0);
        remove_managed_path(&cache).unwrap();
        assert!(external.join("keep.bin").is_file());
    }
}
