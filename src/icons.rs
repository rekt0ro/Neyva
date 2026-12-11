use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use gtk::glib::prelude::Cast;

const THEME_NAME: &str = "Neyva-Adwaita-51.0";

static ICON_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

const ICON_ASSETS: &[(&str, &str, &[u8])] = &[
    (
        "media-playback-pause-symbolic",
        "symbolic/actions/media-playback-pause-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/actions/media-playback-pause-symbolic.svg"
        ),
    ),
    (
        "media-playback-start-symbolic",
        "symbolic/actions/media-playback-start-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/actions/media-playback-start-symbolic.svg"
        ),
    ),
    (
        "audio-volume-muted-symbolic",
        "symbolic/status/audio-volume-muted-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/status/audio-volume-muted-symbolic.svg"
        ),
    ),
    (
        "audio-volume-low-symbolic",
        "symbolic/status/audio-volume-low-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/status/audio-volume-low-symbolic.svg"),
    ),
    (
        "audio-volume-medium-symbolic",
        "symbolic/status/audio-volume-medium-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/status/audio-volume-medium-symbolic.svg"
        ),
    ),
    (
        "audio-volume-high-symbolic",
        "symbolic/status/audio-volume-high-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/status/audio-volume-high-symbolic.svg"),
    ),
    (
        "view-list-symbolic",
        "symbolic/actions/view-list-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/view-list-symbolic.svg"),
    ),
    (
        "user-bookmarks-symbolic",
        "symbolic/places/user-bookmarks-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/places/user-bookmarks-symbolic.svg"),
    ),
    (
        "starred-symbolic",
        "symbolic/status/starred-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/status/starred-symbolic.svg"),
    ),
    (
        "audio-x-generic-symbolic",
        "symbolic/mimetypes/audio-x-generic-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/mimetypes/audio-x-generic-symbolic.svg"
        ),
    ),
    (
        "media-optical-symbolic",
        "symbolic/devices/media-optical-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/devices/media-optical-symbolic.svg"),
    ),
    (
        "avatar-default-symbolic",
        "symbolic/status/avatar-default-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/status/avatar-default-symbolic.svg"),
    ),
    (
        "folder-symbolic",
        "symbolic/places/folder-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/places/folder-symbolic.svg"),
    ),
    (
        "open-menu-symbolic",
        "symbolic/actions/open-menu-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/open-menu-symbolic.svg"),
    ),
    (
        "sidebar-show-symbolic",
        "symbolic/actions/sidebar-show-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/sidebar-show-symbolic.svg"),
    ),
    (
        "go-previous-symbolic",
        "symbolic/actions/go-previous-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/go-previous-symbolic.svg"),
    ),
    (
        "system-users-symbolic",
        "symbolic/legacy/system-users-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/legacy/system-users-symbolic.svg"),
    ),
    (
        "view-grid-symbolic",
        "symbolic/actions/view-grid-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/view-grid-symbolic.svg"),
    ),
    (
        "go-next-symbolic",
        "symbolic/actions/go-next-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/go-next-symbolic.svg"),
    ),
    (
        "go-up-symbolic",
        "symbolic/actions/go-up-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/go-up-symbolic.svg"),
    ),
    (
        "view-refresh-symbolic",
        "symbolic/actions/view-refresh-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/view-refresh-symbolic.svg"),
    ),
    (
        "user-home-symbolic",
        "symbolic/places/user-home-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/places/user-home-symbolic.svg"),
    ),
    (
        "drive-harddisk-symbolic",
        "symbolic/devices/drive-harddisk-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/devices/drive-harddisk-symbolic.svg"),
    ),
    (
        "object-select-symbolic",
        "symbolic/actions/object-select-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/object-select-symbolic.svg"),
    ),
    (
        "media-playlist-shuffle-symbolic",
        "symbolic/status/media-playlist-shuffle-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/status/media-playlist-shuffle-symbolic.svg"
        ),
    ),
    (
        "media-skip-backward-symbolic",
        "symbolic/actions/media-skip-backward-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/actions/media-skip-backward-symbolic.svg"
        ),
    ),
    (
        "media-skip-forward-symbolic",
        "symbolic/actions/media-skip-forward-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/actions/media-skip-forward-symbolic.svg"
        ),
    ),
    (
        "media-playlist-repeat-symbolic",
        "symbolic/status/media-playlist-repeat-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/status/media-playlist-repeat-symbolic.svg"
        ),
    ),
    (
        "pan-end-symbolic",
        "symbolic/ui/pan-end-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/pan-end-symbolic.svg"),
    ),
    (
        "application-exit-symbolic",
        "symbolic/actions/application-exit-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/application-exit-symbolic.svg"),
    ),
    (
        "media-playback-stop-symbolic",
        "symbolic/actions/media-playback-stop-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/actions/media-playback-stop-symbolic.svg"
        ),
    ),
    (
        "bookmark-new-symbolic",
        "symbolic/actions/bookmark-new-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/bookmark-new-symbolic.svg"),
    ),
    (
        "non-starred-symbolic",
        "symbolic/status/non-starred-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/status/non-starred-symbolic.svg"),
    ),
    (
        "media-playlist-repeat-song-symbolic",
        "symbolic/status/media-playlist-repeat-song-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/status/media-playlist-repeat-song-symbolic.svg"
        ),
    ),
    (
        "system-search-symbolic",
        "symbolic/actions/system-search-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/system-search-symbolic.svg"),
    ),
    (
        "edit-clear-symbolic",
        "symbolic/actions/edit-clear-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-clear-symbolic.svg"),
    ),
    (
        "edit-cut-symbolic",
        "symbolic/actions/edit-cut-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-cut-symbolic.svg"),
    ),
    (
        "edit-copy-symbolic",
        "symbolic/actions/edit-copy-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-copy-symbolic.svg"),
    ),
    (
        "edit-paste-symbolic",
        "symbolic/actions/edit-paste-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-paste-symbolic.svg"),
    ),
    (
        "edit-delete-symbolic",
        "symbolic/actions/edit-delete-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-delete-symbolic.svg"),
    ),
    (
        "edit-select-all-symbolic",
        "symbolic/actions/edit-select-all-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/actions/edit-select-all-symbolic.svg"),
    ),
    (
        "face-smile-symbolic",
        "symbolic/emotes/face-smile-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/emotes/face-smile-symbolic.svg"),
    ),
    (
        "window-minimize-symbolic",
        "symbolic/ui/window-minimize-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/window-minimize-symbolic.svg"),
    ),
    (
        "window-maximize-symbolic",
        "symbolic/ui/window-maximize-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/window-maximize-symbolic.svg"),
    ),
    (
        "window-restore-symbolic",
        "symbolic/ui/window-restore-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/window-restore-symbolic.svg"),
    ),
    (
        "window-close-symbolic",
        "symbolic/ui/window-close-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/window-close-symbolic.svg"),
    ),
    (
        "pan-down-symbolic",
        "symbolic/ui/pan-down-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/ui/pan-down-symbolic.svg"),
    ),
    (
        "drive-removable-media-symbolic",
        "symbolic/devices/drive-removable-media-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/devices/drive-removable-media-symbolic.svg"
        ),
    ),
    (
        "drive-optical-symbolic",
        "symbolic/devices/drive-optical-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/devices/drive-optical-symbolic.svg"),
    ),
    (
        "media-removable-symbolic",
        "symbolic/devices/media-removable-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/devices/media-removable-symbolic.svg"),
    ),
    (
        "camera-photo-symbolic",
        "symbolic/devices/camera-photo-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/devices/camera-photo-symbolic.svg"),
    ),
    (
        "multimedia-player-symbolic",
        "symbolic/devices/multimedia-player-symbolic.svg",
        include_bytes!(
            "../data/icons/adwaita-51.0/symbolic/devices/multimedia-player-symbolic.svg"
        ),
    ),
    (
        "folder-remote-symbolic",
        "symbolic/places/folder-remote-symbolic.svg",
        include_bytes!("../data/icons/adwaita-51.0/symbolic/places/folder-remote-symbolic.svg"),
    ),
];

