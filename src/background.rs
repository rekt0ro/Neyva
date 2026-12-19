use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib::variant::ToVariant;

use crate::audio::{
    AudioEngine, PlaybackQueue, PlaybackQueueState, PlaybackSnapshot, PlaybackStatus, RepeatMode,
};
use crate::config::AppConfig;
use crate::library::artwork::ArtworkLoader;

const NOW_PLAYING_NOTIFICATION: &str = "neyva-now-playing";
const LEGACY_PLAYBACK_NOTIFICATION: &str = "neyva-playback-event";
const FINISHED_NOTIFICATION: &str = "neyva-playback-finished";
const NOTIFICATION_DBUS_TIMEOUT_MS: i32 = 1_000;
const NOTIFICATION_IDS: [&str; 6] = [
    NOW_PLAYING_NOTIFICATION,
    LEGACY_PLAYBACK_NOTIFICATION,
    FINISHED_NOTIFICATION,
    "neyva-queue-finished",
    "neyva-playlist-finished",
    "neyva-background",
];

pub fn install(
    application: &adw::Application,
    engine: Rc<AudioEngine>,
    artwork_loader: Rc<RefCell<ArtworkLoader>>,
    config_path: PathBuf,
    legacy_last_track_path: PathBuf,
    playback_queue_path: PathBuf,
    tray_startup_result: Rc<dyn Fn(bool)>,
) {
    application.connect_shutdown(withdraw_notifications);
    let (queue_state_sender, queue_state_worker) =
        start_queue_state_writer(playback_queue_path.clone());
    let queue_state_worker = Rc::new(RefCell::new(queue_state_worker));
    let shutdown_engine = Rc::clone(&engine);
    let shutdown_legacy_last_track_path = legacy_last_track_path;
    let shutdown_queue_state_sender = queue_state_sender.clone();
    let shutdown_queue_state_worker = Rc::clone(&queue_state_worker);
    let shutdown_playback_queue_path = playback_queue_path.clone();
    application.connect_shutdown(move |_| {
        shutdown_engine.shutdown_and_wait();
        let snapshot = shutdown_engine.snapshot().ok();
        let state = snapshot.as_ref().map(playback_queue_state);
        if let Some(sender) = shutdown_queue_state_sender.as_ref()
            && sender
                .send(QueueStateMessage::Shutdown(state.clone()))
                .is_err()
        {
            tracing::warn!("Playback queue state writer is unavailable during shutdown");
        }

        if let Some(worker) = shutdown_queue_state_worker.borrow_mut().take()
            && worker.join().is_err()
        {
            tracing::warn!("Playback queue state writer stopped unexpectedly");
        }

        if let Some(state) = state.as_ref()
            && let Err(error) = persist_playback_queue_and_remove_legacy_last_track(
                &shutdown_playback_queue_path,
                &shutdown_legacy_last_track_path,
                state,
            )
        {
            tracing::warn!(%error, "Could not save playback queue state during shutdown");
        }
    });
    let state = Rc::new(RefCell::new(NotificationState::default()));
    let mpris_metadata_dirty = Rc::new(Cell::new(false));
    let notification_closed_signal = Rc::new(RefCell::new(None::<gio::SignalSubscription>));
    if let Ok(connection) = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>) {
        let closed_state = Rc::clone(&state);
        let subscription = connection.subscribe_to_signal(
            Some("org.freedesktop.Notifications"),
            Some("org.freedesktop.Notifications"),
            Some("NotificationClosed"),
            Some("/org/freedesktop/Notifications"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some((id, _)) = signal.parameters.get::<(u32, u32)>() {
                    handle_notification_closed(&mut closed_state.borrow_mut(), id);
                }
            },
        );
        *notification_closed_signal.borrow_mut() = Some(subscription);
    }
    let refresh_artwork_parameter_type = gtk::glib::VariantTy::new("(ss)")
        .expect("artwork refresh parameters have a valid variant type");
    let refresh_artwork_action = gio::SimpleAction::new(
        "refresh-now-playing-artwork",
        Some(refresh_artwork_parameter_type),
    );
    let refresh_application = application.downgrade();
    let refresh_engine = Rc::clone(&engine);
    let refresh_state = Rc::clone(&state);
    let refresh_mpris_metadata_dirty = Rc::clone(&mpris_metadata_dirty);
    let refresh_config_path = config_path.clone();
    refresh_artwork_action.connect_activate(move |_, parameter| {
        let Some((track_uri, artwork_uri)) =
            parameter.and_then(|value| value.get::<(String, String)>())
        else {
            return;
        };
        let Some(track_path) = gio::File::for_uri(&track_uri).path() else {
            return;
        };
        let Some(cover_path) = gio::File::for_uri(&artwork_uri).path() else {
            return;
        };
        let Some(application) = refresh_application.upgrade() else {
            return;
        };
        let Ok(snapshot) = refresh_engine.snapshot() else {
            return;
        };
        if snapshot.current_track.as_deref() != Some(track_path.as_path())
            || !matches!(
                snapshot.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
        {
            return;
        }

        let mut previous = refresh_state.borrow_mut();
        previous.resolved_artwork = Some((track_path.clone(), cover_path.clone()));
        refresh_mpris_metadata_dirty.set(true);
        let Ok(config) = AppConfig::load_or_create(&refresh_config_path) else {
            return;
        };
        if !notification_delivery_enabled(&config) || !config.background.now_playing {
            return;
        }

        let replaceable_notification = previous.now_playing_notification_id.is_some();
        let mut metadata = read_track_metadata(&track_path);
        metadata.cover_url = Some(gio::File::for_path(&cover_path).uri().to_string());
        metadata.cover_path = Some(cover_path.clone());
        if should_update_now_playing_artwork(
            Some(track_path.as_path()),
            &previous,
            snapshot.status,
            true,
            replaceable_notification,
            Some(cover_path.as_path()),
        ) {
            update_now_playing_artwork(&application, &metadata, &mut previous);
        }
    });
    application.add_action(&refresh_artwork_action);
    let shutdown_notification_state = Rc::clone(&state);
    application.connect_shutdown(move |_| {
        let mut state = shutdown_notification_state.borrow_mut();
        withdraw_desktop_notifications(&mut state);
    });
    let shutdown_notification_closed_signal = Rc::clone(&notification_closed_signal);
    application.connect_shutdown(move |_| {
        shutdown_notification_closed_signal.borrow_mut().take();
    });
    let shutdown_mpris = install_mpris(
        application,
        Rc::clone(&engine),
        Rc::clone(&state),
        Rc::clone(&mpris_metadata_dirty),
    );
    let shutdown_tray = crate::tray::install(
        application,
        Rc::clone(&engine),
        config_path.clone(),
        tray_startup_result,
    );
    let poll_application = application.clone();
    let queue_state_sender_for_poll = queue_state_sender;
    let playback_queue_path_for_poll = playback_queue_path;
    let mut last_queue_structure = None::<(
        Arc<Vec<PathBuf>>,
        Option<usize>,
        Option<PathBuf>,
        bool,
        bool,
        RepeatMode,
        Arc<Vec<usize>>,
        Option<usize>,
        Arc<Vec<bool>>,
        Arc<Vec<usize>>,
    )>;
    let poll_engine = Rc::clone(&engine);
    let poll_state = Rc::clone(&state);
    let poll_artwork_loader = Rc::clone(&artwork_loader);
    let poll_source = gtk::glib::timeout_add_local(Duration::from_millis(500), move || {
        let Ok(snapshot) = poll_engine.snapshot() else {
            return gtk::glib::ControlFlow::Continue;
        };
        let artwork_request = {
            let mut previous = poll_state.borrow_mut();
            if matches!(
                snapshot.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            ) {
                if let Some(path) = snapshot.current_track.as_deref() {
                    if previous.artwork_request_track.as_deref() != Some(path) {
                        previous.artwork_request_track = Some(path.to_path_buf());
                        Some(path.to_path_buf())
                    } else {
                        None
                    }
                } else {
                    previous.artwork_request_track = None;
                    None
                }
            } else {
                previous.artwork_request_track = None;
                None
            }
        };
        if let Some(path) = artwork_request {
            poll_artwork_loader.borrow_mut().request_for_playback(&path);
        }
        let queue_changed = last_queue_structure.as_ref().is_none_or(
            |(
                tracks,
                cursor,
                current,
                current_removed,
                shuffle,
                repeat_mode,
                shuffle_order,
                shuffle_cursor,
                shuffle_played,
                previous_shuffle_order,
            )| {
                !Arc::ptr_eq(tracks, &snapshot.queue_tracks)
                    || *cursor != snapshot.queue_cursor
                    || current != &snapshot.current_track
                    || *current_removed != snapshot.queue_current_removed
                    || *shuffle != snapshot.shuffle
                    || *repeat_mode != snapshot.repeat_mode
                    || !Arc::ptr_eq(shuffle_order, &snapshot.queue_shuffle_order)
                    || *shuffle_cursor != snapshot.queue_shuffle_cursor
                    || !Arc::ptr_eq(shuffle_played, &snapshot.queue_shuffle_played)
                    || !Arc::ptr_eq(
                        previous_shuffle_order,
                        &snapshot.queue_previous_shuffle_order,
                    )
            },
        );
        if queue_changed {
            let queue_state = playback_queue_state(&snapshot);
            let saved = if let Some(sender) = queue_state_sender_for_poll.as_ref() {
                match sender.try_send(QueueStateMessage::Save(queue_state.clone())) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_)) => false,
                    Err(TrySendError::Disconnected(_)) => {
                        tracing::warn!("Playback queue state writer is unavailable");
                        persist_playback_queue(&playback_queue_path_for_poll, &queue_state).is_ok()
                    }
                }
            } else {
                match persist_playback_queue(&playback_queue_path_for_poll, &queue_state) {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(%error, "Could not save playback queue state");
                        false
                    }
                }
            };
            if saved {
                last_queue_structure = Some((
                    Arc::clone(&snapshot.queue_tracks),
                    snapshot.queue_cursor,
                    snapshot.current_track.clone(),
                    snapshot.queue_current_removed,
                    snapshot.shuffle,
                    snapshot.repeat_mode,
                    Arc::clone(&snapshot.queue_shuffle_order),
                    snapshot.queue_shuffle_cursor,
                    Arc::clone(&snapshot.queue_shuffle_played),
                    Arc::clone(&snapshot.queue_previous_shuffle_order),
                ));
            }
        }
        let config = match AppConfig::load_or_create(&config_path) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, "Could not load background notification preferences");
                return gtk::glib::ControlFlow::Continue;
            }
        };
        if !notification_delivery_enabled(&config) {
            withdraw_notifications(&poll_application);
            let mut previous = poll_state.borrow_mut();
            withdraw_desktop_notifications(&mut previous);
            previous.update_baseline(&snapshot);
            previous.notified_track = None;
            previous.notified_cover_path = None;
            previous.active = false;
            return gtk::glib::ControlFlow::Continue;
        }

        let mut previous = poll_state.borrow_mut();
        if !previous.active {
            if should_notify_now_playing(
                snapshot.current_track.as_deref(),
                previous.notified_track.as_deref(),
                snapshot.status,
                config.background.now_playing,
            ) && let Some(path) = snapshot.current_track.as_deref()
            {
                send_now_playing(&poll_application, path, &mut previous);
                previous.notified_track = Some(path.to_path_buf());
            }
            previous.update_baseline(&snapshot);
            previous.active = true;
            return gtk::glib::ControlFlow::Continue;
        }
        process_snapshot(&poll_application, &config, &snapshot, &mut previous);
        gtk::glib::ControlFlow::Continue
    });
    let poll_source = Rc::new(RefCell::new(Some(poll_source)));
    let shutdown_poll_source = Rc::clone(&poll_source);
    let shutdown_poll: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(source) = shutdown_poll_source.borrow_mut().take() {
            source.remove();
        }
    });
    let shutdown_poll_on_exit = Rc::clone(&shutdown_poll);
    application.connect_shutdown(move |_| shutdown_poll_on_exit());
    install_actions(
        application,
        Rc::clone(&engine),
        Rc::clone(&state),
        shutdown_mpris,
        shutdown_tray,
        shutdown_poll,
    );
}

