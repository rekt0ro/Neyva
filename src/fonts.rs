use std::cell::RefCell;
use std::ffi::{CString, c_void};
use std::fs;
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use gtk::glib::translate::ToGlibPtr;
use gtk::prelude::*;

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcConfigAppFontAddFile(config: *mut c_void, file: *const u8) -> c_int;
}

#[link(name = "pangoft2-1.0")]
unsafe extern "C" {
    fn pango_fc_font_map_get_config(font_map: *mut c_void) -> *mut c_void;
    fn pango_fc_font_map_config_changed(font_map: *mut c_void);
}

const FONT_VERSION: &str = "51.0";
const REGULAR_FONT: &[u8] = include_bytes!("../data/fonts/AdwaitaSans-Regular.ttf");
const ITALIC_FONT: &[u8] = include_bytes!("../data/fonts/AdwaitaSans-Italic.ttf");

static FONT_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static FONT_STYLE_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

pub fn install(cache_dir: &Path) -> Result<()> {
    let font_dir = cache_dir.join("fonts").join(FONT_VERSION);
    fs::create_dir_all(&font_dir).context("Could not create the bundled font cache directory")?;

    let regular_path = cache_font(&font_dir, "AdwaitaSans-Regular.ttf", REGULAR_FONT)?;
    let italic_path = cache_font(&font_dir, "AdwaitaSans-Italic.ttf", ITALIC_FONT)?;

    let probe = gtk::Label::new(None);
    let context = probe.pango_context();
    let font_map = context
        .font_map()
        .context("Could not access the default Pango font map")?;

    let font_map_pointer: *mut pango::ffi::PangoFontMap = font_map.to_glib_none().0;
    let font_map_pointer = font_map_pointer.cast::<c_void>();
    let font_config = unsafe { pango_fc_font_map_get_config(font_map_pointer) };

    for path in [&regular_path, &italic_path] {
        register_application_font(path, font_config)?;
    }
    unsafe {
        pango_fc_font_map_config_changed(font_map_pointer);
    }

    let display =
        gtk::gdk::Display::default().context("Could not access the default GTK display")?;
    let provider = gtk::CssProvider::new();
    provider.load_from_string("window { font-family: \"Adwaita Sans\"; }");
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    FONT_STYLE_PROVIDER.with(|stored| *stored.borrow_mut() = Some(provider));

    Ok(())
}

fn register_application_font(path: &Path, font_config: *mut c_void) -> Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())
        .context("Bundled Adwaita Sans font path contains a null byte")?;
    let registered = unsafe { FcConfigAppFontAddFile(font_config, path.as_ptr().cast()) };

    anyhow::ensure!(
        registered != 0,
        "Fontconfig could not register a bundled Adwaita Sans font"
    );

    Ok(())
}

fn cache_font(directory: &Path, name: &str, contents: &[u8]) -> Result<PathBuf> {
    let path = directory.join(name);
    if fs::read(&path).is_ok_and(|existing| existing.as_slice() == contents) {
        return Ok(path);
    }

    let attempt = FONT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary_path = directory.join(format!(".{name}.{}.{attempt}.tmp", std::process::id()));
    if let Err(error) = fs::write(&temporary_path, contents) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).context("Could not cache a bundled Adwaita Sans font");
    }
    if let Err(error) = fs::rename(&temporary_path, &path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).context("Could not replace a cached Adwaita Sans font");
    }

    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::cache_font;

    #[test]
    fn font_cache_replaces_changed_bytes_without_leaving_temporary_files() {
        let directory = tempdir().unwrap();
        let path = cache_font(directory.path(), "font.ttf", b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");

        cache_font(directory.path(), "font.ttf", b"second").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"second");
        let entries = fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(entries, 1);
    }
}
