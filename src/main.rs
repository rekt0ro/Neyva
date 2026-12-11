mod app;
pub mod audio;
mod background;
mod cache;
mod config;
#[expect(dead_code)]
mod database;
mod file_open;
mod fonts;
mod icons;
mod library;
mod logging;
mod paths;
mod shortcuts;
mod tray;
mod ui;

fn main() {
    app::wait_for_restart_parent();

    if app::run().is_err() {
        eprintln!(
            "Neyva could not start. Diagnostic details were omitted to protect local paths and media metadata."
        );
        std::process::exit(1);
    }
}