fn withdraw_notifications(application: &adw::Application) {
    for id in NOTIFICATION_IDS {
        application.withdraw_notification(id);
    }

    if let Some(connection) = application.dbus_connection()
        && let Err(error) = connection.flush_sync(None::<&gio::Cancellable>)
    {
        tracing::warn!(%error, "Could not flush application notification withdrawals");
    }
}

pub(crate) fn load_legacy_last_track(path: &Path) -> Option<PathBuf> {
    let contents = fs::read(path).ok()?;
    Some(PathBuf::from(OsString::from_vec(contents)))
}

#[derive(Debug)]
enum QueueStateMessage {
    Save(PlaybackQueueState),
    Shutdown(Option<PlaybackQueueState>),
}

fn start_queue_state_writer(
    path: PathBuf,
) -> (
    Option<SyncSender<QueueStateMessage>>,
    Option<JoinHandle<()>>,
) {
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("neyva-state-writer".to_owned())
        .spawn(move || {
            let mut last_saved = None::<PlaybackQueueState>;
            while let Ok(message) = receiver.recv() {
                let (state, shutdown) = match message {
                    QueueStateMessage::Save(state) => (Some(state), false),
                    QueueStateMessage::Shutdown(state) => (state, true),
                };
                if let Some(state) = state
                    && last_saved.as_ref() != Some(&state)
                {
                    match persist_playback_queue(&path, &state) {
                        Ok(()) => last_saved = Some(state),
                        Err(error) => {
                            tracing::warn!(%error, "Could not save playback queue state");
                        }
                    }
                }
                if shutdown {
                    break;
                }
            }
        });

    match worker {
        Ok(worker) => (Some(sender), Some(worker)),
        Err(error) => {
            tracing::warn!(%error, "Could not start playback queue state writer");
            (None, None)
        }
    }
}

fn playback_queue_state(snapshot: &PlaybackSnapshot) -> PlaybackQueueState {
    PlaybackQueueState {
        tracks: snapshot.queue_tracks.as_ref().clone(),
        current_index: snapshot.queue_cursor,
        current_track: snapshot.current_track.clone(),
        current_removed: snapshot.queue_current_removed,
        shuffle: snapshot.shuffle,
        repeat_mode: snapshot.repeat_mode,
        shuffle_order: snapshot.queue_shuffle_order.as_ref().clone(),
        shuffle_cursor: snapshot.queue_shuffle_cursor,
        shuffle_played: snapshot.queue_shuffle_played.as_ref().clone(),
        previous_shuffle_order: snapshot.queue_previous_shuffle_order.as_ref().clone(),
    }
}

const LEGACY_PLAYBACK_QUEUE_V2_MAGIC: &[u8; 8] = b"NEYVAQ02";
const LEGACY_PLAYBACK_QUEUE_V3_MAGIC: &[u8; 8] = b"NEYVAQ03";
const PLAYBACK_QUEUE_MAGIC: &[u8; 8] = b"NEYVAQ04";
const MAX_PERSISTED_QUEUE_TRACKS: usize = 10_000;
const MAX_PERSISTED_TRACK_PATH_BYTES: usize = 1_048_576;
const MAX_PERSISTED_QUEUE_STATE_BYTES: usize = 32 * 1024 * 1024;

fn encode_playback_queue(state: &PlaybackQueueState) -> Result<Vec<u8>> {
    if state.tracks.len() > MAX_PERSISTED_QUEUE_TRACKS || !state.is_valid() {
        anyhow::bail!("Playback queue state is invalid");
    }

    let track_count = u32::try_from(state.tracks.len())
        .context("Playback queue track count cannot be persisted")?;
    let shuffle_order_count = u32::try_from(state.shuffle_order.len())
        .context("Playback shuffle order cannot be persisted")?;
    let previous_order_count = u32::try_from(state.previous_shuffle_order.len())
        .context("Playback shuffle history cannot be persisted")?;
    let current_index = state.current_index.map_or(u64::MAX, |index| index as u64);
    let shuffle_cursor = state
        .shuffle_cursor
        .map_or(u64::MAX, |cursor| cursor as u64);

    let current_track = state
        .current_track
        .as_ref()
        .map(|track| track.as_os_str().as_bytes());
    let current_track_length = match current_track {
        Some(path) if !path.is_empty() && path.len() <= MAX_PERSISTED_TRACK_PATH_BYTES => {
            u32::try_from(path.len()).context("Current track path is too long to persist")?
        }
        Some(_) => anyhow::bail!("Playback queue contains an invalid current track path"),
        None => u32::MAX,
    };

    let mut contents = Vec::new();
    contents.extend_from_slice(PLAYBACK_QUEUE_MAGIC);
    contents.extend_from_slice(&track_count.to_le_bytes());
    contents.extend_from_slice(&current_index.to_le_bytes());
    contents.push(u8::from(state.shuffle));
    contents.push(match state.repeat_mode {
        RepeatMode::Off => 0,
        RepeatMode::All => 1,
        RepeatMode::Track => 2,
    });
    contents.push(u8::from(state.current_removed));
    contents.extend_from_slice(&shuffle_cursor.to_le_bytes());
    contents.extend_from_slice(&shuffle_order_count.to_le_bytes());
    contents.extend_from_slice(&previous_order_count.to_le_bytes());
    contents.extend_from_slice(&current_track_length.to_le_bytes());
    if let Some(path) = current_track {
        contents.extend_from_slice(path);
    }

    for index in &state.shuffle_order {
        let index =
            u32::try_from(*index).context("Playback shuffle track index cannot be persisted")?;
        contents.extend_from_slice(&index.to_le_bytes());
    }
    for index in &state.previous_shuffle_order {
        let index =
            u32::try_from(*index).context("Playback shuffle history index cannot be persisted")?;
        contents.extend_from_slice(&index.to_le_bytes());
    }
    for played in &state.shuffle_played {
        contents.push(u8::from(*played));
    }

    for track in &state.tracks {
        let path = track.as_os_str().as_bytes();
        if path.is_empty() || path.len() > MAX_PERSISTED_TRACK_PATH_BYTES {
            anyhow::bail!("Playback queue contains an invalid track path");
        }
        let path_length = u32::try_from(path.len())
            .context("Playback queue track path is too long to persist")?;
        if contents.len().saturating_add(4).saturating_add(path.len())
            > MAX_PERSISTED_QUEUE_STATE_BYTES
        {
            anyhow::bail!("Playback queue state is too large to persist");
        }
        contents.extend_from_slice(&path_length.to_le_bytes());
        contents.extend_from_slice(path);
    }

    if contents.len() > MAX_PERSISTED_QUEUE_STATE_BYTES {
        anyhow::bail!("Playback queue state is too large to persist");
    }

    Ok(contents)
}

fn read_u32(contents: &[u8], cursor: &mut usize) -> Option<u32> {
    let end = (*cursor).checked_add(4)?;
    let value = u32::from_le_bytes(contents.get(*cursor..end)?.try_into().ok()?);
    *cursor = end;
    Some(value)
}

fn read_u64(contents: &[u8], cursor: &mut usize) -> Option<u64> {
    let end = (*cursor).checked_add(8)?;
    let value = u64::from_le_bytes(contents.get(*cursor..end)?.try_into().ok()?);
    *cursor = end;
    Some(value)
}

fn decode_playback_queue(contents: &[u8]) -> Option<PlaybackQueueState> {
    if contents.len() > MAX_PERSISTED_QUEUE_STATE_BYTES {
        return None;
    }

    let version = if contents.starts_with(LEGACY_PLAYBACK_QUEUE_V2_MAGIC) {
        2
    } else if contents.starts_with(LEGACY_PLAYBACK_QUEUE_V3_MAGIC) {
        3
    } else if contents.starts_with(PLAYBACK_QUEUE_MAGIC) {
        4
    } else {
        return None;
    };
    let mut cursor = 8;
    let track_count = usize::try_from(read_u32(contents, &mut cursor)?).ok()?;
    if track_count > MAX_PERSISTED_QUEUE_TRACKS {
        return None;
    }
    let stored_index = read_u64(contents, &mut cursor)?;
    if version == 2 {
        read_u64(contents, &mut cursor)?;
    }

    let shuffle = match *contents.get(cursor)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    cursor += 1;
    let repeat_mode = match *contents.get(cursor)? {
        0 => RepeatMode::Off,
        1 => RepeatMode::All,
        2 => RepeatMode::Track,
        _ => return None,
    };
    cursor += 1;
    let current_removed = match *contents.get(cursor)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    cursor += 1;

    let (mut shuffle_cursor, shuffle_order_count, previous_order_count) = if version == 4 {
        let stored_shuffle_cursor = read_u64(contents, &mut cursor)?;
        let shuffle_order_count = usize::try_from(read_u32(contents, &mut cursor)?).ok()?;
        let previous_order_count = usize::try_from(read_u32(contents, &mut cursor)?).ok()?;
        if shuffle_order_count != track_count || previous_order_count > track_count {
            return None;
        }
        (
            if stored_shuffle_cursor == u64::MAX {
                None
            } else {
                Some(usize::try_from(stored_shuffle_cursor).ok()?)
            },
            shuffle_order_count,
            previous_order_count,
        )
    } else {
        (None, track_count, 0)
    };

    let current_track_length = read_u32(contents, &mut cursor)?;
    let current_track = if current_track_length == u32::MAX {
        None
    } else {
        let path_length = usize::try_from(current_track_length).ok()?;
        if path_length == 0 || path_length > MAX_PERSISTED_TRACK_PATH_BYTES {
            return None;
        }
        let end = cursor.checked_add(path_length)?;
        let path = contents.get(cursor..end)?;
        cursor = end;
        Some(PathBuf::from(OsString::from_vec(path.to_vec())))
    };

    let mut shuffle_order = Vec::with_capacity(shuffle_order_count);
    let mut previous_shuffle_order = Vec::with_capacity(previous_order_count);
    let mut shuffle_played = Vec::with_capacity(track_count);
    if version == 4 {
        for _ in 0..shuffle_order_count {
            shuffle_order.push(usize::try_from(read_u32(contents, &mut cursor)?).ok()?);
        }
        for _ in 0..previous_order_count {
            previous_shuffle_order.push(usize::try_from(read_u32(contents, &mut cursor)?).ok()?);
        }
        for _ in 0..track_count {
            match *contents.get(cursor)? {
                0 => shuffle_played.push(false),
                1 => shuffle_played.push(true),
                _ => return None,
            }
            cursor += 1;
        }
    }

    let mut tracks = Vec::with_capacity(track_count);
    for _ in 0..track_count {
        let path_length = usize::try_from(read_u32(contents, &mut cursor)?).ok()?;
        if path_length == 0 || path_length > MAX_PERSISTED_TRACK_PATH_BYTES {
            return None;
        }
        let end = cursor.checked_add(path_length)?;
        let path = contents.get(cursor..end)?;
        tracks.push(PathBuf::from(OsString::from_vec(path.to_vec())));
        cursor = end;
    }
    if cursor != contents.len() {
        return None;
    }

    let current_index = if stored_index == u64::MAX {
        None
    } else {
        Some(usize::try_from(stored_index).ok()?)
    };
    if version < 4 {
        shuffle_order = (0..track_count).collect();
        shuffle_cursor = current_index.filter(|index| {
            if current_removed {
                *index <= track_count
            } else {
                *index < track_count
            }
        });
        if shuffle {
            previous_shuffle_order = shuffle_order.clone();
        }
        shuffle_played = vec![false; track_count];
        if current_removed {
            if let Some(current_index) = current_index {
                for played in shuffle_played.iter_mut().take(current_index) {
                    *played = true;
                }
            }
        } else if let Some(current_index) = current_index {
            for played in shuffle_played
                .iter_mut()
                .take(current_index.saturating_add(1))
            {
                *played = true;
            }
        }
    }

    let state = PlaybackQueueState {
        tracks,
        current_index,
        current_track,
        current_removed,
        shuffle,
        repeat_mode,
        shuffle_order,
        shuffle_cursor,
        shuffle_played,
        previous_shuffle_order,
    };
    state.is_valid().then_some(state)
}

