use std::cell::{Cell, RefCell};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use adw::prelude::*;
use anyhow::{Context, Result};

use crate::config::AppConfig;
use crate::database::Database;
use crate::logging;
use crate::paths::AppPaths;
use crate::ui;

const RESTART_PARENT_PID_ENV: &str = "NEYVA_RESTART_PARENT_PID";
const BACKGROUND_STARTUP_SURFACE_LIFETIME: Duration = Duration::from_millis(250);
const BACKGROUND_STARTUP_TRAY_TIMEOUT: Duration = Duration::from_secs(2);

fn install_panic_logging() {
    std::panic::set_hook(Box::new(|panic| {
        if let Some(location) = panic.location() {
            tracing::error!(panic_line = location.line(), "Neyva panicked");
        } else {
            tracing::error!("Neyva panicked");
        }
    }));
}

pub fn wait_for_restart_parent() {
    let actual_parent_pid = unsafe { libc::getppid() };
    let Some(parent_pid) = std::env::var(RESTART_PARENT_PID_ENV)
        .ok()
        .and_then(|value| parse_restart_parent_pid(&value, actual_parent_pid))
    else {
        return;
    };

    loop {
        if unsafe { libc::kill(parent_pid, 0) } != 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(error) if error == libc::EPERM || error == libc::EINTR => {}
                _ => break,
            }
        }

        thread::sleep(Duration::from_millis(50));
    }
}

fn parse_restart_parent_pid(value: &str, actual_parent_pid: libc::pid_t) -> Option<libc::pid_t> {
    let parent_pid = value.parse::<libc::pid_t>().ok()?;
    (parent_pid > 1 && parent_pid == actual_parent_pid).then_some(parent_pid)
}

