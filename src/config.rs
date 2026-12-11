use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::audio::AudioOutputConfig;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub appearance: AppearanceConfig,
    pub audio: AudioOutputConfig,
    pub library: LibraryConfig,
    pub background: BackgroundConfig,
    pub playback: PlaybackConfig,
    pub global_shortcuts: GlobalShortcutsConfig,
    pub window: WindowConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WindowConfig {
    pub remember_size: bool,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundConfig {
    pub keep_running: bool,
    pub start_in_background: bool,
    pub last_track: Option<PathBuf>,
    pub show_tray_icon: bool,
    pub notifications_enabled: bool,
    pub now_playing: bool,
    pub playback_finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PlaybackConfig {
    pub skip_trailing_silence: bool,
    pub hide_playback_volume: bool,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            keep_running: false,
            start_in_background: false,
            last_track: None,
            show_tray_icon: default_show_tray_icon(),
            notifications_enabled: true,
            now_playing: true,
            playback_finished: true,
        }
    }
}

fn default_show_tray_icon() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|desktop| {
            !desktop.is_empty()
                && !desktop
                    .split(':')
                    .any(|name| name.eq_ignore_ascii_case("GNOME"))
        })
        .unwrap_or(false)
}

impl<'de> Deserialize<'de> for BackgroundConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct StoredBackgroundConfig {
            keep_running: Option<bool>,
            start_in_background: Option<bool>,
            last_track: Option<PathBuf>,
            show_tray_icon: Option<bool>,
            notifications_enabled: Option<bool>,
            now_playing: Option<bool>,
            playback_finished: Option<bool>,
            mode: Option<BackgroundMode>,
            queue_finished: Option<bool>,
            playlist_finished: Option<bool>,
        }

        let stored = StoredBackgroundConfig::deserialize(deserializer)?;
        let defaults = Self::default();
        let notifications_enabled = stored
            .notifications_enabled
            .unwrap_or(defaults.notifications_enabled);
        let legacy_playback_finished = stored.queue_finished.unwrap_or(defaults.playback_finished)
            || stored
                .playlist_finished
                .unwrap_or(defaults.playback_finished);

        let keep_running = stored.keep_running.unwrap_or_else(|| match stored.mode {
            Some(BackgroundMode::SystemTray) => true,
            Some(BackgroundMode::DesktopNotifications) => {
                is_gnome_desktop() && notifications_enabled
            }
            None => defaults.keep_running,
        });
        let start_in_background = stored.start_in_background.unwrap_or(false);
        let show_tray_icon = stored.show_tray_icon.unwrap_or(match stored.mode {
            Some(BackgroundMode::SystemTray) => true,
            Some(BackgroundMode::DesktopNotifications) => false,
            None => defaults.show_tray_icon,
        });

        Ok(Self {
            keep_running,
            start_in_background: start_in_background && keep_running,
            last_track: stored.last_track,
            show_tray_icon,
            notifications_enabled,
            now_playing: stored.now_playing.unwrap_or(defaults.now_playing),
            playback_finished: stored.playback_finished.unwrap_or(legacy_playback_finished),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum BackgroundMode {
    DesktopNotifications,
    SystemTray,
}

pub fn is_gnome_desktop() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|desktop| {
            desktop
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("GNOME"))
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppearanceConfig {
    pub color_scheme: ColorScheme,
    pub accent_color: AccentColorPreference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AccentColorPreference {
    #[default]
    System,
    Blue,
    Teal,
    Green,
    Yellow,
    Orange,
    Red,
    Pink,
    Purple,
    Slate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GlobalShortcutsConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LibraryConfig {
    pub music_folders: Vec<PathBuf>,
    pub auto_save_online_metadata: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ColorScheme {
    #[default]
    System,
    Light,
    Dark,
}

static CONFIG_TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_config_atomically(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .context("Configuration path does not contain a file name")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }

    let allocation = (0..32).find_map(|_| {
        let counter = CONFIG_TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temporary_name = OsString::from(".");
        temporary_name.push(file_name);
        temporary_name.push(format!(".{}.{}.tmp", std::process::id(), counter));
        let candidate = parent.join(temporary_name);

        match options.open(&candidate) {
            Ok(file) => Some(Ok((candidate, file))),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
            Err(error) => Some(Err(error)),
        }
    });
    let (temporary_path, mut file) = match allocation {
        Some(Ok(created)) => created,
        Some(Err(error)) => {
            return Err(error).context("Could not create a temporary configuration file");
        }
        None => anyhow::bail!("Could not allocate a unique temporary configuration file"),
    };

    #[cfg(unix)]
    if let Err(error) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        drop(file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error).context("Could not restrict access to the temporary configuration file");
    }

    if let Err(error) = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error).with_context(|| {
            format!(
                "Failed to write temporary configuration at {}",
                temporary_path.display()
            )
        });
    }
    drop(file);

    if let Err(error) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("Failed to replace configuration at {}", path.display()));
    }

    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| {
            format!(
                "Failed to sync configuration directory {}",
                parent.display()
            )
        })?;

    Ok(())
}