pub(crate) fn load_playback_queue(path: &Path) -> Option<PlaybackQueueState> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() > MAX_PERSISTED_QUEUE_STATE_BYTES as u64 {
        tracing::warn!("Stored playback queue state is too large; ignoring it");
        return None;
    }
    let contents = fs::read(path).ok()?;
    match decode_playback_queue(&contents) {
        Some(state) => Some(state),
        None => {
            tracing::warn!("Stored playback queue state is invalid; ignoring it");
            None
        }
    }
}

fn persist_playback_queue(path: &Path, state: &PlaybackQueueState) -> Result<()> {
    let contents = encode_playback_queue(state)?;
    if fs::read(path).is_ok_and(|existing| existing == contents) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .context("Failed to restrict playback queue state permissions")?;
        if let Err(error) = persist_playback_queue_devices(path, state) {
            tracing::warn!(%error, "Could not save playback queue filesystem metadata");
        }
        return Ok(());
    }

    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .context("Failed to open the playback queue state file")?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("Failed to restrict playback queue state permissions")?;
        file.write_all(&contents)
            .context("Failed to write the playback queue state file")?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }

    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).context("Failed to save the playback queue state file");
    }
    if let Err(error) = persist_playback_queue_devices(path, state) {
        tracing::warn!(%error, "Could not save playback queue filesystem metadata");
    }
    Ok(())
}

fn persist_playback_queue_and_remove_legacy_last_track(
    playback_queue_path: &Path,
    legacy_last_track_path: &Path,
    state: &PlaybackQueueState,
) -> Result<()> {
    persist_playback_queue(playback_queue_path, state)?;
    if state.current_track.is_none() {
        return Ok(());
    }
    match fs::remove_file(legacy_last_track_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).context("Failed to remove legacy last-track state");
        }
    }
    Ok(())
}

const PLAYBACK_QUEUE_DEVICES_MAGIC: &[u8; 8] = b"NEYVAD01";

fn playback_queue_devices_path(path: &Path) -> PathBuf {
    path.with_extension("devices")
}

fn decode_playback_queue_devices(contents: &[u8]) -> HashMap<PathBuf, u64> {
    if contents.len() > MAX_PERSISTED_QUEUE_STATE_BYTES
        || !contents.starts_with(PLAYBACK_QUEUE_DEVICES_MAGIC)
    {
        return HashMap::new();
    }

    let mut cursor = PLAYBACK_QUEUE_DEVICES_MAGIC.len();
    let Some(count) = read_u32(contents, &mut cursor).and_then(|count| usize::try_from(count).ok())
    else {
        return HashMap::new();
    };
    if count > MAX_PERSISTED_QUEUE_TRACKS {
        return HashMap::new();
    }

    let mut devices = HashMap::with_capacity(count);
    for _ in 0..count {
        let Some(path_length) =
            read_u32(contents, &mut cursor).and_then(|length| usize::try_from(length).ok())
        else {
            return HashMap::new();
        };
        if path_length == 0 || path_length > MAX_PERSISTED_TRACK_PATH_BYTES {
            return HashMap::new();
        }
        let Some(path_end) = cursor.checked_add(path_length) else {
            return HashMap::new();
        };
        let Some(path_bytes) = contents.get(cursor..path_end) else {
            return HashMap::new();
        };
        cursor = path_end;
        let Some(device_id) = read_u64(contents, &mut cursor) else {
            return HashMap::new();
        };
        devices.insert(
            PathBuf::from(OsString::from_vec(path_bytes.to_vec())),
            device_id,
        );
    }

    if cursor == contents.len() {
        devices
    } else {
        HashMap::new()
    }
}

fn load_playback_queue_devices(path: &Path) -> HashMap<PathBuf, u64> {
    let path = playback_queue_devices_path(path);
    let Ok(metadata) = fs::metadata(&path) else {
        return HashMap::new();
    };
    if metadata.len() > MAX_PERSISTED_QUEUE_STATE_BYTES as u64 {
        tracing::warn!("Stored playback queue filesystem metadata is too large; ignoring it");
        return HashMap::new();
    }
    fs::read(path)
        .map(|contents| decode_playback_queue_devices(&contents))
        .unwrap_or_default()
}

fn encode_playback_queue_devices(devices: &HashMap<PathBuf, u64>) -> Result<Vec<u8>> {
    if devices.len() > MAX_PERSISTED_QUEUE_TRACKS {
        anyhow::bail!("Playback queue filesystem metadata contains too many tracks");
    }

    let mut entries = devices.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(path, _)| *path);

    let mut contents = Vec::new();
    contents.extend_from_slice(PLAYBACK_QUEUE_DEVICES_MAGIC);
    contents.extend_from_slice(
        &u32::try_from(entries.len())
            .context("Playback queue filesystem metadata count cannot be persisted")?
            .to_le_bytes(),
    );

    for (path, device_id) in entries {
        let path = path.as_os_str().as_bytes();
        if path.is_empty() || path.len() > MAX_PERSISTED_TRACK_PATH_BYTES {
            anyhow::bail!("Playback queue filesystem metadata contains an invalid path");
        }
        contents.extend_from_slice(
            &u32::try_from(path.len())
                .context("Playback queue filesystem metadata path is too long")?
                .to_le_bytes(),
        );
        contents.extend_from_slice(path);
        contents.extend_from_slice(&device_id.to_le_bytes());
        if contents.len() > MAX_PERSISTED_QUEUE_STATE_BYTES {
            anyhow::bail!("Playback queue filesystem metadata is too large");
        }
    }

    Ok(contents)
}

fn persist_playback_queue_devices(path: &Path, state: &PlaybackQueueState) -> Result<()> {
    let mut devices = load_playback_queue_devices(path);
    let mut active_paths = HashSet::with_capacity(state.tracks.len() + 1);
    active_paths.extend(state.tracks.iter().cloned());
    if let Some(current_track) = state.current_track.as_ref() {
        active_paths.insert(current_track.clone());
    }

    for track in &active_paths {
        let Some(parent) = track.parent() else {
            continue;
        };
        let Ok(parent_metadata) = fs::metadata(parent) else {
            continue;
        };
        let Ok(track_metadata) = fs::metadata(track) else {
            continue;
        };
        if track_metadata.is_file() && track_metadata.dev() == parent_metadata.dev() {
            devices
                .entry(track.clone())
                .or_insert(parent_metadata.dev());
        }
    }
    devices.retain(|path, _| active_paths.contains(path));

    let contents = encode_playback_queue_devices(&devices)?;
    let metadata_path = playback_queue_devices_path(path);
    if fs::read(&metadata_path).is_ok_and(|existing| existing == contents) {
        fs::set_permissions(&metadata_path, fs::Permissions::from_mode(0o600))
            .context("Failed to restrict playback queue filesystem metadata permissions")?;
        return Ok(());
    }

    let temporary = metadata_path.with_extension(format!("devices-tmp-{}", std::process::id()));
    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .context("Failed to open playback queue filesystem metadata")?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("Failed to restrict playback queue filesystem metadata permissions")?;
        file.write_all(&contents)
            .context("Failed to write playback queue filesystem metadata")?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, &metadata_path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).context("Failed to save playback queue filesystem metadata");
    }
    Ok(())
}

fn saved_queue_path_is_missing(path: &Path, devices: &HashMap<PathBuf, u64>) -> bool {
    let Some(expected_device_id) = devices.get(path) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };

    match fs::metadata(parent) {
        Ok(parent_metadata) if parent_metadata.dev() == *expected_device_id => {
            matches!(
                fs::metadata(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ) || fs::metadata(path).is_ok_and(|metadata| !metadata.is_file())
        }
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut ancestor = parent.parent();
            loop {
                let Some(candidate) = ancestor else {
                    return false;
                };
                match fs::metadata(candidate) {
                    Ok(metadata) => return metadata.dev() == *expected_device_id,
                    Err(candidate_error)
                        if candidate_error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        ancestor = candidate.parent();
                    }
                    Err(_) => return false,
                }
            }
        }
        Err(_) => false,
    }
}

fn reconcile_playback_queue_state(
    state: PlaybackQueueState,
    devices: &HashMap<PathBuf, u64>,
) -> (PlaybackQueueState, bool) {
    let missing_indices = state
        .tracks
        .iter()
        .enumerate()
        .filter_map(|(index, path)| saved_queue_path_is_missing(path, devices).then_some(index))
        .collect::<Vec<_>>();
    let current_missing = state
        .current_track
        .as_ref()
        .is_some_and(|path| saved_queue_path_is_missing(path, devices));
    if missing_indices.is_empty() && !current_missing {
        return (state, false);
    }

    let mut queue = PlaybackQueue::default();
    let mut current_track = queue.restore(state.clone());
    for index in missing_indices.iter().rev() {
        queue.remove_index(*index);
    }

    if current_missing {
        current_track = None;
        if queue.advance().is_some() {
            current_track = queue.current().map(PathBuf::from);
        }
    }

    let mut reconciled = PlaybackQueueState {
        tracks: queue.tracks().to_vec(),
        current_index: queue.cursor(),
        current_track,
        current_removed: queue.current_removed(),
        shuffle: queue.shuffle_enabled(),
        repeat_mode: queue.repeat_mode(),
        shuffle_order: queue.shuffle_order().to_vec(),
        shuffle_cursor: queue.shuffle_cursor(),
        shuffle_played: queue.shuffle_played().to_vec(),
        previous_shuffle_order: queue.previous_shuffle_order().to_vec(),
    };
    if reconciled.current_track.is_none() {
        reconciled.current_removed = false;
        reconciled.current_index = None;
        reconciled.shuffle_cursor = None;
    }
    if !reconciled.is_valid() {
        tracing::warn!(
            "Reconciled playback queue state was invalid; clearing its current position"
        );
        reconciled.current_track = None;
        reconciled.current_removed = false;
        reconciled.current_index = None;
        reconciled.shuffle_cursor = None;
    }

    (reconciled, true)
}

pub(crate) fn load_reconciled_playback_queue_with_status(
    path: &Path,
) -> (Option<PlaybackQueueState>, bool) {
    let Some(state) = load_playback_queue(path) else {
        return (None, false);
    };
    let devices = load_playback_queue_devices(path);
    let (reconciled, changed) = reconcile_playback_queue_state(state, &devices);
    if changed {
        tracing::info!("Removed missing files from the saved playback queue");
        if let Err(error) = persist_playback_queue(path, &reconciled) {
            tracing::warn!(%error, "Could not save the reconciled playback queue");
        }
    }
    let nothing_to_play =
        changed && reconciled.tracks.is_empty() && reconciled.current_track.is_none();
    (Some(reconciled), nothing_to_play)
}

fn notification_delivery_enabled(config: &AppConfig) -> bool {
    config.background.notifications_enabled
}

fn transient_notifications_enabled(gnome_desktop: bool) -> bool {
    gnome_desktop
}

