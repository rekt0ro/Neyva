use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;

#[derive(Debug)]
pub struct AppPaths {
    state_dir: PathBuf,
    pub config_file: PathBuf,
    pub database_file: PathBuf,
    pub legacy_last_track_file: PathBuf,
    pub playback_queue_file: PathBuf,
    pub cache_dir: PathBuf,
    pub log_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Result<Self> {
        let directories = ProjectDirs::from("io", "github", "Neyva")
            .context("Could not determine the user's XDG application directories")?;
        let state_dir = directories
            .state_dir()
            .unwrap_or(directories.data_local_dir())
            .to_path_buf();

        Ok(Self {
            state_dir: state_dir.clone(),
            config_file: directories.config_dir().join("config.toml"),
            database_file: directories.data_local_dir().join("neyva.sqlite3"),
            legacy_last_track_file: state_dir.join("last-track"),
            playback_queue_file: state_dir.join("playback-queue"),
            cache_dir: directories.cache_dir().to_path_buf(),
            log_dir: state_dir.join("logs"),
        })
    }

    pub fn create_directories(&self) -> Result<()> {
        let directories = [
            self.config_file.parent(),
            self.database_file.parent(),
            self.legacy_last_track_file.parent(),
            self.playback_queue_file.parent(),
            Some(self.state_dir.as_path()),
            Some(self.cache_dir.as_path()),
            Some(self.log_dir.as_path()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        for directory in &directories {
            fs::create_dir_all(directory)
                .with_context(|| format!("Failed to create directory {}", directory.display()))?;
        }

        for directory in directories {
            secure_application_directory(directory)?;
        }

        Ok(())
    }
}

#[cfg(unix)]
fn secure_application_directory(directory: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("Failed to restrict access to {}", directory.display()))
}

#[cfg(not(unix))]
fn secure_application_directory(_directory: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn application_directories_are_owner_only() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir()?;
        let state_dir = temporary.path().join("state/neyva");
        let config_dir = temporary.path().join("config/neyva");
        let data_dir = temporary.path().join("data/neyva");
        let cache_dir = temporary.path().join("cache/neyva");
        let log_dir = state_dir.join("logs");
        let directories = [
            state_dir.as_path(),
            config_dir.as_path(),
            data_dir.as_path(),
            cache_dir.as_path(),
            log_dir.as_path(),
        ];
        for directory in directories {
            fs::create_dir_all(directory)?;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
        }

        let paths = AppPaths {
            state_dir: state_dir.clone(),
            config_file: config_dir.join("config.toml"),
            database_file: data_dir.join("neyva.sqlite3"),
            legacy_last_track_file: state_dir.join("last-track"),
            playback_queue_file: state_dir.join("playback-queue"),
            cache_dir: cache_dir.clone(),
            log_dir: log_dir.clone(),
        };
        paths.create_directories()?;

        for directory in [state_dir, config_dir, data_dir, cache_dir, log_dir] {
            let mode = fs::metadata(directory)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        Ok(())
    }
}
