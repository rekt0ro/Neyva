use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::gio;
use ksni::Tray;
use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::{Category, MenuItem, ToolTip};

use crate::audio::{AudioEngine, PlaybackStatus};
use crate::config::AppConfig;

enum TrayAction {
    Raise,
    Previous,
    PlayPause,
    Next,
    Stop,
    Quit,
    WatcherOffline,
    WatcherOnline,
}

struct NeyvaTray {
    sender: Sender<TrayAction>,
    playing: bool,
    icon_pixmaps: Vec<ksni::Icon>,
    menu_icons_light: HashMap<String, Vec<u8>>,
    menu_icons_dark: HashMap<String, Vec<u8>>,
    dark: bool,
}

impl NeyvaTray {
    fn menu_icon(&self, name: &str) -> Vec<u8> {
        let icons = if self.dark {
            &self.menu_icons_dark
        } else {
            &self.menu_icons_light
        };
        icons.get(name).cloned().unwrap_or_default()
    }
}

impl Tray for NeyvaTray {
    fn id(&self) -> String {
        "io.github.rekt0ro.Neyva".to_owned()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn title(&self) -> String {
        "Neyva".to_owned()
    }

    fn icon_name(&self) -> String {
        if self.icon_pixmaps.is_empty() {
            "audio-x-generic-symbolic".to_owned()
        } else {
            String::new()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmaps.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: self.icon_name(),
            icon_pixmap: self.icon_pixmaps.clone(),
            title: "Neyva".to_owned(),
            description: "Music player".to_owned(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.sender.send(TrayAction::Raise);
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.sender.send(TrayAction::Raise);
    }

    fn tray_available(&self) {
        let _ = self.sender.send(TrayAction::WatcherOnline);
    }

    fn tray_unavailable(&self, _reason: ksni::Error) -> bool {
        let _ = self.sender.send(TrayAction::WatcherOffline);
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let play_pause = if self.playing { "Pause" } else { "Play" };
        vec![
            StandardItem {
                label: "Previous".to_owned(),
                icon_name: if self.menu_icon("media-skip-backward-symbolic").is_empty() {
                    "media-skip-backward-symbolic".to_owned()
                } else {
                    String::new()
                },
                icon_data: self.menu_icon("media-skip-backward-symbolic"),
                activate: Box::new(|tray: &mut Self, _| {
                    let _ = tray.sender.send(TrayAction::Previous);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: play_pause.to_owned(),
                icon_name: if self.playing {
                    if self.menu_icon("media-playback-pause-symbolic").is_empty() {
                        "media-playback-pause-symbolic".to_owned()
                    } else {
                        String::new()
                    }
                } else if self.menu_icon("media-playback-start-symbolic").is_empty() {
                    "media-playback-start-symbolic".to_owned()
                } else {
                    String::new()
                },
                icon_data: if self.playing {
                    self.menu_icon("media-playback-pause-symbolic")
                } else {
                    self.menu_icon("media-playback-start-symbolic")
                },
                activate: Box::new(|tray: &mut Self, _| {
                    let _ = tray.sender.send(TrayAction::PlayPause);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Next".to_owned(),
                icon_name: if self.menu_icon("media-skip-forward-symbolic").is_empty() {
                    "media-skip-forward-symbolic".to_owned()
                } else {
                    String::new()
                },
                icon_data: self.menu_icon("media-skip-forward-symbolic"),
                activate: Box::new(|tray: &mut Self, _| {
                    let _ = tray.sender.send(TrayAction::Next);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Stop".to_owned(),
                icon_name: if self.menu_icon("media-playback-stop-symbolic").is_empty() {
                    "media-playback-stop-symbolic".to_owned()
                } else {
                    String::new()
                },
                icon_data: self.menu_icon("media-playback-stop-symbolic"),
                activate: Box::new(|tray: &mut Self, _| {
                    let _ = tray.sender.send(TrayAction::Stop);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".to_owned(),
                icon_name: if self.menu_icon("application-exit-symbolic").is_empty() {
                    "application-exit-symbolic".to_owned()
                } else {
                    String::new()
                },
                icon_data: self.menu_icon("application-exit-symbolic"),
                activate: Box::new(|tray: &mut Self, _| {
                    let _ = tray.sender.send(TrayAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub fn install(
    application: &adw::Application,
    engine: Rc<AudioEngine>,
    config_path: PathBuf,
    on_startup_result: Rc<dyn Fn(bool)>,
) -> Rc<dyn Fn()> {
    let poll_application = application.clone();
    let (sender, receiver) = mpsc::channel();
    let tray_handle = Rc::new(RefCell::new(None::<ksni::blocking::Handle<NeyvaTray>>));
    let last_playing = Rc::new(Cell::new(false));
    let tray_retry_at = Rc::new(Cell::new(None::<Instant>));
    let tray_retry_attempts = Rc::new(Cell::new(0_u8));
    let watcher_offline_since = Rc::new(Cell::new(None::<Instant>));
    let watcher_offline_notified = Rc::new(Cell::new(false));
    let startup_result_sent = Rc::new(Cell::new(false));
    let icon_pixmaps = load_tray_icon_pixmaps();
    let menu_icons_light = load_menu_icon_pixmaps(false);
    let menu_icons_dark = load_menu_icon_pixmaps(true);
    let last_dark = Rc::new(Cell::new(adw::StyleManager::default().is_dark()));
    if icon_pixmaps.is_empty() {
        tracing::warn!("Could not render the Neyva status-tray icon; using the system audio icon");
    }

    let shutdown_tray_handle = Rc::clone(&tray_handle);
    let poll_source = gtk::glib::timeout_add_local(Duration::from_millis(500), move || {
        let config = match AppConfig::load_or_create(&config_path) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, "Could not load system tray preferences");
                report_initial_startup_result(
                    &startup_result_sent,
                    on_startup_result.as_ref(),
                    false,
                );
                return gtk::glib::ControlFlow::Continue;
            }
        };

        if config.background.show_tray_icon {
            if tray_handle.borrow().is_none()
                && tray_retry_at
                    .get()
                    .is_none_or(|retry_at| Instant::now() >= retry_at)
            {
                match spawn_tray(
                    sender.clone(),
                    icon_pixmaps.clone(),
                    menu_icons_light.clone(),
                    menu_icons_dark.clone(),
                    last_dark.get(),
                    false,
                ) {
                    Ok(handle) => {
                        report_initial_startup_result(
                            &startup_result_sent,
                            on_startup_result.as_ref(),
                            true,
                        );
                        *tray_handle.borrow_mut() = Some(handle);
                        tray_retry_at.set(None);
                        tray_retry_attempts.set(0);
                        tracing::info!("Neyva system tray service started");
                    }
                    Err(error) => {
                        match spawn_tray(
                            sender.clone(),
                            icon_pixmaps.clone(),
                            menu_icons_light.clone(),
                            menu_icons_dark.clone(),
                            last_dark.get(),
                            true,
                        ) {
                            Ok(handle) => {
                                report_initial_startup_result(
                                    &startup_result_sent,
                                    on_startup_result.as_ref(),
                                    false,
                                );
                                *tray_handle.borrow_mut() = Some(handle);
                                tray_retry_at.set(None);
                                tray_retry_attempts.set(0);
                                tracing::info!(
                                    "Neyva system tray service started while waiting for a tray host"
                                );
                            }
                            Err(fallback_error) => {
                                report_initial_startup_result(
                                    &startup_result_sent,
                                    on_startup_result.as_ref(),
                                    false,
                                );
                                let attempt = tray_retry_attempts.get();
                                let delay = tray_retry_delay(attempt);
                                tray_retry_attempts.set(attempt.saturating_add(1));
                                tray_retry_at.set(Some(Instant::now() + delay));
                                tracing::warn!(
                                    %error,
                                    %fallback_error,
                                    retry_seconds = delay.as_secs(),
                                    "System tray is unavailable; a retry has been scheduled"
                                );
                                if attempt == 0 && config.background.notifications_enabled {
                                    let notification =
                                        gio::Notification::new("System Tray Unavailable");
                                    notification.set_body(Some(
                                        "No compatible tray host was found. Neyva will retry while continuing to use the other enabled background options.",
                                    ));
                                    crate::background::add_notification_actions(&notification);
                                    poll_application
                                        .send_notification(Some("neyva-background"), &notification);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            tray_retry_at.set(None);
            tray_retry_attempts.set(0);
            if let Some(handle) = tray_handle.borrow_mut().take() {
                handle.shutdown().wait();
            }
        }

        loop {
            match receiver.try_recv() {
                Ok(action) => match action {
                    TrayAction::Raise => poll_application.activate(),
                    TrayAction::Previous => send_engine_command(engine.previous(), "previous"),
                    TrayAction::PlayPause => match engine.snapshot() {
                        Ok(snapshot) if snapshot.status == PlaybackStatus::Playing => {
                            send_engine_command(engine.pause(), "pause");
                        }
                        Ok(_) => send_engine_command(engine.play(), "play"),
                        Err(error) => {
                            tracing::warn!(%error, "Could not read playback state from the tray")
                        }
                    },
                    TrayAction::Next => send_engine_command(engine.next(), "next"),
                    TrayAction::Stop => send_engine_command(engine.stop(), "stop"),
                    TrayAction::Quit => poll_application.activate_action("quit", None),
                    TrayAction::WatcherOffline => {
                        watcher_offline_since.set(Some(Instant::now()));
                        watcher_offline_notified.set(false);
                    }
                    TrayAction::WatcherOnline => {
                        watcher_offline_since.set(None);
                        watcher_offline_notified.set(false);
                    }
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return gtk::glib::ControlFlow::Break,
            }
        }

        if let Some(since) = watcher_offline_since.get()
            && since.elapsed() >= Duration::from_secs(3)
            && !watcher_offline_notified.replace(true)
            && config.background.notifications_enabled
        {
            let notification = gio::Notification::new("System Tray Unavailable");
            notification.set_body(Some(
                "The desktop tray host is unavailable. Neyva will continue running with the other enabled background options.",
            ));
            crate::background::add_notification_actions(&notification);
            poll_application.send_notification(Some("neyva-background"), &notification);
        }

        if let Some(handle) = tray_handle.borrow().as_ref() {
            let playing = engine
                .snapshot()
                .is_ok_and(|snapshot| snapshot.status == PlaybackStatus::Playing);
            let dark = adw::StyleManager::default().is_dark();
            if last_playing.replace(playing) != playing || last_dark.replace(dark) != dark {
                let _ = handle.update(|tray| {
                    tray.playing = playing;
                    tray.dark = dark;
                });
            }
        }

        gtk::glib::ControlFlow::Continue
    });
    let poll_source = Rc::new(RefCell::new(Some(poll_source)));
    let shutdown_poll_source = Rc::clone(&poll_source);
    let shutdown: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(source) = shutdown_poll_source.borrow_mut().take() {
            source.remove();
        }
        if let Some(handle) = shutdown_tray_handle.borrow_mut().take() {
            handle.shutdown().wait();
            tracing::info!("Neyva system tray service stopped");
        }
    });
    let shutdown_on_exit = Rc::clone(&shutdown);
    application.connect_shutdown(move |_| shutdown_on_exit());
    shutdown
}

fn load_tray_icon_pixmaps() -> Vec<ksni::Icon> {
    const SVG: &[u8] = include_bytes!("../data/icons/io.github.rekt0ro.Neyva-tray.svg");
    const SIZES: [i32; 10] = [16, 22, 24, 32, 44, 48, 64, 96, 128, 192];

    SIZES
        .into_iter()
        .filter_map(|size| {
            let loader = gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
            loader.set_size(size, size);
            loader.write(SVG).ok()?;
            loader.close().ok()?;
            let pixbuf = loader.pixbuf()?;
            let width = pixbuf.width();
            let height = pixbuf.height();
            let channels = pixbuf.n_channels() as usize;
            if width <= 0 || height <= 0 || channels < 3 {
                return None;
            }
            let rowstride = pixbuf.rowstride() as usize;
            let pixels = pixbuf.read_pixel_bytes();
            let pixels = pixels.as_ref();
            let mut data = Vec::with_capacity(width as usize * height as usize * 4);

            for y in 0..height as usize {
                for x in 0..width as usize {
                    let offset = y * rowstride + x * channels;
                    let red = *pixels.get(offset)?;
                    let green = *pixels.get(offset + 1)?;
                    let blue = *pixels.get(offset + 2)?;
                    let alpha = if pixbuf.has_alpha() {
                        *pixels.get(offset + 3)?
                    } else {
                        255
                    };
                    data.extend_from_slice(&[alpha, red, green, blue]);
                }
            }

            Some(ksni::Icon {
                width,
                height,
                data,
            })
        })
        .collect()
}

fn load_menu_icon_pixmaps(dark: bool) -> HashMap<String, Vec<u8>> {
    [
        "media-skip-backward-symbolic",
        "media-playback-pause-symbolic",
        "media-playback-start-symbolic",
        "media-skip-forward-symbolic",
        "media-playback-stop-symbolic",
        "application-exit-symbolic",
    ]
    .into_iter()
    .filter_map(|name| render_menu_icon(name, dark).map(|data| (name.to_owned(), data)))
    .collect()
}

fn render_menu_icon(name: &str, dark: bool) -> Option<Vec<u8>> {
    let svg = crate::icons::svg_bytes(name)?;
    let svg = std::str::from_utf8(svg).ok()?;
    let color = if dark { "#ffffff" } else { "#2e3436" };
    let svg = svg.replace("#2e3436", color).replace("#2e3434", color);
    let loader = gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(16, 16);
    loader.write(svg.as_bytes()).ok()?;
    loader.close().ok()?;
    loader.pixbuf()?.save_to_bufferv("png", &[]).ok()
}

fn spawn_tray(
    sender: Sender<TrayAction>,
    icon_pixmaps: Vec<ksni::Icon>,
    menu_icons_light: HashMap<String, Vec<u8>>,
    menu_icons_dark: HashMap<String, Vec<u8>>,
    dark: bool,
    assume_sni_available: bool,
) -> Result<ksni::blocking::Handle<NeyvaTray>, ksni::Error> {
    NeyvaTray {
        sender,
        playing: false,
        icon_pixmaps,
        menu_icons_light,
        menu_icons_dark,
        dark,
    }
    .assume_sni_available(assume_sni_available)
    .spawn()
}

fn report_initial_startup_result(
    result_sent: &Cell<bool>,
    callback: &dyn Fn(bool),
    available: bool,
) {
    if !result_sent.replace(true) {
        callback(available);
    }
}

fn tray_retry_delay(attempt: u8) -> Duration {
    match attempt {
        0 => Duration::from_secs(15),
        1 => Duration::from_secs(30),
        2 => Duration::from_secs(60),
        3 => Duration::from_secs(120),
        _ => Duration::from_secs(300),
    }
}

fn send_engine_command(result: anyhow::Result<()>, action: &str) {
    if let Err(error) = result {
        tracing::warn!(%error, action, "Could not run system tray playback action");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    use super::{report_initial_startup_result, tray_retry_delay};

    #[test]
    fn initial_startup_result_is_reported_only_once() {
        let result_sent = Cell::new(false);
        let results = RefCell::new(Vec::new());
        let callback = |available| results.borrow_mut().push(available);

        report_initial_startup_result(&result_sent, &callback, true);
        report_initial_startup_result(&result_sent, &callback, false);

        assert_eq!(&*results.borrow(), &[true]);
    }

    #[test]
    fn tray_retry_delay_uses_bounded_exponential_backoff() {
        assert_eq!(tray_retry_delay(0), Duration::from_secs(15));
        assert_eq!(tray_retry_delay(1), Duration::from_secs(30));
        assert_eq!(tray_retry_delay(2), Duration::from_secs(60));
        assert_eq!(tray_retry_delay(3), Duration::from_secs(120));
        assert_eq!(tray_retry_delay(4), Duration::from_secs(300));
        assert_eq!(tray_retry_delay(u8::MAX), Duration::from_secs(300));
    }
}