fn should_notify_now_playing(
    current_track: Option<&Path>,
    notified_track: Option<&Path>,
    status: PlaybackStatus,
    enabled: bool,
) -> bool {
    enabled
        && status == PlaybackStatus::Playing
        && current_track.is_some()
        && current_track != notified_track
}

fn should_update_now_playing_artwork(
    current_track: Option<&Path>,
    state: &NotificationState,
    status: PlaybackStatus,
    enabled: bool,
    replaceable_notification: bool,
    resolved_cover: Option<&Path>,
) -> bool {
    enabled
        && replaceable_notification
        && state.now_playing_notification_id.is_some()
        && matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
        && current_track.is_some()
        && current_track == state.notified_track.as_deref()
        && state.notified_cover_path.is_none()
        && resolved_cover.is_some()
}

#[derive(Default)]
struct NotificationState {
    notified_track: Option<PathBuf>,
    notified_cover_path: Option<PathBuf>,
    resolved_artwork: Option<(PathBuf, PathBuf)>,
    artwork_request_track: Option<PathBuf>,
    status: Option<PlaybackStatus>,
    active: bool,
    now_playing_notification_id: Option<u32>,
    finished_notification_id: Option<u32>,
}

fn handle_notification_closed(state: &mut NotificationState, id: u32) {
    if state.now_playing_notification_id == Some(id) {
        state.now_playing_notification_id = None;
        state.notified_cover_path = None;
    }
    if state.finished_notification_id == Some(id) {
        state.finished_notification_id = None;
    }
}

impl NotificationState {
    fn update_baseline(&mut self, snapshot: &PlaybackSnapshot) {
        self.status = Some(snapshot.status);
    }

    fn mark_now_playing_notification_dismissed(&mut self) {
        self.notified_track = None;
        self.notified_cover_path = None;
        self.now_playing_notification_id = None;
    }
}

fn install_actions(
    application: &adw::Application,
    engine: Rc<AudioEngine>,
    notification_state: Rc<RefCell<NotificationState>>,
    shutdown_mpris: Rc<dyn Fn()>,
    shutdown_tray: Rc<dyn Fn()>,
    shutdown_poll: Rc<dyn Fn()>,
) {
    let pause = gio::SimpleAction::new("pause", None);
    let pause_engine = Rc::clone(&engine);
    let pause_state = Rc::clone(&notification_state);
    pause.connect_activate(move |_, _| {
        pause_state
            .borrow_mut()
            .mark_now_playing_notification_dismissed();
        if let Err(error) = pause_engine.pause() {
            tracing::warn!(%error, "Could not pause playback from a notification action");
        }
    });
    application.add_action(&pause);

    let stop = gio::SimpleAction::new("stop", None);
    let stop_engine = Rc::clone(&engine);
    let stop_state = Rc::clone(&notification_state);
    stop.connect_activate(move |_, _| {
        stop_state
            .borrow_mut()
            .mark_now_playing_notification_dismissed();
        if let Err(error) = stop_engine.stop() {
            tracing::warn!(%error, "Could not stop playback from a notification action");
        }
    });
    application.add_action(&stop);

    let quit = gio::SimpleAction::new("quit", None);
    let quit_application = application.downgrade();
    let quit_engine = Rc::clone(&engine);
    let quit_notification_state = Rc::clone(&notification_state);
    let quit_mpris = Rc::clone(&shutdown_mpris);
    let quit_tray = Rc::clone(&shutdown_tray);
    let quit_poll = Rc::clone(&shutdown_poll);
    quit.connect_activate(move |_, _| {
        let Some(application) = quit_application.upgrade() else {
            return;
        };

        tracing::info!("Application quit requested");
        quit_poll();
        tracing::info!("Application quit: background polling stopped");
        withdraw_notifications(&application);
        tracing::info!("Application quit: application notification withdrawals flushed");
        {
            let mut state = quit_notification_state.borrow_mut();
            withdraw_desktop_notifications(&mut state);
        }
        tracing::info!("Application quit: transient notification cleanup attempted");
        quit_mpris();
        tracing::info!("Application quit: MPRIS shutdown completed");
        quit_tray();
        tracing::info!("Application quit: tray shutdown requested");
        quit_engine.shutdown();
        tracing::info!("Application quit: audio engine shutdown requested");

        let wait_engine = Rc::clone(&quit_engine);
        let wait_application = application.downgrade();
        let shutdown_started = std::time::Instant::now();
        gtk::glib::timeout_add_local(Duration::from_millis(10), move || {
            if !wait_engine.is_shutdown_complete() {
                return gtk::glib::ControlFlow::Continue;
            }

            tracing::info!(
                elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
                "Application quit: audio engine worker stopped"
            );
            tracing::info!("Application quit cleanup completed");
            if let Some(application) = wait_application.upgrade() {
                application.quit();
            }
            gtk::glib::ControlFlow::Break
        });
    });
    application.add_action(&quit);

    let play = gio::SimpleAction::new("play", None);
    let play_engine = Rc::clone(&engine);
    play.connect_activate(move |_, _| {
        if let Err(error) = play_engine.play() {
            tracing::debug!(%error, "Could not start playback from a global shortcut");
        }
    });
    application.add_action(&play);

    let next = gio::SimpleAction::new("next", None);
    let next_engine = Rc::clone(&engine);
    next.connect_activate(move |_, _| {
        if let Err(error) = next_engine.next() {
            tracing::warn!(%error, "Could not skip to the next track");
        }
    });
    application.add_action(&next);

    let previous = gio::SimpleAction::new("previous", None);
    let previous_engine = Rc::clone(&engine);
    previous.connect_activate(move |_, _| {
        if let Err(error) = previous_engine.previous() {
            tracing::warn!(%error, "Could not return to the previous track");
        }
    });
    application.add_action(&previous);
}

fn process_snapshot(
    application: &adw::Application,
    config: &AppConfig,
    snapshot: &PlaybackSnapshot,
    previous: &mut NotificationState,
) {
    if !config.background.now_playing {
        withdraw_now_playing_notification(application, previous);
        previous.notified_track = None;
    }
    if !config.background.playback_finished {
        application.withdraw_notification(FINISHED_NOTIFICATION);
        withdraw_finished_notification_id(previous);
    }

    if should_notify_now_playing(
        snapshot.current_track.as_deref(),
        previous.notified_track.as_deref(),
        snapshot.status,
        config.background.now_playing,
    ) {
        if let Some(path) = snapshot.current_track.as_deref() {
            send_now_playing(application, path, previous);
            previous.notified_track = Some(path.to_path_buf());
        }
    } else if snapshot.current_track.is_none() {
        withdraw_now_playing_notification(application, previous);
        previous.notified_track = None;
    }

    if matches!(
        snapshot.status,
        PlaybackStatus::Stopped | PlaybackStatus::Finished | PlaybackStatus::Failed
    ) {
        withdraw_now_playing_notification(application, previous);
        previous.notified_track = None;
    }

    if previous.status != Some(snapshot.status)
        && snapshot.status == PlaybackStatus::Finished
        && config.background.playback_finished
    {
        send_finished_notification(application, previous);
    }

    previous.status = Some(snapshot.status);
}

pub(crate) fn add_notification_actions(notification: &gio::Notification) {
    if crate::config::is_gnome_desktop() {
        notification.add_button("Pause", "app.pause");
        notification.add_button("Stop", "app.stop");
        notification.add_button("Quit", "app.quit");
    }
}

fn send_now_playing(_application: &adw::Application, path: &Path, state: &mut NotificationState) {
    let mut metadata = read_track_metadata(path);
    if let Some((_, cover_path)) = state
        .resolved_artwork
        .as_ref()
        .filter(|(resolved_track, _)| resolved_track == path)
    {
        metadata.cover_path = Some(cover_path.clone());
        metadata.cover_url = Some(gio::File::for_path(cover_path).uri().to_string());
    }
    let replaces_id = state.now_playing_notification_id.unwrap_or_default();
    let transient = transient_notifications_enabled(crate::config::is_gnome_desktop());
    match send_desktop_notification(
        &metadata.title,
        metadata.artist.as_deref().unwrap_or_default(),
        metadata.cover_path.as_deref(),
        replaces_id,
        false,
        transient,
    ) {
        Ok(Some(id)) => state.now_playing_notification_id = Some(id),
        Ok(None) => {
            tracing::warn!("Notification service returned no ID for now-playing");
            state.now_playing_notification_id = None;
        }
        Err(error) => {
            tracing::warn!(%error, "Could not send now-playing notification");
            state.now_playing_notification_id = None;
        }
    }
    state.notified_cover_path = metadata.cover_path.clone();
}

fn update_now_playing_artwork(
    _application: &adw::Application,
    metadata: &TrackMetadata,
    state: &mut NotificationState,
) {
    let Some(cover_path) = metadata.cover_path.as_ref() else {
        return;
    };
    let Some(replaces_id) = state.now_playing_notification_id else {
        return;
    };
    let transient = transient_notifications_enabled(crate::config::is_gnome_desktop());
    match send_desktop_notification(
        &metadata.title,
        metadata.artist.as_deref().unwrap_or_default(),
        Some(cover_path),
        replaces_id,
        true,
        transient,
    ) {
        Ok(Some(id)) => {
            state.now_playing_notification_id = Some(id);
            state.notified_cover_path = Some(cover_path.clone());
        }
        Ok(None) => {
            tracing::warn!("Notification service returned no ID for artwork update");
            state.now_playing_notification_id = None;
        }
        Err(error) => {
            tracing::warn!(%error, "Could not update now-playing artwork");
        }
    }
}

fn send_finished_notification(_application: &adw::Application, state: &mut NotificationState) {
    let replaces_id = state.finished_notification_id.unwrap_or_default();
    let transient = transient_notifications_enabled(crate::config::is_gnome_desktop());
    match send_desktop_notification("Playback Finished", "", None, replaces_id, false, transient) {
        Ok(Some(id)) => state.finished_notification_id = Some(id),
        Ok(None) => {
            tracing::warn!("Notification service returned no ID for playback-finished");
            state.finished_notification_id = None;
        }
        Err(error) => {
            tracing::warn!(%error, "Could not send playback-finished notification");
            state.finished_notification_id = None;
        }
    }
}

fn transient_notification_parameters(
    summary: &str,
    body: &str,
    icon_path: Option<&Path>,
    replaces_id: u32,
    artwork_update: bool,
    transient: bool,
) -> gtk::glib::Variant {
    let hints = gtk::glib::VariantDict::new(None);
    hints.insert("transient", transient);
    hints.insert("desktop-entry", "io.github.rekt0ro.Neyva");
    if artwork_update {
        hints.insert("urgency", 0_u8);
        hints.insert("suppress-sound", true);
    }
    if let Some(path) = icon_path {
        let image_uri = gio::File::for_path(path).uri().to_string();
        hints.insert("image-path", image_uri);
    }
    gtk::glib::Variant::tuple_from_iter([
        "Neyva".to_variant(),
        replaces_id.to_variant(),
        "io.github.rekt0ro.Neyva".to_variant(),
        summary.to_variant(),
        body.to_variant(),
        Vec::<String>::new().to_variant(),
        hints.end(),
        (-1_i32).to_variant(),
    ])
}

fn send_desktop_notification(
    summary: &str,
    body: &str,
    icon_path: Option<&Path>,
    replaces_id: u32,
    artwork_update: bool,
    transient: bool,
) -> Result<Option<u32>, gtk::glib::Error> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)?;
    let parameters = transient_notification_parameters(
        summary,
        body,
        icon_path,
        replaces_id,
        artwork_update,
        transient,
    );
    let reply = connection.call_sync(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
        "Notify",
        Some(&parameters),
        None,
        gio::DBusCallFlags::NONE,
        NOTIFICATION_DBUS_TIMEOUT_MS,
        None::<&gio::Cancellable>,
    )?;
    Ok(reply.get::<(u32,)>().map(|(id,)| id))
}