pub fn install_icon_theme() -> Result<()> {
    let project_dirs = ProjectDirs::from("io", "github", "Neyva")
        .context("Could not determine Neyva's cache directory")?;
    let search_root = project_dirs.cache_dir().join("icon-themes");
    let theme_root = search_root.join(THEME_NAME);
    fs::create_dir_all(&theme_root).with_context(|| {
        format!(
            "Could not create icon theme directory {}",
            theme_root.display()
        )
    })?;

    remove_unbundled_svg_assets(&theme_root.join("symbolic"), &theme_root)?;

    let index_path = theme_root.join("index.theme");
    let index_data = include_bytes!("../data/icons/adwaita-51.0/index.theme");
    write_if_changed(&index_path, index_data)?;

    for (_, relative_path, data) in ICON_ASSETS {
        write_if_changed(&theme_root.join(relative_path), data)?;
    }

    let display = gtk::gdk::Display::default()
        .context("No GTK display is available for the bundled icon theme")?;
    let icon_theme = gtk::IconTheme::for_display(&display);
    icon_theme.add_search_path(&search_root);
    gtk::Settings::for_display(&display).set_gtk_icon_theme_name(Some(THEME_NAME));

    for (name, _, _) in ICON_ASSETS {
        if !icon_theme.has_icon(name) {
            anyhow::bail!("Bundled Adwaita icon is unavailable: {name}");
        }
    }

    Ok(())
}