pub fn restart(application: &adw::Application) -> Result<()> {
    let executable =
        std::env::current_exe().context("Could not locate the current Neyva executable")?;
    let parent_pid = std::process::id().to_string();

    Command::new(&executable)
        .env(RESTART_PARENT_PID_ENV, parent_pid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Could not launch Neyva again from {}", executable.display()))?;

    tracing::info!(executable = %executable.display(), "Restarting Neyva");
    application.activate_action("quit", None);
    Ok(())
}

pub fn run() -> Result<()> {
    let paths = AppPaths::discover()?;
    paths.create_directories()?;
    let _log_guard = logging::init(&paths.log_dir)?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Starting Neyva");
    install_panic_logging();

    let result = run_with_logging(paths);
    if let Err(error) = &result {
        tracing::error!(%error, "Neyva initialization failed");
    }
    result
}

fn present_background_startup_surface(application: &adw::Application) -> gtk::ApplicationWindow {
    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title("Neyva")
        .decorated(false)
        .default_height(640)
        .default_width(960)
        .focusable(true)
        .opacity(0.01)
        .resizable(false)
        .build();

    let window_to_hide = window.clone();
    window.connect_map(move |_| {
        let window_to_hide = window_to_hide.clone();
        gtk::glib::timeout_add_local_once(Duration::from_millis(300), move || {
            window_to_hide.set_visible(false);
        });
    });

    window.present();
    window
}

fn finish_background_startup(
    application: &adw::Application,
    tray_available: bool,
    startup_surface_state: &Rc<RefCell<Option<gtk::ApplicationWindow>>>,
) {
    if tray_available {
        return;
    }

    let startup_surface = present_background_startup_surface(application);
    *startup_surface_state.borrow_mut() = Some(startup_surface.clone());

    let startup_surface_state_for_timeout = Rc::clone(startup_surface_state);
    gtk::glib::timeout_add_local_once(BACKGROUND_STARTUP_SURFACE_LIFETIME, move || {
        startup_surface.close();
        startup_surface_state_for_timeout.borrow_mut().take();
    });
}

fn close_background_startup_surface(
    startup_surface_state: &Rc<RefCell<Option<gtk::ApplicationWindow>>>,
) {
    if let Some(startup_surface) = startup_surface_state.borrow_mut().take() {
        startup_surface.close();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackgroundStartupDecision {
    WaitForTray,
    HideWithTray,
    HideWithSurface,
}

fn background_startup_decision(
    show_tray_icon: bool,
    tray_available: Option<bool>,
) -> BackgroundStartupDecision {
    if !show_tray_icon {
        return BackgroundStartupDecision::HideWithSurface;
    }

    match tray_available {
        Some(true) => BackgroundStartupDecision::HideWithTray,
        Some(false) => BackgroundStartupDecision::HideWithSurface,
        None => BackgroundStartupDecision::WaitForTray,
    }
}

fn run_with_logging(paths: AppPaths) -> Result<()> {
    adw::init().context("Could not initialize GTK and libadwaita")?;

    let application = adw::Application::builder()
        .application_id("io.github.rekt0ro.Neyva")
        .build();
    application.set_flags(gtk::gio::ApplicationFlags::HANDLES_OPEN);
    application
        .register(None::<&gtk::gio::Cancellable>)
        .context("Could not register the Neyva application")?;
    if application.is_remote() {
        tracing::info!("Forwarding launch request to the running Neyva instance");
        let exit_code = application.run();
        tracing::info!(?exit_code, "Neyva launch request forwarded");
        return Ok(());
    }

    if let Err(error) = crate::fonts::install(&paths.cache_dir) {
        tracing::warn!(%error, "Could not install the bundled Adwaita Sans font");
    }

    let config = AppConfig::load_or_create(&paths.config_file)?;
    tracing::info!(config_path = %paths.config_file.display(), "Configuration loaded");
    tracing::info!(
        configured_audio_backend = ?config.audio.backend,
        output_device_mode = if config.audio.device.is_some() {
            "pinned"
        } else {
            "system_default"
        },
        "Audio output configured"
    );

    let audio_engine = Rc::new(crate::audio::AudioEngine::with_config(
        config.audio.clone(),
    )?);
    audio_engine.set_skip_trailing_silence(config.playback.skip_trailing_silence);

    let last_track = crate::background::load_legacy_last_track(&paths.legacy_last_track_file)
        .or_else(|| config.background.last_track.clone())
        .filter(|path| path.is_file());
    let (reconciled_queue, nothing_to_play) =
        crate::background::load_reconciled_playback_queue_with_status(&paths.playback_queue_file);
    let saved_queue = reconciled_queue.or_else(|| {
        last_track.map(|track| crate::audio::PlaybackQueueState {
            tracks: vec![track.clone()],
            current_index: Some(0),
            current_track: Some(track),
            current_removed: false,
            shuffle: false,
            repeat_mode: crate::audio::RepeatMode::Off,
            shuffle_order: vec![0],
            shuffle_cursor: Some(0),
            shuffle_played: vec![false],
            previous_shuffle_order: Vec::new(),
        })
    });
    if let Some(saved_queue) = saved_queue
        && let Err(error) = audio_engine.restore_queue(saved_queue)
    {
        tracing::warn!(%error, "Could not restore the playback queue");
    }

    let database_started = Instant::now();
    let database = Database::open(&paths.database_file)?;
    let schema_version = database.schema_version()?;
    tracing::info!(
        database_path = %paths.database_file.display(),
        schema_version,
        elapsed_ms = database_started.elapsed().as_millis() as u64,
        "Database initialized"
    );
    drop(database);

    let library_monitor = Rc::new(crate::library::LibraryMonitor::start(
        paths.database_file.clone(),
        config.library.music_folders.clone(),
    )?);

    let config_for_ui = config.clone();
    let database_file = paths.database_file.clone();
    let config_file = paths.config_file.clone();
    let monitor_for_ui = Rc::clone(&library_monitor);
    let artwork_loader = Rc::new(RefCell::new(crate::library::artwork::ArtworkLoader::new(
        2,
        config.library.auto_save_online_metadata,
    )?));
    let artwork_loader_for_shutdown = Rc::clone(&artwork_loader);
    application.connect_shutdown(move |_| artwork_loader_for_shutdown.borrow().request_shutdown());
    let artwork_loader_for_poll = Rc::clone(&artwork_loader);
    let artwork_poll_source = Rc::new(RefCell::new(Some(gtk::glib::timeout_add_local(
        Duration::from_millis(50),
        move || {
            artwork_loader_for_poll.borrow_mut().poll();
            gtk::glib::ControlFlow::Continue
        },
    ))));
    let artwork_poll_source_for_shutdown = Rc::clone(&artwork_poll_source);
    application.connect_shutdown(move |_| {
        if let Some(source) = artwork_poll_source_for_shutdown.borrow_mut().take() {
            source.remove();
        }
    });
    let open_files_handler: ui::OpenFilesHandler = Rc::new(RefCell::new(None));
    let ui_built = Rc::new(Cell::new(false));
    let build_ui: Rc<dyn Fn(&adw::Application)> = {
        let config_for_ui = config_for_ui.clone();
        let database_file = database_file.clone();
        let config_file = config_file.clone();
        let audio_engine = Rc::clone(&audio_engine);
        let artwork_loader = Rc::clone(&artwork_loader);
        let monitor_for_ui = Rc::clone(&monitor_for_ui);
        let open_files_handler = Rc::clone(&open_files_handler);
        let ui_built = Rc::clone(&ui_built);
        Rc::new(move |application| {
            if ui_built.get() {
                return;
            }
            ui_built.set(true);
            if let Err(error) = crate::icons::install_icon_theme() {
                tracing::warn!(%error, "Could not install the bundled Adwaita icon theme");
            }
            if let Err(error) = ui::build(
                application,
                ui::UiBuildContext {
                    config: &config_for_ui,
                    database_file: &database_file,
                    config_file: &config_file,
                    audio_engine: Rc::clone(&audio_engine),
                    artwork_loader: Rc::clone(&artwork_loader),
                    library_monitor: Rc::clone(&monitor_for_ui),
                    open_files_handler: Rc::clone(&open_files_handler),
                    show_nothing_to_play: nothing_to_play,
                },
            ) {
                ui_built.set(false);
                tracing::error!(%error, "Could not build the application window");
            }
        })
    };

    let activate_build = Rc::clone(&build_ui);
    let first_activation = Rc::new(Cell::new(true));
    let start_hidden = config.background.start_in_background && config.background.keep_running;
    let show_tray_icon = config.background.show_tray_icon;
    let first_activation_state = Rc::clone(&first_activation);
    let tray_startup_result = Rc::new(Cell::new(None::<bool>));
    let startup_pending = Rc::new(Cell::new(false));
    let startup_surface_state = Rc::new(RefCell::new(None::<gtk::ApplicationWindow>));
    let tray_startup_result_callback: Rc<dyn Fn(bool)> = {
        let tray_startup_result = Rc::clone(&tray_startup_result);
        let startup_pending = Rc::clone(&startup_pending);
        let startup_surface_state = Rc::clone(&startup_surface_state);
        let startup_application = application.downgrade();
        Rc::new(move |tray_available| {
            tray_startup_result.set(Some(tray_available));
            if startup_pending.replace(false)
                && let Some(application) = startup_application.upgrade()
            {
                finish_background_startup(&application, tray_available, &startup_surface_state);
            }
        })
    };
    let startup_tray_result_for_activate = Rc::clone(&tray_startup_result);
    let startup_pending_for_activate = Rc::clone(&startup_pending);
    let startup_surface_state_for_activate = Rc::clone(&startup_surface_state);
    application.connect_activate(move |application| {
        if first_activation_state.replace(false) && start_hidden {
            match background_startup_decision(
                show_tray_icon,
                startup_tray_result_for_activate.get(),
            ) {
                BackgroundStartupDecision::WaitForTray => {
                    startup_pending_for_activate.set(true);
                    let startup_pending_for_timeout = Rc::clone(&startup_pending_for_activate);
                    let startup_tray_result_for_timeout =
                        Rc::clone(&startup_tray_result_for_activate);
                    let startup_surface_state_for_timeout =
                        Rc::clone(&startup_surface_state_for_activate);
                    let startup_application_for_timeout = application.clone();
                    gtk::glib::timeout_add_local_once(BACKGROUND_STARTUP_TRAY_TIMEOUT, move || {
                        if startup_pending_for_timeout.replace(false) {
                            finish_background_startup(
                                &startup_application_for_timeout,
                                startup_tray_result_for_timeout.get().unwrap_or(false),
                                &startup_surface_state_for_timeout,
                            );
                        }
                    });
                }
                BackgroundStartupDecision::HideWithTray => {}
                BackgroundStartupDecision::HideWithSurface => {
                    finish_background_startup(
                        application,
                        false,
                        &startup_surface_state_for_activate,
                    );
                }
            }

            application.withdraw_notification("neyva-background");
            return;
        }

        startup_pending_for_activate.set(false);
        close_background_startup_surface(&startup_surface_state_for_activate);
        activate_build(application);
        if let Some(window) = application.active_window() {
            window.present();
        }
        application.withdraw_notification("neyva-background");
    });

    let open_build = Rc::clone(&build_ui);
    let open_handler = Rc::clone(&open_files_handler);
    let first_activation_for_open = Rc::clone(&first_activation);
    let startup_pending_for_open = Rc::clone(&startup_pending);
    let startup_surface_state_for_open = Rc::clone(&startup_surface_state);
    application.connect_open(move |application, files, _hint| {
        first_activation_for_open.set(false);
        startup_pending_for_open.set(false);
        close_background_startup_surface(&startup_surface_state_for_open);
        open_build(application);
        if let Some(window) = application.active_window() {
            window.present();
        }
        application.withdraw_notification("neyva-background");
        let paths = files
            .iter()
            .filter_map(|file| file.path())
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return;
        }
        let handler = open_handler.borrow().as_ref().cloned();
        if let Some(handler) = handler {
            handler(paths);
        } else {
            tracing::warn!("Received files before the Neyva window was ready");
        }
    });

    let background_hold = Rc::new(RefCell::new(
        config.background.keep_running.then(|| application.hold()),
    ));
    let hold_state = Rc::clone(&background_hold);
    let hold_application = application.downgrade();
    let keep_running_action =
        gtk::gio::SimpleAction::new("set-keep-running", Some(gtk::glib::VariantTy::BOOLEAN));
    keep_running_action.connect_activate(move |_, parameter| {
        let Some(enabled) = parameter.and_then(|value| value.get::<bool>()) else {
            return;
        };
        if hold_state.borrow().is_some() == enabled {
            return;
        }
        if enabled {
            if let Some(application) = hold_application.upgrade() {
                *hold_state.borrow_mut() = Some(application.hold());
            }
        } else {
            drop(hold_state.borrow_mut().take());
        }
    });
    application.add_action(&keep_running_action);

    let shutdown_hold_state = Rc::clone(&background_hold);
    application.connect_shutdown(move |_| {
        drop(shutdown_hold_state.borrow_mut().take());
    });

    crate::background::install(
        &application,
        Rc::clone(&audio_engine),
        Rc::clone(&artwork_loader),
        paths.config_file.clone(),
        paths.legacy_last_track_file.clone(),
        paths.playback_queue_file.clone(),
        tray_startup_result_callback,
    );
    let shutdown_audio_engine = Rc::clone(&audio_engine);
    application.connect_shutdown(move |_| shutdown_audio_engine.shutdown_and_wait());
    crate::shortcuts::install(&application, config.global_shortcuts.enabled);

    let exit_code = application.run();
    tracing::info!(?exit_code, "Neyva has exited");

    Ok(())
}

#[cfg(test)]
mod restart_tests {
    use super::{BackgroundStartupDecision, background_startup_decision, parse_restart_parent_pid};

    #[test]
    fn background_startup_waits_for_tray_registration_when_enabled() {
        assert_eq!(
            background_startup_decision(false, None),
            BackgroundStartupDecision::HideWithSurface
        );
        assert_eq!(
            background_startup_decision(true, None),
            BackgroundStartupDecision::WaitForTray
        );
        assert_eq!(
            background_startup_decision(true, Some(true)),
            BackgroundStartupDecision::HideWithTray
        );
        assert_eq!(
            background_startup_decision(true, Some(false)),
            BackgroundStartupDecision::HideWithSurface
        );
    }

    #[test]
    fn restart_wait_is_limited_to_the_direct_parent() {
        assert_eq!(parse_restart_parent_pid("42", 42), Some(42));
        assert_eq!(parse_restart_parent_pid("42", 7), None);
        assert_eq!(parse_restart_parent_pid("1", 1), None);
        assert_eq!(parse_restart_parent_pid("invalid", 42), None);
    }
}