fn close_desktop_notification(id: u32) {
    let result = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>).and_then(
        |connection| {
            connection
                .call_sync(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications",
                    "CloseNotification",
                    Some(&(id,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    NOTIFICATION_DBUS_TIMEOUT_MS,
                    None::<&gio::Cancellable>,
                )
                .map(|_| ())
        },
    );
    if let Err(error) = result {
        tracing::debug!(%error, id, "Could not close transient desktop notification");
    }
}

fn withdraw_now_playing_notification_id(state: &mut NotificationState) {
    if let Some(id) = state.now_playing_notification_id.take() {
        close_desktop_notification(id);
    }
}

fn withdraw_finished_notification_id(state: &mut NotificationState) {
    if let Some(id) = state.finished_notification_id.take() {
        close_desktop_notification(id);
    }
}

fn withdraw_desktop_notifications(state: &mut NotificationState) {
    withdraw_now_playing_notification_id(state);
    withdraw_finished_notification_id(state);
}

fn withdraw_now_playing_notification(
    application: &adw::Application,
    state: &mut NotificationState,
) {
    application.withdraw_notification(NOW_PLAYING_NOTIFICATION);
    withdraw_now_playing_notification_id(state);
    state.notified_cover_path = None;
}

const MPRIS_BUS_NAME: &str = "org.mpris.MediaPlayer2.neyva";
const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

const MPRIS_XML: &str = r#"
<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek"><arg name="Offset" type="x" direction="in"/></method>
    <method name="SetPosition"><arg name="TrackId" type="o" direction="in"/><arg name="Position" type="x" direction="in"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="LoopStatus" type="s" access="readwrite"/>
    <property name="Rate" type="d" access="readwrite"/>
    <property name="Shuffle" type="b" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="readwrite"/>
    <property name="Position" type="x" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>
"#;

fn install_mpris(
    application: &adw::Application,
    engine: Rc<AudioEngine>,
    artwork_state: Rc<RefCell<NotificationState>>,
    metadata_dirty: Rc<Cell<bool>>,
) -> Rc<dyn Fn()> {
    let weak_application = application.downgrade();
    let exported_objects = Rc::new(RefCell::new(
        None::<(gio::DBusConnection, Vec<gio::RegistrationId>)>,
    ));
    let signal_source = Rc::new(RefCell::new(None::<gtk::glib::SourceId>));
    let weak_application_for_bus = weak_application.clone();
    let shutting_down = Rc::new(Cell::new(false));
    let shutting_down_for_bus = Rc::clone(&shutting_down);
    let exported_objects_for_bus = Rc::clone(&exported_objects);
    let signal_source_for_bus = Rc::clone(&signal_source);
    let engine_for_bus = Rc::clone(&engine);
    let owner_id = gio::bus_own_name(
        gio::BusType::Session,
        MPRIS_BUS_NAME,
        gio::BusNameOwnerFlags::DO_NOT_QUEUE,
        move |connection, _| {
            let node = match gio::DBusNodeInfo::for_xml(MPRIS_XML) {
                Ok(node) => node,
                Err(error) => {
                    tracing::warn!(%error, "Could not parse MPRIS interface definitions");
                    return;
                }
            };
            let Some(root_info) = node.lookup_interface(MPRIS_ROOT_IFACE) else {
                tracing::warn!("MPRIS root interface is missing");
                return;
            };
            let Some(player_info) = node.lookup_interface(MPRIS_PLAYER_IFACE) else {
                tracing::warn!("MPRIS player interface is missing");
                return;
            };

            let root_application = weak_application_for_bus.clone();
            let root_registration = match connection
                .register_object(MPRIS_OBJECT_PATH, &root_info)
                .method_call(move |_, _, _, _, method, _, invocation| match method {
                    "Raise" => {
                        if let Some(application) = root_application.upgrade() {
                            application.activate();
                        }
                        invocation.return_value(None);
                    }
                    "Quit" => {
                        if let Some(application) = root_application.upgrade() {
                            gtk::glib::idle_add_local_once(move || {
                                application.activate_action("quit", None);
                            });
                        }
                        invocation.return_value(None);
                    }
                    _ => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "Unknown MPRIS method",
                    ),
                })
                .property(|_, _, _, _, property| match property {
                    "CanQuit" | "CanRaise" => true.to_variant(),
                    "HasTrackList" => false.to_variant(),
                    "Identity" => "Neyva".to_variant(),
                    "DesktopEntry" => "io.github.rekt0ro.Neyva".to_variant(),
                    "SupportedUriSchemes" | "SupportedMimeTypes" => {
                        Vec::<String>::new().to_variant()
                    }
                    _ => ().to_variant(),
                })
                .build()
            {
                Ok(id) => id,
                Err(error) => {
                    tracing::warn!(%error, "Could not export the MPRIS root interface");
                    return;
                }
            };

            let metadata_cache = Rc::new(RefCell::new(None::<(PathBuf, TrackMetadata)>));
            let player_engine = Rc::clone(&engine_for_bus);
            let seek_connection = connection.clone();
            let shutting_down_for_player = Rc::clone(&shutting_down_for_bus);
            let shutting_down_for_properties = Rc::clone(&shutting_down_for_bus);
            let shutting_down_for_setter = Rc::clone(&shutting_down_for_bus);
            let player_registration = match connection
                .register_object(MPRIS_OBJECT_PATH, &player_info)
                .method_call(move |_, _, _, _, method, parameters, invocation| {
                    if shutting_down_for_player.get() {
                        invocation.return_dbus_error(
                            "org.mpris.MediaPlayer2.Error.Failed",
                            "Neyva is shutting down",
                        );
                        return;
                    }
                    let result = match method {
                        "Next" => player_engine.next(),
                        "Previous" => player_engine.previous(),
                        "Pause" => player_engine.pause(),
                        "Play" => player_engine.play(),
                        "PlayPause" => match player_engine.snapshot() {
                            Ok(snapshot) if snapshot.status == PlaybackStatus::Playing => {
                                player_engine.pause()
                            }
                            Ok(_) => player_engine.play(),
                            Err(error) => Err(error),
                        },
                        "Stop" => player_engine.stop(),
                        "Seek" => {
                            let offset = parameters.child_value(0).get::<i64>().unwrap_or(0);
                            match player_engine.snapshot() {
                                Ok(snapshot) => match mpris_seek_action(&snapshot, offset) {
                                    Some(MprisSeekAction::Seek(position)) => {
                                        let result = player_engine.seek(position);
                                        if result.is_ok() {
                                            emit_mpris_seeked(&seek_connection, position);
                                        }
                                        result
                                    }
                                    Some(MprisSeekAction::Next) => player_engine.next(),
                                    None => Ok(()),
                                },
                                Err(error) => Err(error),
                            }
                        }
                        "SetPosition" => {
                            let track_id = parameters
                                .child_value(0)
                                .get::<gtk::glib::variant::ObjectPath>();
                            let position = parameters.child_value(1).get::<i64>();
                            match player_engine.snapshot() {
                                Ok(snapshot) => {
                                    match mpris_set_position_target(&snapshot, track_id, position) {
                                        Some(position) => {
                                            let result = player_engine.seek(position);
                                            if result.is_ok() {
                                                emit_mpris_seeked(&seek_connection, position);
                                            }
                                            result
                                        }
                                        None => Ok(()),
                                    }
                                }
                                Err(error) => Err(error),
                            }
                        }
                        _ => {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.UnknownMethod",
                                "Unknown MPRIS method",
                            );
                            return;
                        }
                    };
                    match result {
                        Ok(()) => invocation.return_value(None),
                        Err(error) => invocation.return_dbus_error(
                            "org.mpris.MediaPlayer2.Error.Failed",
                            &error.to_string(),
                        ),
                    }
                })
                .property({
                    let property_engine = Rc::clone(&engine_for_bus);
                    let property_metadata_cache = Rc::clone(&metadata_cache);
                    let property_artwork_state = Rc::clone(&artwork_state);
                    move |_, _, _, _, property| {
                        let is_shutting_down = shutting_down_for_properties.get();
                        let snapshot = property_engine.snapshot().unwrap_or_default();
                        match property {
                            "PlaybackStatus" => {
                                if is_shutting_down {
                                    "Stopped".to_variant()
                                } else {
                                    mpris_playback_status(snapshot.status).to_variant()
                                }
                            }
                            "LoopStatus" => match snapshot.repeat_mode {
                                RepeatMode::Off => "None",
                                RepeatMode::All => "Playlist",
                                RepeatMode::Track => "Track",
                            }
                            .to_variant(),
                            "Rate" | "MinimumRate" | "MaximumRate" => 1.0_f64.to_variant(),
                            "Shuffle" => snapshot.shuffle.to_variant(),
                            "Metadata" => {
                                if is_shutting_down {
                                    gtk::glib::VariantDict::new(None).end()
                                } else {
                                    mpris_metadata(
                                        &snapshot,
                                        &property_metadata_cache,
                                        &property_artwork_state,
                                    )
                                }
                            }
                            "Volume" => f64::from(snapshot.output.volume).to_variant(),
                            "Position" => {
                                if is_shutting_down {
                                    0_i64.to_variant()
                                } else {
                                    (snapshot.position.as_micros().min(i64::MAX as u128) as i64)
                                        .to_variant()
                                }
                            }
                            "CanGoNext" => (!is_shutting_down && snapshot.can_go_next).to_variant(),
                            "CanGoPrevious" => {
                                (!is_shutting_down && snapshot.can_go_previous).to_variant()
                            }
                            "CanPlay" => (!is_shutting_down && snapshot.can_play).to_variant(),
                            "CanPause" => {
                                (!is_shutting_down && mpris_can_pause(&snapshot)).to_variant()
                            }
                            "CanSeek" => {
                                (!is_shutting_down && mpris_can_seek(&snapshot)).to_variant()
                            }
                            "CanControl" => (!is_shutting_down).to_variant(),
                            _ => ().to_variant(),
                        }
                    }
                })
                .set_property({
                    let property_engine = Rc::clone(&engine_for_bus);
                    move |_, _, _, _, property, value| {
                        if shutting_down_for_setter.get() {
                            return false;
                        }
                        match property {
                            "Shuffle" => value.get::<bool>().is_some_and(|enabled| {
                                property_engine.set_shuffle(enabled).is_ok()
                            }),
                            "LoopStatus" => value.get::<String>().is_some_and(|mode| {
                                let repeat_mode = match mode.as_str() {
                                    "None" => RepeatMode::Off,
                                    "Playlist" => RepeatMode::All,
                                    "Track" => RepeatMode::Track,
                                    _ => return false,
                                };
                                property_engine.set_repeat_mode(repeat_mode).is_ok()
                            }),
                            "Volume" => value.get::<f64>().is_some_and(|volume| {
                                property_engine.set_volume(volume as f32).is_ok()
                            }),
                            "Rate" => value
                                .get::<f64>()
                                .is_some_and(|rate| (rate - 1.0).abs() < f64::EPSILON),
                            _ => false,
                        }
                    }
                })
                .build()
            {
                Ok(id) => id,
                Err(error) => {
                    let _ = connection.unregister_object(root_registration);
                    tracing::warn!(%error, "Could not export the MPRIS player interface");
                    return;
                }
            };

            *exported_objects_for_bus.borrow_mut() = Some((
                connection.clone(),
                vec![root_registration, player_registration],
            ));

            let signal_connection = connection.clone();
            let signal_engine = Rc::clone(&engine_for_bus);
            let signal_metadata_cache = Rc::clone(&metadata_cache);
            let signal_artwork_state = Rc::clone(&artwork_state);
            let signal_metadata_dirty = Rc::clone(&metadata_dirty);
            let signal_state = Rc::new(RefCell::new((
                None::<PathBuf>,
                PlaybackStatus::Stopped,
                false,
                RepeatMode::Off,
                1.0_f32,
                None::<usize>,
                0_usize,
                false,
                false,
                false,
                false,
            )));
            let source = gtk::glib::timeout_add_local(Duration::from_millis(500), move || {
                let Ok(snapshot) = signal_engine.snapshot() else {
                    return gtk::glib::ControlFlow::Continue;
                };
                let current = (
                    snapshot.current_track.clone(),
                    snapshot.status,
                    snapshot.shuffle,
                    snapshot.repeat_mode,
                    snapshot.output.volume,
                    snapshot.queue_index,
                    snapshot.queue_len,
                    snapshot.can_go_next,
                    snapshot.can_go_previous,
                    mpris_can_pause(&snapshot),
                    mpris_can_seek(&snapshot),
                );
                let playback_changed = *signal_state.borrow() != current;
                let metadata_changed = signal_metadata_dirty.replace(false);
                if playback_changed || metadata_changed {
                    *signal_state.borrow_mut() = current;
                    let changed = gtk::glib::VariantDict::new(None);
                    changed.insert("PlaybackStatus", mpris_playback_status(snapshot.status));
                    changed.insert(
                        "Metadata",
                        mpris_metadata(&snapshot, &signal_metadata_cache, &signal_artwork_state),
                    );
                    changed.insert("CanGoNext", snapshot.can_go_next);
                    changed.insert("CanGoPrevious", snapshot.can_go_previous);
                    changed.insert("CanPlay", snapshot.can_play);
                    changed.insert("CanPause", mpris_can_pause(&snapshot));
                    changed.insert("CanSeek", mpris_can_seek(&snapshot));
                    changed.insert("Shuffle", snapshot.shuffle);
                    changed.insert(
                        "LoopStatus",
                        match snapshot.repeat_mode {
                            RepeatMode::Off => "None",
                            RepeatMode::All => "Playlist",
                            RepeatMode::Track => "Track",
                        },
                    );
                    changed.insert("Volume", f64::from(snapshot.output.volume));
                    let parameters =
                        mpris_properties_changed_parameters(MPRIS_PLAYER_IFACE, changed.end());
                    if let Err(error) = signal_connection.emit_signal(
                        None,
                        MPRIS_OBJECT_PATH,
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                        Some(&parameters),
                    ) {
                        tracing::debug!(%error, "Could not publish MPRIS property changes");
                    }
                }
                gtk::glib::ControlFlow::Continue
            });
            *signal_source_for_bus.borrow_mut() = Some(source);
            tracing::info!("MPRIS media player service exported");
        },
        |_, name| tracing::info!(name, "MPRIS media player bus name acquired"),
        |_, name| {
            tracing::warn!(
                name,
                "MPRIS media player bus name is unavailable or was lost"
            )
        },
    );
    let owner_id = Rc::new(RefCell::new(Some(owner_id)));
    let shutdown_signal_source = Rc::clone(&signal_source);
    let shutdown_exported_objects = Rc::clone(&exported_objects);
    let shutdown_owner_id = Rc::clone(&owner_id);
    let shutdown_state = Rc::clone(&shutting_down);
    let shutdown: Rc<dyn Fn()> = Rc::new(move || {
        shutdown_state.set(true);
        if let Some(source) = shutdown_signal_source.borrow_mut().take() {
            source.remove();
        }

        let exported = shutdown_exported_objects.borrow_mut().take();
        if let Some((connection, registrations)) = exported {
            let parameters = mpris_properties_changed_parameters(
                MPRIS_PLAYER_IFACE,
                mpris_shutdown_properties(),
            );
            if let Err(error) = connection.emit_signal(
                None,
                MPRIS_OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                Some(&parameters),
            ) {
                tracing::warn!(%error, "Could not publish the final MPRIS playback state");
            } else if let Err(error) = connection.flush_sync(None::<&gio::Cancellable>) {
                tracing::warn!(%error, "Could not flush the final MPRIS playback state");
            } else {
                tracing::info!("MPRIS final stopped state published");
            }

            let connection_unique_name = connection.unique_name().map(|name| name.to_string());
            if let Some(owner_id) = shutdown_owner_id.borrow_mut().take() {
                gio::bus_unown_name(owner_id);
                tracing::info!("MPRIS bus name ownership released through GIO");
            }

            match connection.call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameHasOwner",
                Some(&(MPRIS_BUS_NAME,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                1_000,
                None::<&gio::Cancellable>,
            ) {
                Ok(reply) => match reply.get::<(bool,)>() {
                    Some((false,)) => {
                        tracing::info!("MPRIS media player bus name release verified");
                    }
                    Some((true,)) => {
                        match connection.call_sync(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "GetNameOwner",
                            Some(&(MPRIS_BUS_NAME,).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            1_000,
                            None::<&gio::Cancellable>,
                        ) {
                            Ok(reply) => match reply.get::<(String,)>() {
                                Some((owner,))
                                    if connection_unique_name.as_deref()
                                        == Some(owner.as_str()) =>
                                {
                                    tracing::warn!(
                                        %owner,
                                        "MPRIS media player bus name is still owned by Neyva's connection after shutdown"
                                    );
                                }
                                Some((owner,)) => {
                                    tracing::warn!(
                                        %owner,
                                        "MPRIS media player bus name is owned by another connection after shutdown"
                                    );
                                }
                                None => {
                                    tracing::warn!(
                                        "MPRIS name-owner lookup returned an unexpected response"
                                    );
                                }
                            },
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Could not identify the MPRIS bus-name owner after shutdown"
                                );
                            }
                        }
                    }
                    None => {
                        tracing::warn!("MPRIS name-owner check returned an unexpected response");
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, "Could not verify that the MPRIS bus name was released");
                }
            }

            for registration in registrations {
                if let Err(error) = connection.unregister_object(registration) {
                    tracing::debug!(%error, "Could not unregister an MPRIS interface during shutdown");
                }
            }
        } else if let Some(owner_id) = shutdown_owner_id.borrow_mut().take() {
            gio::bus_unown_name(owner_id);
        }
    });
    let shutdown_on_exit = Rc::clone(&shutdown);
    application.connect_shutdown(move |_| shutdown_on_exit());
    shutdown
}