fn remove_unbundled_svg_assets(directory: &Path, theme_root: &Path) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not read icon directory {}", directory.display()));
        }
    };

    for entry in entries {
        let entry = entry.with_context(|| {
            format!(
                "Could not read an entry in icon directory {}",
                directory.display()
            )
        })?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("Could not inspect icon path {}", path.display()))?;

        if file_type.is_dir() {
            remove_unbundled_svg_assets(&path, theme_root)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("svg") {
            let relative_path = path
                .strip_prefix(theme_root)
                .context("Icon path is outside Neyva's private theme directory")?;
            let is_bundled = ICON_ASSETS
                .iter()
                .any(|(_, asset_path, _)| Path::new(asset_path) == relative_path);

            if !is_bundled {
                fs::remove_file(&path).with_context(|| {
                    format!("Could not remove obsolete icon {}", path.display())
                })?;
            }
        }
    }

    Ok(())
}

fn write_if_changed(path: &Path, contents: &[u8]) -> Result<()> {
    if fs::read(path).ok().as_deref() == Some(contents) {
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create icon directory {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Bundled icon asset has an invalid file name")?;
    let attempt = ICON_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        attempt
    ));
    if let Err(error) = fs::write(&temporary, contents) {
        let _ = fs::remove_file(&temporary);
        return Err(error)
            .with_context(|| format!("Could not write bundled icon asset {}", path.display()));
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error)
            .with_context(|| format!("Could not finalize bundled icon asset {}", path.display()));
    }
    Ok(())
}

pub fn svg_bytes(name: &str) -> Option<&'static [u8]> {
    ICON_ASSETS
        .iter()
        .find(|(icon_name, _, _)| *icon_name == name)
        .map(|(_, _, contents)| *contents)
}