impl AppConfig {
    pub fn reset_to_defaults(&self) -> Self {
        let mut defaults = Self::default();
        defaults.library.music_folders = self.library.music_folders.clone();
        defaults.background.last_track = self.background.last_track.clone();
        defaults
    }

    pub fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            let defaults = Self::default();
            let contents = toml::to_string_pretty(&defaults)
                .context("Failed to serialize the default configuration")?;
            write_config_atomically(path, &contents)
                .with_context(|| format!("Failed to create configuration at {}", path.display()))?;
        }

        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read configuration at {}", path.display()))?;

        let config: Self = toml::from_str(&contents)
            .with_context(|| format!("Invalid configuration at {}", path.display()))?;
        config
            .audio
            .validate()
            .with_context(|| format!("Invalid audio output configuration at {}", path.display()))?;
        tracing::debug!(operation = "load", "Application configuration loaded");
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let contents = toml::to_string_pretty(self)
            .context("Failed to serialize the application configuration")?;
        write_config_atomically(path, &contents)
            .with_context(|| format!("Failed to save configuration at {}", path.display()))?;
        tracing::debug!(operation = "save", "Application configuration saved");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use anyhow::Result;
    use tempfile::tempdir;

    use super::{AppConfig, ColorScheme, LibraryConfig};
    use crate::audio::AudioBackendKind;

    #[test]
    fn creates_default_configuration_on_first_run() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");

        let config = AppConfig::load_or_create(&path)?;

        assert_eq!(config.appearance.color_scheme, ColorScheme::System);
        assert_eq!(
            config.appearance.accent_color,
            super::AccentColorPreference::System
        );
        assert!(!config.background.keep_running);
        assert!(!config.background.start_in_background);
        assert!(!config.window.remember_size);
        assert!(config.window.width.is_none());
        assert!(config.window.height.is_none());
        assert!(config.background.last_track.is_none());
        assert!(!config.global_shortcuts.enabled);
        assert!(config.background.notifications_enabled);
        assert!(config.background.now_playing);
        assert!(config.background.playback_finished);
        assert_eq!(config.audio.backend, AudioBackendKind::PipeWire);
        assert_eq!(config.audio.volume, 1.0);
        assert!(!config.library.auto_save_online_metadata);
        assert!(config.library.music_folders.is_empty());
        assert_eq!(config.library, LibraryConfig::default());
        assert!(path.is_file());
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(path)?.contains("color_scheme = \"system\""));

        Ok(())
    }

    #[test]
    fn persists_window_size_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        config.window.remember_size = true;
        config.window.width = Some(1280);
        config.window.height = Some(900);

        config.save(&path)?;
        let loaded = AppConfig::load_or_create(&path)?;

        assert!(loaded.window.remember_size);
        assert_eq!(loaded.window.width, Some(1280));
        assert_eq!(loaded.window.height, Some(900));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn saves_configuration_atomically_with_owner_only_permissions() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(&path, "incomplete old contents")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;

        let mut config = AppConfig::default();
        config.window.remember_size = true;
        config.window.width = Some(1440);
        config.window.height = Some(900);
        config.save(&path)?;

        let metadata = fs::metadata(&path)?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let loaded = AppConfig::load_or_create(&path)?;
        assert!(loaded.window.remember_size);
        assert_eq!(loaded.window.width, Some(1440));
        assert_eq!(loaded.window.height, Some(900));
        assert!(!fs::read_dir(directory.path())?.any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .unwrap_or(false)
        }));

        Ok(())
    }

    #[test]
    fn reset_to_defaults_preserves_library_and_playback_data() -> Result<()> {
        let directory = tempdir()?;
        let music = directory.path().join("Music");
        let track = music.join("track.flac");
        let mut config = AppConfig::default();
        config.appearance.color_scheme = ColorScheme::Dark;
        config.audio.native_pcm = true;
        config.library.music_folders = vec![music.clone()];
        config.library.auto_save_online_metadata = true;
        config.background.keep_running = true;
        config.background.last_track = Some(track.clone());
        config.playback.skip_trailing_silence = true;
        config.global_shortcuts.enabled = true;
        config.window.remember_size = true;
        config.window.width = Some(1440);
        config.window.height = Some(960);

        let reset = config.reset_to_defaults();
        let mut expected = AppConfig::default();
        expected.library.music_folders = vec![music];
        expected.background.last_track = Some(track);

        assert_eq!(reset, expected);
        Ok(())
    }

    #[test]
    fn loads_existing_configuration() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(&path, "[appearance]\ncolor_scheme = \"dark\"\n")?;

        let config = AppConfig::load_or_create(&path)?;

        assert_eq!(config.appearance.color_scheme, ColorScheme::Dark);
        assert!(config.library.music_folders.is_empty());
        assert!(!config.playback.hide_playback_volume);

        Ok(())
    }

    #[test]
    fn loads_configured_music_folders() -> Result<()> {
        let directory = tempdir()?;
        let music = directory.path().join("Music");
        fs::create_dir_all(&music)?;
        let path = directory.path().join("config.toml");
        let escaped = music
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        fs::write(
            &path,
            format!("[library]\nmusic_folders = [\"{escaped}\"]\n"),
        )?;

        let config = AppConfig::load_or_create(&path)?;
        assert_eq!(config.library.music_folders, vec![music]);
        assert!(!config.playback.skip_trailing_silence);
        Ok(())
    }

    #[test]
    fn saves_appearance_preferences_without_losing_library_settings() -> Result<()> {
        let directory = tempdir()?;
        let music = directory.path().join("Music");
        fs::create_dir_all(&music)?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        config.library.music_folders = vec![music.clone()];
        config.appearance.color_scheme = ColorScheme::Dark;

        config.save(&path)?;
        let loaded = AppConfig::load_or_create(&path)?;

        assert_eq!(loaded.appearance.color_scheme, ColorScheme::Dark);
        assert_eq!(loaded.library.music_folders, vec![music]);
        Ok(())
    }

    #[test]
    fn persists_audio_output_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        config.audio.backend = AudioBackendKind::AlsaDirect;
        config.audio.device = Some("hw:1".to_owned());
        config.audio.native_pcm = true;
        config.audio.mixer_control = "PCM".to_owned();
        config.audio.volume = 0.75;

        config.save(&path)?;
        let loaded = AppConfig::load_or_create(&path)?;

        assert_eq!(loaded.audio.backend, AudioBackendKind::AlsaDirect);
        assert_eq!(loaded.audio.device.as_deref(), Some("hw:1"));
        assert!(loaded.audio.native_pcm);
        assert_eq!(loaded.audio.mixer_control, "PCM");
        assert_eq!(loaded.audio.volume, 0.75);
        Ok(())
    }

    #[test]
    fn persists_online_metadata_embedding_preference() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        config.library.auto_save_online_metadata = true;

        config.save(&path)?;
        let loaded = AppConfig::load_or_create(&path)?;

        assert!(loaded.library.auto_save_online_metadata);
        Ok(())
    }

    #[test]
    fn loads_legacy_bit_perfect_preference_as_native_pcm() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(
            &path,
            "[audio]\nbackend = \"pipewire\"\nbit_perfect = true\n",
        )?;

        let config = AppConfig::load_or_create(&path)?;
        assert_eq!(config.audio.backend, AudioBackendKind::PipeWire);
        assert!(config.audio.native_pcm);

        Ok(())
    }

    #[test]
    fn persists_playback_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();

        assert!(!config.playback.skip_trailing_silence);
        assert!(!config.playback.hide_playback_volume);
        config.playback.skip_trailing_silence = true;
        config.playback.hide_playback_volume = true;
        config.save(&path)?;

        let loaded = AppConfig::load_or_create(&path)?;
        assert!(loaded.playback.skip_trailing_silence);
        assert!(loaded.playback.hide_playback_volume);
        Ok(())
    }

    #[test]
    fn persists_background_and_notification_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        config.background.keep_running = false;
        config.background.show_tray_icon = true;
        config.background.notifications_enabled = false;
        config.background.now_playing = false;
        config.background.playback_finished = false;

        config.save(&path)?;
        let contents = fs::read_to_string(&path)?;
        let loaded = AppConfig::load_or_create(&path)?;

        assert!(!loaded.background.keep_running);
        assert!(loaded.background.show_tray_icon);
        assert!(!loaded.background.notifications_enabled);
        assert!(!loaded.background.now_playing);
        assert!(!loaded.background.playback_finished);
        assert!(!contents.contains("queue_finished"));
        assert!(!contents.contains("playlist_finished"));
        assert!(!contents.contains("track_changes"));
        assert!(!contents.contains("mode ="));
        Ok(())
    }

    #[test]
    fn migrates_legacy_background_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(
            &path,
            "[background]\nmode = \"system-tray\"\nnotifications_enabled = true\nnow_playing = false\ntrack_changes = false\nqueue_finished = true\nplaylist_finished = false\n",
        )?;

        let loaded = AppConfig::load_or_create(&path)?;

        assert!(loaded.background.keep_running);
        assert!(loaded.background.show_tray_icon);
        assert!(loaded.background.notifications_enabled);
        assert!(!loaded.background.now_playing);
        assert!(loaded.background.playback_finished);
        Ok(())
    }

    #[test]
    fn combines_legacy_queue_and_playlist_finish_preferences() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(
            &path,
            "[background]\nqueue_finished = false\nplaylist_finished = false\n",
        )?;

        let loaded = AppConfig::load_or_create(&path)?;

        assert!(!loaded.background.playback_finished);
        Ok(())
    }

    #[test]
    fn rejects_invalid_configuration() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path().join("config.toml");
        fs::write(&path, "[appearance]\ncolor_scheme = \"neon\"\n")?;

        assert!(AppConfig::load_or_create(&path).is_err());

        Ok(())
    }
}