fn mpris_properties_changed_parameters(
    interface: &str,
    changed: gtk::glib::Variant,
) -> gtk::glib::Variant {
    gtk::glib::Variant::tuple_from_iter([
        interface.to_variant(),
        changed,
        Vec::<String>::new().to_variant(),
    ])
}

fn mpris_shutdown_properties() -> gtk::glib::Variant {
    let changed = gtk::glib::VariantDict::new(None);
    changed.insert("PlaybackStatus", "Stopped");
    changed.insert("Metadata", gtk::glib::VariantDict::new(None).end());
    changed.insert("Position", 0_i64);
    changed.insert("CanGoNext", false);
    changed.insert("CanGoPrevious", false);
    changed.insert("CanPlay", false);
    changed.insert("CanPause", false);
    changed.insert("CanSeek", false);
    changed.insert("CanControl", false);
    changed.end()
}

fn mpris_playback_status(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Stopped | PlaybackStatus::Finished | PlaybackStatus::Failed => "Stopped",
    }
}

#[derive(Clone, Default)]
struct TrackMetadata {
    title: String,
    artist: Option<String>,
    cover_path: Option<PathBuf>,
    cover_url: Option<String>,
}

fn read_track_metadata(path: &Path) -> TrackMetadata {
    let fallback_title = path
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("Unknown Track")
        .to_owned();
    let mut metadata = TrackMetadata {
        title: fallback_title,
        ..Default::default()
    };
    let tagged_metadata = crate::library::tagged_metadata::read(path);
    if let Some(title) = tagged_metadata.title.as_deref() {
        metadata.title = title.to_owned();
    }
    metadata.artist = tagged_metadata.artist.clone();

    metadata
}

fn mpris_artists(artist: Option<String>) -> Vec<String> {
    match artist.filter(|artist| !artist.trim().is_empty()) {
        Some(artist) => vec![artist],
        None => vec!["Unknown Artist".to_owned()],
    }
}

fn mpris_track_id(path: &Path) -> gtk::glib::variant::ObjectPath {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    let track_id = format!("/org/mpris/MediaPlayer2/Track/{:016x}", hasher.finish());
    gtk::glib::variant::ObjectPath::try_from(track_id)
        .expect("generated MPRIS object path is valid")
}

enum MprisSeekAction {
    Seek(Duration),
    Next,
}

fn mpris_can_pause(snapshot: &PlaybackSnapshot) -> bool {
    snapshot.current_track.is_some()
}

fn mpris_can_seek(snapshot: &PlaybackSnapshot) -> bool {
    snapshot.current_track.is_some() && snapshot.duration.is_some()
}

fn mpris_seek_action(snapshot: &PlaybackSnapshot, offset: i64) -> Option<MprisSeekAction> {
    if !mpris_can_seek(snapshot) {
        return None;
    }

    let duration = snapshot.duration?;
    let current = snapshot.position.as_micros().min(i128::MAX as u128) as i128;
    let target = current.saturating_add(i128::from(offset));
    if target < 0 {
        return Some(MprisSeekAction::Seek(Duration::ZERO));
    }

    let duration_micros = duration.as_micros().min(i128::MAX as u128) as i128;
    if target > duration_micros {
        return Some(MprisSeekAction::Next);
    }

    Some(MprisSeekAction::Seek(Duration::from_micros(
        u64::try_from(target).ok()?,
    )))
}

fn mpris_set_position_target(
    snapshot: &PlaybackSnapshot,
    track_id: Option<gtk::glib::variant::ObjectPath>,
    position: Option<i64>,
) -> Option<Duration> {
    let current_track = snapshot.current_track.as_deref()?;
    let duration = snapshot.duration?;
    let expected_track_id = mpris_track_id(current_track);
    if track_id.as_ref() != Some(&expected_track_id) {
        return None;
    }

    let position = Duration::from_micros(u64::try_from(position?).ok()?);
    (position <= duration).then_some(position)
}

fn emit_mpris_seeked(connection: &gio::DBusConnection, position: Duration) {
    let position = position.as_micros().min(i64::MAX as u128) as i64;
    let parameters = (position,).to_variant();
    if let Err(error) = connection.emit_signal(
        None,
        MPRIS_OBJECT_PATH,
        MPRIS_PLAYER_IFACE,
        "Seeked",
        Some(&parameters),
    ) {
        tracing::debug!(%error, "Could not publish the MPRIS seek position");
    }
}

fn mpris_artwork_url(path: &Path, state: &NotificationState) -> Option<String> {
    state
        .resolved_artwork
        .as_ref()
        .filter(|(resolved_track, _)| resolved_track == path)
        .map(|(_, artwork_path)| gio::File::for_path(artwork_path).uri().to_string())
}