pub fn bundled_icon_name(icon: &gtk::gio::Icon, fallback: &'static str) -> &'static str {
    let Some(icon) = icon.downcast_ref::<gtk::gio::ThemedIcon>() else {
        return fallback;
    };

    icon.names()
        .iter()
        .find_map(|candidate| {
            ICON_ASSETS
                .iter()
                .find(|(name, _, _)| *name == candidate.as_str())
                .map(|(name, _, _)| *name)
        })
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;

    use super::{ICON_ASSETS, bundled_icon_name, remove_unbundled_svg_assets, svg_bytes};
    use gtk::glib::prelude::Cast;

    const TOOLKIT_ICON_NAMES: &[&str] = &[
        "system-search-symbolic",
        "edit-clear-symbolic",
        "edit-cut-symbolic",
        "edit-copy-symbolic",
        "edit-paste-symbolic",
        "edit-delete-symbolic",
        "edit-select-all-symbolic",
        "face-smile-symbolic",
        "window-minimize-symbolic",
        "window-maximize-symbolic",
        "window-restore-symbolic",
        "window-close-symbolic",
        "pan-down-symbolic",
    ];

    const GIO_DEVICE_ICON_NAMES: &[&str] = &[
        "drive-removable-media-symbolic",
        "drive-optical-symbolic",
        "media-removable-symbolic",
        "camera-photo-symbolic",
        "multimedia-player-symbolic",
        "folder-remote-symbolic",
    ];

    #[test]
    fn icon_cache_replaces_changed_assets_without_leaving_temporary_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("symbolic/test-symbolic.svg");

        super::write_if_changed(&path, b"first").unwrap();
        super::write_if_changed(&path, b"first").unwrap();
        super::write_if_changed(&path, b"second").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn bundled_icon_assets_are_unique_and_symbolic() {
        let mut names = HashSet::new();
        let mut paths = HashSet::new();

        for (name, path, contents) in ICON_ASSETS {
            assert!(name.ends_with("-symbolic"));
            assert!(path.starts_with("symbolic/"));
            assert!(path.ends_with(".svg"));
            assert!(contents.windows(4).any(|window| window == b"<svg"));
            assert!(names.insert(*name), "duplicate icon name: {name}");
            assert!(paths.insert(*path), "duplicate icon path: {path}");
        }

        assert_eq!(ICON_ASSETS.len(), 53);
        assert_eq!(names.len(), 53);
        assert_eq!(paths.len(), 53);
    }

    #[test]
    fn toolkit_icons_are_bundled_from_adwaita() {
        let names = ICON_ASSETS
            .iter()
            .map(|(name, _, _)| *name)
            .collect::<HashSet<_>>();
        let toolkit_names = TOOLKIT_ICON_NAMES.iter().copied().collect::<HashSet<_>>();

        assert_eq!(TOOLKIT_ICON_NAMES.len(), 13);
        assert_eq!(toolkit_names.len(), 13);
        assert!(toolkit_names.is_subset(&names));
    }

    #[test]
    fn gio_device_icons_are_bundled_from_adwaita() {
        let names = ICON_ASSETS
            .iter()
            .map(|(name, _, _)| *name)
            .collect::<HashSet<_>>();
        let gio_names = GIO_DEVICE_ICON_NAMES
            .iter()
            .copied()
            .collect::<HashSet<_>>();

        assert_eq!(GIO_DEVICE_ICON_NAMES.len(), 6);
        assert_eq!(gio_names.len(), 6);
        assert!(gio_names.is_subset(&names));
    }

    #[test]
    fn requested_track_state_icons_are_bundled() {
        let names = ICON_ASSETS
            .iter()
            .map(|(name, _, _)| *name)
            .collect::<HashSet<_>>();
        assert!(names.contains("bookmark-new-symbolic"));
        assert!(names.contains("user-bookmarks-symbolic"));
        assert!(names.contains("non-starred-symbolic"));
        assert!(names.contains("starred-symbolic"));
        assert!(names.contains("media-playlist-repeat-song-symbolic"));
        assert!(names.contains("media-playlist-repeat-symbolic"));
    }

    #[test]
    fn gio_icons_use_only_bundled_adwaita_assets() {
        let icon = gtk::gio::ThemedIcon::from_names(&[
            "drive-harddisk-usb-symbolic",
            "drive-harddisk-symbolic",
        ])
        .upcast::<gtk::gio::Icon>();
        assert_eq!(
            bundled_icon_name(&icon, "drive-harddisk-symbolic"),
            "drive-harddisk-symbolic"
        );

        let icon = gtk::gio::ThemedIcon::new("folder-remote-symbolic").upcast::<gtk::gio::Icon>();
        assert_eq!(
            bundled_icon_name(&icon, "folder-remote-symbolic"),
            "folder-remote-symbolic"
        );

        let icon = gtk::gio::ThemedIcon::new("unknown-storage-symbolic").upcast::<gtk::gio::Icon>();
        assert_eq!(
            bundled_icon_name(&icon, "folder-remote-symbolic"),
            "folder-remote-symbolic"
        );
    }

    #[test]
    fn tray_icon_lookup_is_limited_to_bundled_assets() {
        assert!(svg_bytes("media-playback-start-symbolic").is_some());
        assert!(svg_bytes("application-exit-symbolic").is_some());
        assert!(svg_bytes("checkbox-symbolic").is_none());
    }

    #[test]
    fn obsolete_cached_svg_assets_are_removed() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let symbolic = directory.path().join("symbolic");
        let actions = symbolic.join("actions");
        fs::create_dir_all(&actions).expect("icon directory should be created");

        let retained = actions.join("media-playback-start-symbolic.svg");
        let obsolete = actions.join("obsolete-symbolic.svg");
        fs::write(&retained, b"<svg/>").expect("bundled icon should be written");
        fs::write(&obsolete, b"<svg/>").expect("obsolete icon should be written");

        remove_unbundled_svg_assets(&symbolic, directory.path())
            .expect("obsolete cached icons should be removed");

        assert!(retained.exists());
        assert!(!obsolete.exists());
    }
}