fn mpris_metadata(
    snapshot: &PlaybackSnapshot,
    cache: &Rc<RefCell<Option<(PathBuf, TrackMetadata)>>>,
    artwork_state: &Rc<RefCell<NotificationState>>,
) -> gtk::glib::Variant {
    let metadata = gtk::glib::VariantDict::new(None);
    if let Some(path) = snapshot.current_track.as_ref() {
        let track_metadata = {
            let mut cached = cache.borrow_mut();
            if cached
                .as_ref()
                .is_none_or(|(cached_path, _)| cached_path != path)
            {
                *cached = Some((path.clone(), read_track_metadata(path)));
            }
            cached
                .as_ref()
                .map(|(_, metadata)| metadata.clone())
                .unwrap_or_default()
        };
        metadata.insert("xesam:title", track_metadata.title);
        metadata.insert("xesam:artist", mpris_artists(track_metadata.artist));
        let art_url = mpris_artwork_url(path, &artwork_state.borrow()).or(track_metadata.cover_url);
        if let Some(art_url) = art_url {
            metadata.insert("mpris:artUrl", art_url);
        }
        metadata.insert("mpris:trackid", mpris_track_id(path));
        if let Some(duration) = snapshot.duration {
            metadata.insert(
                "mpris:length",
                duration.as_micros().min(i64::MAX as u128) as i64,
            );
        }
    }
    metadata.end()
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{
        LEGACY_PLAYBACK_QUEUE_V2_MAGIC, LEGACY_PLAYBACK_QUEUE_V3_MAGIC, decode_playback_queue,
        load_legacy_last_track, load_playback_queue, load_reconciled_playback_queue_with_status,
        mpris_artists, mpris_can_pause, mpris_can_seek, mpris_seek_action,
        mpris_set_position_target, mpris_track_id, notification_delivery_enabled,
        persist_playback_queue, persist_playback_queue_and_remove_legacy_last_track,
        playback_queue_state, reconcile_playback_queue_state, should_notify_now_playing,
        should_update_now_playing_artwork, transient_notifications_enabled,
    };
    use crate::audio::{PlaybackQueueState, PlaybackSnapshot, PlaybackStatus, RepeatMode};
    use crate::config::AppConfig;
    use std::collections::HashMap;

    #[test]
    fn loads_legacy_last_track_state_without_rewriting_it() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let track = directory.path().join("current.flac");
        let state_file = directory.path().join("last-track");
        std::fs::write(&track, b"audio")?;
        std::fs::write(&state_file, track.as_os_str().as_bytes())?;

        assert_eq!(load_legacy_last_track(&state_file), Some(track));
        Ok(())
    }

    #[test]
    fn removes_legacy_last_track_only_after_queue_state_is_saved() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let track = directory.path().join("current.flac");
        let legacy_state_file = directory.path().join("last-track");
        let queue_state_file = directory.path().join("playback-queue");
        std::fs::write(&track, b"audio")?;
        std::fs::write(&legacy_state_file, track.as_os_str().as_bytes())?;

        let invalid_state = PlaybackQueueState {
            tracks: vec![track.clone()],
            current_index: Some(1),
            current_track: Some(track.clone()),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0],
            shuffle_cursor: Some(0),
            shuffle_played: vec![false],
            previous_shuffle_order: Vec::new(),
        };
        assert!(
            persist_playback_queue_and_remove_legacy_last_track(
                &queue_state_file,
                &legacy_state_file,
                &invalid_state,
            )
            .is_err()
        );
        assert!(legacy_state_file.is_file());
        assert!(!queue_state_file.exists());

        let empty_state = PlaybackQueueState::default();
        persist_playback_queue_and_remove_legacy_last_track(
            &queue_state_file,
            &legacy_state_file,
            &empty_state,
        )?;
        assert_eq!(load_playback_queue(&queue_state_file), Some(empty_state));
        assert!(legacy_state_file.is_file());

        let state = PlaybackQueueState {
            tracks: vec![track.clone()],
            current_index: Some(0),
            current_track: Some(track),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0],
            shuffle_cursor: Some(0),
            shuffle_played: vec![false],
            previous_shuffle_order: Vec::new(),
        };
        persist_playback_queue_and_remove_legacy_last_track(
            &queue_state_file,
            &legacy_state_file,
            &state,
        )?;

        assert_eq!(load_playback_queue(&queue_state_file), Some(state));
        assert!(!legacy_state_file.exists());
        Ok(())
    }

    #[test]
    fn playback_queue_snapshot_preserves_queue_order_and_detached_current() {
        let previous = PathBuf::from("/music/previous.flac");
        let next = PathBuf::from("/music/next.flac");
        let current = PathBuf::from("/music/current.flac");
        let snapshot = PlaybackSnapshot {
            current_track: Some(current.clone()),
            queue_cursor: Some(1),
            queue_current_removed: true,
            queue_tracks: std::sync::Arc::new(vec![previous.clone(), next.clone()]),
            queue_shuffle_order: std::sync::Arc::new(vec![0, 1]),
            queue_shuffle_cursor: Some(0),
            queue_shuffle_played: std::sync::Arc::new(vec![true, false]),
            queue_previous_shuffle_order: std::sync::Arc::new(Vec::new()),
            shuffle: true,
            repeat_mode: RepeatMode::All,
            ..PlaybackSnapshot::default()
        };

        let state = playback_queue_state(&snapshot);

        assert_eq!(state.tracks, vec![previous, next]);
        assert_eq!(state.current_index, Some(1));
        assert_eq!(state.current_track, Some(current));
        assert!(state.current_removed);
        assert_eq!(state.shuffle_order, vec![0, 1]);
        assert_eq!(state.shuffle_cursor, Some(0));
        assert!(state.previous_shuffle_order.is_empty());
        assert!(state.shuffle);
        assert_eq!(state.repeat_mode, RepeatMode::All);
    }

    #[test]
    fn persists_and_restores_the_complete_queue_including_non_utf8_paths() -> anyhow::Result<()> {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let second_track = PathBuf::from(OsString::from_vec(vec![
            b's', b'e', b'c', b'o', b'n', b'd', 0xff,
        ]));
        let state = PlaybackQueueState {
            tracks: vec![
                PathBuf::from("/music/first.flac"),
                second_track.clone(),
                PathBuf::from("/music/third.ogg"),
            ],
            current_index: Some(1),
            current_track: Some(second_track),
            current_removed: false,
            shuffle: true,
            repeat_mode: RepeatMode::All,
            shuffle_order: vec![2, 1, 0],
            shuffle_cursor: Some(1),
            shuffle_played: vec![true, false, true],
            previous_shuffle_order: vec![0, 2, 1],
        };

        persist_playback_queue(&state_file, &state)?;

        assert_eq!(load_playback_queue(&state_file), Some(state));
        Ok(())
    }

    #[test]
    fn persists_a_removed_current_track_without_reordering_the_queue() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let state = PlaybackQueueState {
            tracks: vec![
                PathBuf::from("/music/previous.flac"),
                PathBuf::from("/music/next.flac"),
            ],
            current_index: Some(2),
            current_track: Some(PathBuf::from("/music/now-playing.flac")),
            current_removed: true,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0, 1],
            shuffle_cursor: Some(2),
            shuffle_played: vec![true, false],
            previous_shuffle_order: vec![1, 0],
        };

        persist_playback_queue(&state_file, &state)?;

        assert_eq!(load_playback_queue(&state_file), Some(state));
        Ok(())
    }

    #[test]
    fn restores_legacy_queue_states_without_restoring_their_position() -> anyhow::Result<()> {
        let tracks = vec![
            PathBuf::from("/music/first.flac"),
            PathBuf::from("/music/current.flac"),
        ];
        let current_track = Some(PathBuf::from("/music/current.flac"));
        let current_path = current_track.as_ref().unwrap().as_os_str().as_bytes();
        let mut v2 = Vec::new();
        v2.extend_from_slice(LEGACY_PLAYBACK_QUEUE_V2_MAGIC);
        v2.extend_from_slice(&2_u32.to_le_bytes());
        v2.extend_from_slice(&1_u64.to_le_bytes());
        v2.extend_from_slice(&123_u64.to_le_bytes());
        v2.push(1);
        v2.push(1);
        v2.push(0);
        v2.extend_from_slice(&(current_path.len() as u32).to_le_bytes());
        v2.extend_from_slice(current_path);
        for track in &tracks {
            let path = track.as_os_str().as_bytes();
            v2.extend_from_slice(&(path.len() as u32).to_le_bytes());
            v2.extend_from_slice(path);
        }

        let mut v3 = Vec::new();
        v3.extend_from_slice(LEGACY_PLAYBACK_QUEUE_V3_MAGIC);
        v3.extend_from_slice(&2_u32.to_le_bytes());
        v3.extend_from_slice(&1_u64.to_le_bytes());
        v3.push(1);
        v3.push(1);
        v3.push(0);
        v3.extend_from_slice(&(current_path.len() as u32).to_le_bytes());
        v3.extend_from_slice(current_path);
        for track in &tracks {
            let path = track.as_os_str().as_bytes();
            v3.extend_from_slice(&(path.len() as u32).to_le_bytes());
            v3.extend_from_slice(path);
        }

        let expected = PlaybackQueueState {
            tracks,
            current_index: Some(1),
            current_track,
            current_removed: false,
            shuffle: true,
            repeat_mode: RepeatMode::All,
            shuffle_order: vec![0, 1],
            shuffle_cursor: Some(1),
            shuffle_played: vec![true, true],
            previous_shuffle_order: vec![0, 1],
        };

        assert_eq!(decode_playback_queue(&v2), Some(expected.clone()));
        assert_eq!(decode_playback_queue(&v3), Some(expected));
        Ok(())
    }

    #[test]
    fn persists_an_empty_queue_to_clear_the_previous_session() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let state = PlaybackQueueState::default();

        persist_playback_queue(&state_file, &state)?;

        assert_eq!(load_playback_queue(&state_file), Some(state));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn persisted_queue_state_is_owner_only() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        persist_playback_queue(&state_file, &PlaybackQueueState::default())?;

        let mode = std::fs::metadata(state_file)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[test]
    fn rejects_invalid_persisted_queue_state() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        std::fs::write(&state_file, b"not a queue state")?;

        assert_eq!(load_playback_queue(&state_file), None);
        Ok(())
    }

    #[test]
    fn mpris_properties_changed_parameters_use_the_standard_signature() {
        let changed = gtk::glib::VariantDict::new(None);
        changed.insert("CanPlay", true);

        let parameters =
            super::mpris_properties_changed_parameters(super::MPRIS_PLAYER_IFACE, changed.end());

        assert_eq!(parameters.type_().as_str(), "(sa{sv}as)");
    }

    #[test]
    fn mpris_shutdown_state_disables_playback_controls() {
        let properties = gtk::glib::VariantDict::new(Some(&super::mpris_shutdown_properties()));

        assert_eq!(
            properties.lookup::<String>("PlaybackStatus").unwrap(),
            Some("Stopped".to_owned())
        );
        assert_eq!(properties.lookup::<bool>("CanPlay").unwrap(), Some(false));
        assert_eq!(properties.lookup::<bool>("CanPause").unwrap(), Some(false));
        assert_eq!(properties.lookup::<bool>("CanSeek").unwrap(), Some(false));
        assert_eq!(
            properties.lookup::<bool>("CanControl").unwrap(),
            Some(false)
        );
    }

    fn mpris_test_snapshot() -> PlaybackSnapshot {
        PlaybackSnapshot {
            current_track: Some(PathBuf::from("/music/current.flac")),
            position: Duration::from_secs(10),
            duration: Some(Duration::from_secs(120)),
            can_play: true,
            ..PlaybackSnapshot::default()
        }
    }

    #[test]
    fn mpris_pause_capability_is_available_for_paused_tracks_only() {
        let mut snapshot = mpris_test_snapshot();
        snapshot.status = PlaybackStatus::Paused;

        assert!(mpris_can_pause(&snapshot));

        snapshot.current_track = None;
        snapshot.can_play = true;
        assert!(!mpris_can_pause(&snapshot));
    }

    #[test]
    fn mpris_set_position_ignores_stale_track_ids() {
        let snapshot = mpris_test_snapshot();
        let stale_track_id = gtk::glib::variant::ObjectPath::try_from(
            "/org/mpris/MediaPlayer2/Track/0000000000000000",
        )
        .unwrap();

        assert_eq!(
            mpris_set_position_target(&snapshot, Some(stale_track_id), Some(30_000_000)),
            None
        );
    }

    #[test]
    fn mpris_set_position_rejects_negative_and_out_of_range_positions() {
        let snapshot = mpris_test_snapshot();
        let track_id = mpris_track_id(snapshot.current_track.as_deref().unwrap());

        assert_eq!(
            mpris_set_position_target(&snapshot, Some(track_id.clone()), Some(-1)),
            None
        );
        assert_eq!(
            mpris_set_position_target(&snapshot, Some(track_id.clone()), Some(120_000_001)),
            None
        );
        assert_eq!(
            mpris_set_position_target(&snapshot, Some(track_id), Some(45_000_000)),
            Some(Duration::from_secs(45))
        );
    }

    #[test]
    fn mpris_seek_clamps_before_start_and_advances_past_track_end() {
        let snapshot = mpris_test_snapshot();

        assert!(matches!(
            mpris_seek_action(&snapshot, -20_000_000),
            Some(super::MprisSeekAction::Seek(position)) if position.is_zero()
        ));
        assert!(matches!(
            mpris_seek_action(&snapshot, 111_000_000),
            Some(super::MprisSeekAction::Next)
        ));
        assert!(matches!(
            mpris_seek_action(&snapshot, 5_000_000),
            Some(super::MprisSeekAction::Seek(position))
                if position == Duration::from_secs(15)
        ));
    }

    #[test]
    fn mpris_seek_is_disabled_without_a_seekable_current_track() {
        let mut snapshot = mpris_test_snapshot();
        snapshot.duration = None;

        assert!(!mpris_can_seek(&snapshot));
        assert!(mpris_seek_action(&snapshot, 5_000_000).is_none());
    }

    #[test]
    fn mpris_artwork_url_uses_only_the_current_track_resolution() {
        let track = Path::new("/music/current.flac");
        let other_track = Path::new("/music/other.flac");
        let state = super::NotificationState {
            resolved_artwork: Some((track.to_path_buf(), PathBuf::from("/cache/cover art.jpg"))),
            ..Default::default()
        };

        assert_eq!(
            super::mpris_artwork_url(track, &state).as_deref(),
            Some("file:///cache/cover%20art.jpg")
        );
        assert!(super::mpris_artwork_url(other_track, &state).is_none());
    }

    #[test]
    fn mpris_metadata_always_contains_a_nonempty_artist() {
        assert_eq!(mpris_artists(None), vec!["Unknown Artist"]);
        assert_eq!(
            mpris_artists(Some("   ".to_owned())),
            vec!["Unknown Artist"]
        );
        assert_eq!(
            mpris_artists(Some("Example Artist".to_owned())),
            vec!["Example Artist"]
        );
    }

    #[test]
    fn playback_notifications_have_an_independent_master_switch() {
        let mut config = AppConfig::default();
        assert!(notification_delivery_enabled(&config));
        config.background.keep_running = false;
        config.background.show_tray_icon = false;
        assert!(notification_delivery_enabled(&config));
        config.background.notifications_enabled = false;
        assert!(!notification_delivery_enabled(&config));
    }

    #[test]
    fn desktop_notifications_are_transient_on_gnome() {
        assert!(transient_notifications_enabled(true));
        assert!(!transient_notifications_enabled(false));
    }

    #[test]
    fn transient_notifications_use_the_standard_freedesktop_signature() {
        let parameters = super::transient_notification_parameters(
            "Playback Finished",
            "",
            None,
            42,
            false,
            true,
        );

        assert_eq!(parameters.type_().as_str(), "(susssasa{sv}i)");
        assert_eq!(parameters.child_value(1).get::<u32>(), Some(42));
        assert_eq!(
            parameters.child_value(3).get::<String>().as_deref(),
            Some("Playback Finished")
        );
        assert_eq!(
            parameters.child_value(4).get::<String>().as_deref(),
            Some("")
        );
    }

    #[test]
    fn transient_notifications_use_the_application_icon_and_cover_image() {
        let parameters = super::transient_notification_parameters(
            "Track Title",
            "Artist",
            Some(Path::new("/tmp/cover art.png")),
            0,
            false,
            true,
        );
        let hints = gtk::glib::VariantDict::new(Some(&parameters.child_value(6)));

        assert_eq!(
            parameters.child_value(2).get::<String>().as_deref(),
            Some("io.github.rekt0ro.Neyva"),
        );
        assert_eq!(
            hints.lookup::<String>("image-path").unwrap(),
            Some("file:///tmp/cover%20art.png".to_owned()),
        );
        assert_eq!(hints.lookup::<bool>("transient").unwrap(), Some(true));
    }

    #[test]
    fn transient_artwork_updates_replace_the_existing_notification_silently() {
        let parameters = super::transient_notification_parameters(
            "Track Title",
            "Artist",
            Some(Path::new("/tmp/cover art.png")),
            42,
            true,
            true,
        );
        let hints = gtk::glib::VariantDict::new(Some(&parameters.child_value(6)));

        assert_eq!(parameters.child_value(1).get::<u32>(), Some(42));
        assert_eq!(hints.lookup::<u8>("urgency").unwrap(), Some(0));
        assert_eq!(hints.lookup::<bool>("suppress-sound").unwrap(), Some(true));
    }

    #[test]
    fn artwork_notification_refresh_requires_the_same_track_and_a_missing_cover() {
        let track = Path::new("/music/current.flac");
        let other_track = Path::new("/music/other.flac");
        let cover = Path::new("/cache/artwork/remote-cover.jpg");
        let mut state = super::NotificationState {
            notified_track: Some(track.to_path_buf()),
            now_playing_notification_id: Some(42),
            ..Default::default()
        };

        assert!(should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            true,
            true,
            Some(cover),
        ));
        assert!(should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Paused,
            true,
            true,
            Some(cover),
        ));
        assert!(!should_update_now_playing_artwork(
            Some(other_track),
            &state,
            PlaybackStatus::Playing,
            true,
            true,
            Some(cover),
        ));
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Stopped,
            true,
            true,
            Some(cover),
        ));
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            false,
            true,
            Some(cover),
        ));
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            true,
            false,
            Some(cover),
        ));
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            true,
            true,
            None,
        ));

        state.notified_cover_path = Some(cover.to_path_buf());
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            true,
            true,
            Some(cover),
        ));
    }

    #[test]
    fn closed_notifications_are_not_treated_as_replaceable_or_rearmed() {
        let track = Path::new("/music/current.flac");
        let mut state = super::NotificationState {
            notified_track: Some(track.to_path_buf()),
            notified_cover_path: None,
            now_playing_notification_id: Some(42),
            finished_notification_id: Some(84),
            ..Default::default()
        };

        super::handle_notification_closed(&mut state, 42);

        assert_eq!(state.now_playing_notification_id, None);
        assert_eq!(state.notified_track.as_deref(), Some(track));
        assert_eq!(state.finished_notification_id, Some(84));
        assert!(!should_update_now_playing_artwork(
            Some(track),
            &state,
            PlaybackStatus::Playing,
            true,
            true,
            Some(Path::new("/cache/cover.jpg")),
        ));

        super::handle_notification_closed(&mut state, 84);
        assert_eq!(state.finished_notification_id, None);
    }

    #[test]
    fn now_playing_notifications_are_sent_for_each_new_track() {
        let previous_track = Path::new("/music/previous.flac");
        let current_track = Path::new("/music/current.flac");

        assert!(should_notify_now_playing(
            Some(current_track),
            Some(previous_track),
            PlaybackStatus::Playing,
            true,
        ));
        assert!(!should_notify_now_playing(
            Some(current_track),
            Some(previous_track),
            PlaybackStatus::Playing,
            false,
        ));
        assert!(!should_notify_now_playing(
            Some(current_track),
            Some(previous_track),
            PlaybackStatus::Paused,
            true,
        ));
        assert!(!should_notify_now_playing(
            Some(current_track),
            Some(current_track),
            PlaybackStatus::Playing,
            true,
        ));
    }
    #[test]
    fn removes_missing_saved_tracks_and_preserves_the_current_track() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let current = directory.path().join("current.flac");
        let missing = directory.path().join("missing.flac");
        let next = directory.path().join("next.flac");
        std::fs::write(&current, b"audio")?;
        std::fs::write(&missing, b"audio")?;
        std::fs::write(&next, b"audio")?;
        let state = PlaybackQueueState {
            tracks: vec![current.clone(), missing.clone(), next.clone()],
            current_index: Some(0),
            current_track: Some(current.clone()),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0, 1, 2],
            shuffle_cursor: Some(0),
            shuffle_played: vec![true, false, false],
            previous_shuffle_order: Vec::new(),
        };
        persist_playback_queue(&state_file, &state)?;
        std::fs::remove_file(&missing)?;

        let restored = load_reconciled_playback_queue_with_status(&state_file)
            .0
            .expect("a saved queue should still be restored");
        assert_eq!(restored.tracks, vec![current.clone(), next]);
        assert_eq!(restored.current_track, Some(current));
        assert_eq!(restored.current_index, Some(0));
        assert!(!restored.current_removed);
        assert!(restored.is_valid());
        Ok(())
    }

    #[test]
    fn skips_a_missing_current_track_and_selects_the_next_existing_track() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let missing = directory.path().join("missing-current.flac");
        let next = directory.path().join("next.flac");
        std::fs::write(&missing, b"audio")?;
        std::fs::write(&next, b"audio")?;
        let state = PlaybackQueueState {
            tracks: vec![missing.clone(), next.clone()],
            current_index: Some(0),
            current_track: Some(missing.clone()),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0, 1],
            shuffle_cursor: Some(0),
            shuffle_played: vec![true, false],
            previous_shuffle_order: Vec::new(),
        };
        persist_playback_queue(&state_file, &state)?;
        std::fs::remove_file(&missing)?;

        let restored = load_reconciled_playback_queue_with_status(&state_file)
            .0
            .expect("a saved queue should still be restored");
        assert_eq!(restored.tracks, vec![next.clone()]);
        assert_eq!(restored.current_track, Some(next));
        assert_eq!(restored.current_index, Some(0));
        assert!(!restored.current_removed);
        assert!(restored.is_valid());
        Ok(())
    }

    #[test]
    fn reports_nothing_to_play_when_every_saved_track_is_missing() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let state_file = directory.path().join("playback-queue");
        let missing = directory.path().join("missing.flac");
        std::fs::write(&missing, b"audio")?;
        let state = PlaybackQueueState {
            tracks: vec![missing.clone()],
            current_index: Some(0),
            current_track: Some(missing.clone()),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0],
            shuffle_cursor: Some(0),
            shuffle_played: vec![true],
            previous_shuffle_order: Vec::new(),
        };
        persist_playback_queue(&state_file, &state)?;
        std::fs::remove_file(&missing)?;

        let (restored, nothing_to_play) = load_reconciled_playback_queue_with_status(&state_file);

        assert!(nothing_to_play);
        let restored = restored.expect("the empty reconciled queue should be restored");
        assert!(restored.tracks.is_empty());
        assert!(restored.current_track.is_none());
        assert!(restored.is_valid());
        Ok(())
    }

    #[test]
    fn keeps_queue_entries_when_their_filesystem_is_unavailable() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let offline = directory.path().join("offline.flac");
        let device_id = std::fs::metadata(directory.path())?.dev().wrapping_add(1);
        let state = PlaybackQueueState {
            tracks: vec![offline.clone()],
            current_index: Some(0),
            current_track: Some(offline.clone()),
            current_removed: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            shuffle_order: vec![0],
            shuffle_cursor: Some(0),
            shuffle_played: vec![true],
            previous_shuffle_order: Vec::new(),
        };
        let devices = HashMap::from([(offline, device_id)]);

        let (restored, changed) = reconcile_playback_queue_state(state.clone(), &devices);

        assert!(!changed);
        assert_eq!(restored, state);
        Ok(())
    }
}
