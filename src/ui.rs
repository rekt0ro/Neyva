use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use adw::prelude::*;
use anyhow::Context;
use gtk::gio::prelude::{ActionMapExt, ApplicationExt, MountExt, VolumeExt, VolumeMonitorExt};

use crate::audio::{
    AudioBackendKind, AudioEngine, AudioOutputConfig, AudioOutputState, AudioOutputStatus,
    PcmSampleFormat, PipeWireGraphRateStatus, PlaybackStatus, RepeatMode, SourceQualityReport,
    SourceQualityVerdict, TrackDecoder, VISUALIZER_BANDS,
};
use crate::config::{AccentColorPreference, AppConfig, ColorScheme};
use crate::database::{
    LibraryAlbum, LibraryEntity, LibraryTrack, LibraryTrackPage, ScannedTrack, TrackPageCursor,
    path_from_database_key, path_to_database_key,
};
use crate::library::LibraryMonitor;
use crate::library::artist_artwork::ArtistArtworkLoader;
use crate::library::artwork::ArtworkLoader;
use crate::library::worker::DatabaseWorker;

#[path = "audio/waveform_cache.rs"]
mod waveform_cache;

use waveform_cache::{TrackFingerprint, WAVEFORM_SAMPLE_COUNT, WaveformCache};

const WINDOW_MINIMUM_WIDTH: i32 = 800;
const WINDOW_MINIMUM_HEIGHT: i32 = 600;
const WINDOW_DEFAULT_WIDTH: i32 = 1200;
const WINDOW_DEFAULT_HEIGHT: i32 = 750;
const MAIN_NAV_SIDEBAR_WIDTH_FRACTION: f64 = 0.18;
const MAIN_NAV_SIDEBAR_MIN_WIDTH: f64 = 180.0;
const MAIN_NAV_SIDEBAR_MAX_WIDTH: f64 = 220.0;
const PAGE_SECTION_SPACING: i32 = 24;
const PAGE_CONTENT_MARGIN: i32 = 12;
const PAGE_CONTENT_MAXIMUM_WIDTH: i32 = 1200;
const PAGE_CONTENT_TIGHTENING_THRESHOLD: i32 = 900;
const TRACK_DETAIL_HEADING_SPACING: i32 = 4;
const NOW_PLAYING_HERO_SPACING: i32 = 16;
const NOW_PLAYING_COMPACT_HERO_SPACING: i32 = 14;
const NOW_PLAYING_HERO_BOTTOM_INSET: i32 = 2;
const PAGE_SIZE: usize = 100;
const FILES_PAGE_SIZE: usize = 200;
const QUEUE_LIMIT: usize = 500;
const QUEUE_DURATION_CACHE_CAPACITY: usize = 32_768;
const COLLECTION_CARD_WIDTH: i32 = 140;
const COLLECTION_CARD_HEIGHT: i32 = 180;
const COLLECTION_CARD_ARTWORK_SIZE: i32 = 100;
const COLLECTION_CARD_PLACEHOLDER_ICON_SIZE: i32 = 72;
const COLLECTION_CARD_LABEL_WIDTH_CHARS: i32 = 12;
#[cfg(test)]
const CARD_SHADOW_GUTTER: i32 = 12;
const COLLECTION_CARD_SHADOW_PADDING: [i32; 4] = [8, 10, 12, 10];
const COLLECTION_GRID_SPACING: i32 = 0;
const COLLECTION_GRID_MIN_COLUMNS: u32 = 3;
const COLLECTION_GRID_MAX_COLUMNS: u32 = 7;
const COLLECTION_VIEWPORT_CSS_CLASSES: [&str; 2] = ["card", "collection-viewport"];
const COLLECTION_VIEWPORT_CONTENT_INSET: i32 = 8;
const COLLECTION_VIEWPORT_ALIGNMENT: gtk::Align = gtk::Align::Start;
const CONTEXT_MENU_WIDTH: i32 = 280;
const FILES_SIDEBAR_MIN_WIDTH: i32 = 184;
const FILES_SIDEBAR_DEFAULT_WIDTH: i32 = 196;
const FILES_SIDEBAR_MAX_WIDTH: i32 = 260;
const MOUSE_BACK_BUTTON: u32 = 8;
const MOUSE_FORWARD_BUTTON: u32 = 9;

type FilesEntry = (PathBuf, bool);
type DurationLookupResult = (PathBuf, Option<Duration>);
type FilesDurationLabels =
    Rc<RefCell<std::collections::HashMap<PathBuf, gtk::glib::WeakRef<gtk::Label>>>>;
type FilesDurationLabelSlot = Rc<RefCell<Option<FilesDurationLabels>>>;
type FilesDurationSenderSlot = Rc<RefCell<Option<std::sync::mpsc::Sender<PathBuf>>>>;
type FilesDurationCache = Rc<RefCell<HashMap<PathBuf, Option<Duration>>>>;
type FilesDurationRequests = Rc<RefCell<HashSet<PathBuf>>>;

struct FilesVisibleRow {
    row: gtk::glib::WeakRef<gtk::Box>,
    item: gtk::glib::WeakRef<gtk::ListItem>,
}

type FilesVisibleRows = Rc<RefCell<HashMap<PathBuf, FilesVisibleRow>>>;
type FilesQueueTracks = Rc<RefCell<HashSet<PathBuf>>>;

#[derive(Default)]
struct FilesDragSelectionState {
    anchor: Option<u32>,
    original_selection: Vec<u32>,
    last_position: Option<u32>,
    start_x: f64,
    start_y: f64,
    drag_started: bool,
}
type DurationLookupWorker = (
    std::sync::mpsc::Sender<PathBuf>,
    Receiver<DurationLookupResult>,
    Arc<std::sync::atomic::AtomicBool>,
);
type QueueDurationCache = Rc<RefCell<HashMap<PathBuf, Option<Duration>>>>;
type QueueDurationRequests = Rc<RefCell<HashSet<PathBuf>>>;
type QueueDurationOrder = Rc<RefCell<VecDeque<PathBuf>>>;
type QueueDurationSenderSlot = Rc<RefCell<Option<std::sync::mpsc::Sender<PathBuf>>>>;
type QueueDurationRequest = Rc<dyn Fn(usize)>;
type TrackSelections = Rc<RefCell<Vec<gtk::SingleSelection>>>;
type TrackListReceiver = Receiver<std::result::Result<Vec<LibraryTrack>, String>>;
type TrackListQuery = Rc<dyn Fn() -> anyhow::Result<TrackListReceiver>>;
const FAVORITES_PLAYLIST: &str = "Favorites";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilesMouseNavigationAction {
    Back,
    Forward,
}

fn files_mouse_navigation_action(
    button: u32,
    library_visible: bool,
    files_visible: bool,
    can_go_back: bool,
    can_go_forward: bool,
) -> Option<FilesMouseNavigationAction> {
    if !library_visible || !files_visible {
        return None;
    }

    match button {
        MOUSE_BACK_BUTTON if can_go_back => Some(FilesMouseNavigationAction::Back),
        MOUSE_FORWARD_BUTTON if can_go_forward => Some(FilesMouseNavigationAction::Forward),
        _ => None,
    }
}

fn clamp_files_sidebar_position(position: i32) -> i32 {
    position.min(FILES_SIDEBAR_MAX_WIDTH)
}

fn should_resume_play_now(
    current_track: Option<&Path>,
    status: PlaybackStatus,
    selected_track: &Path,
    resume_track: Option<&Path>,
) -> bool {
    let matches_track = current_track == Some(selected_track)
        || resume_track.is_some_and(|resume_track| current_track == Some(resume_track));
    matches_track && matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavigationCollectionKind {
    Album,
    Artist,
    Genre,
    Playlist,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AppNavigationSnapshot {
    root: String,
    page: String,
    search_query: String,
    album_view: String,
    album_id: Option<i64>,
    artist_view: String,
    artist_id: Option<i64>,
    genre_view: String,
    genre_id: Option<i64>,
    playlist_view: String,
    playlist_id: Option<i64>,
}

#[derive(Default)]
struct AppNavigationHistory {
    entries: Vec<AppNavigationSnapshot>,
    index: usize,
    replaying: bool,
}

impl AppNavigationHistory {
    fn new(initial: AppNavigationSnapshot) -> Self {
        Self {
            entries: vec![initial],
            index: 0,
            replaying: false,
        }
    }

    fn record(&mut self, snapshot: AppNavigationSnapshot) {
        if self.entries.get(self.index) == Some(&snapshot) {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(snapshot);
        self.index = self.entries.len() - 1;
    }

    fn update_search_query(&mut self, query: &str) {
        if let Some(current) = self.entries.get_mut(self.index)
            && current.root == "search"
            && !query.is_empty()
        {
            current.search_query = query.to_owned();
        }
    }

    fn back(&mut self) -> Option<AppNavigationSnapshot> {
        if self.index == 0 {
            return None;
        }
        self.index -= 1;
        self.entries.get(self.index).cloned()
    }

    fn forward(&mut self) -> Option<AppNavigationSnapshot> {
        if self.index + 1 >= self.entries.len() {
            return None;
        }
        self.index += 1;
        self.entries.get(self.index).cloned()
    }
}

#[derive(Clone)]
struct NavigationCollection {
    kind: NavigationCollectionKind,
    stack: gtk::Stack,
    id: Rc<Cell<Option<i64>>>,
    collection_model: gtk::StringList,
    detail_pager: Option<EntityTrackPage>,
    playlist_pager: Option<PlaylistTrackPage>,
    title: gtk::Label,
    subtitle: gtk::Label,
    items_name: &'static str,
    detail_name: &'static str,
}

impl NavigationCollection {
    fn view_name(&self) -> String {
        self.stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| self.items_name.to_owned())
    }

    fn restore(&self, view_name: &str, id: Option<i64>, reload_detail: bool) {
        let id_changed = self.id.get() != id;
        self.id.set(id);
        let view_name = if id.is_some() {
            view_name
        } else {
            self.items_name
        };
        self.stack.set_visible_child_name(view_name);
        if view_name != self.detail_name {
            return;
        }
        let Some(id) = id else {
            return;
        };

        let (title, subtitle) = match self.kind {
            NavigationCollectionKind::Album => {
                collection_metadata(&self.collection_model, id, ContextCollectionKind::Album)
            }
            NavigationCollectionKind::Artist => {
                collection_metadata(&self.collection_model, id, ContextCollectionKind::Artist)
            }
            NavigationCollectionKind::Genre => {
                collection_metadata(&self.collection_model, id, ContextCollectionKind::Genre)
            }
            NavigationCollectionKind::Playlist => {
                playlist_navigation_metadata(&self.collection_model, id)
            }
        };
        self.title.set_text(&title);
        set_optional_subtitle(&self.subtitle, &subtitle);
        if !reload_detail && !id_changed {
            return;
        }

        let result = match self.kind {
            NavigationCollectionKind::Album
            | NavigationCollectionKind::Artist
            | NavigationCollectionKind::Genre => {
                let Some(pager) = self.detail_pager.as_ref() else {
                    return;
                };
                pager.refresh()
            }
            NavigationCollectionKind::Playlist => {
                if let Some(pager) = self.playlist_pager.as_ref() {
                    pager.refresh();
                }
                Ok(())
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, collection_id = id, "Could not restore collection navigation");
        }
    }
}

#[derive(Clone)]
struct AppNavigationController {
    root_stack: gtk::Stack,
    page_stack: gtk::Stack,
    split: adw::OverlaySplitView,
    search_entry: gtk::SearchEntry,
    search_suppressed: Rc<Cell<bool>>,
    details: [NavigationCollection; 4],
    history: Rc<RefCell<AppNavigationHistory>>,
    pending_record: Rc<RefCell<Option<gtk::glib::SourceId>>>,
}

impl AppNavigationController {
    fn new(
        root_stack: gtk::Stack,
        page_stack: gtk::Stack,
        split: adw::OverlaySplitView,
        search_entry: gtk::SearchEntry,
        search_suppressed: Rc<Cell<bool>>,
        details: [NavigationCollection; 4],
    ) -> Rc<Self> {
        let mut controller = Self {
            root_stack,
            page_stack,
            split,
            search_entry,
            search_suppressed,
            details,
            history: Rc::new(RefCell::new(AppNavigationHistory::default())),
            pending_record: Rc::new(RefCell::new(None)),
        };
        let initial = controller.snapshot();
        controller.history = Rc::new(RefCell::new(AppNavigationHistory::new(initial)));
        Rc::new(controller)
    }

    fn snapshot(&self) -> AppNavigationSnapshot {
        let root = self
            .root_stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_default();
        AppNavigationSnapshot {
            search_query: if root == "search" {
                self.search_entry.text().to_string()
            } else {
                String::new()
            },
            root,
            page: self
                .page_stack
                .visible_child_name()
                .map(|name| name.to_string())
                .unwrap_or_default(),
            album_view: self.details[0].view_name(),
            album_id: self.details[0].id.get(),
            artist_view: self.details[1].view_name(),
            artist_id: self.details[1].id.get(),
            genre_view: self.details[2].view_name(),
            genre_id: self.details[2].id.get(),
            playlist_view: self.details[3].view_name(),
            playlist_id: self.details[3].id.get(),
        }
    }

    fn record_current(&self) {
        if self.history.borrow().replaying {
            return;
        }
        self.history.borrow_mut().record(self.snapshot());
    }

    fn schedule_record(self: &Rc<Self>) {
        if self.history.borrow().replaying || self.pending_record.borrow().is_some() {
            return;
        }
        let controller = Rc::downgrade(self);
        let pending_record = Rc::clone(&self.pending_record);
        let source = gtk::glib::idle_add_local_once(move || {
            pending_record.borrow_mut().take();
            if let Some(controller) = controller.upgrade() {
                controller.record_current();
            }
        });
        *self.pending_record.borrow_mut() = Some(source);
    }

    fn update_search_query(&self, query: &str) {
        if self.history.borrow().replaying || self.search_suppressed.get() {
            return;
        }
        if self.root_stack.visible_child_name().as_deref() == Some("search") {
            self.history.borrow_mut().update_search_query(query);
        }
    }

    fn watch(self: &Rc<Self>) {
        let controller = Rc::downgrade(self);
        self.root_stack.connect_visible_child_notify(move |_| {
            if let Some(controller) = controller.upgrade() {
                controller.schedule_record();
            }
        });

        let controller = Rc::downgrade(self);
        self.page_stack.connect_visible_child_notify(move |_| {
            if let Some(controller) = controller.upgrade() {
                controller.schedule_record();
            }
        });

        for detail in &self.details {
            let stack = detail.stack.clone();
            let controller = Rc::downgrade(self);
            stack.connect_visible_child_notify(move |_| {
                if let Some(controller) = controller.upgrade() {
                    controller.schedule_record();
                }
            });
        }

        let controller = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |entry| {
            if let Some(controller) = controller.upgrade() {
                controller.update_search_query(entry.text().as_str());
            }
        });
    }

    fn restore(&self, snapshot: AppNavigationSnapshot) {
        self.history.borrow_mut().replaying = true;

        if self.search_entry.text().as_str() != snapshot.search_query {
            self.search_suppressed.set(snapshot.search_query.is_empty());
            self.search_entry.set_text(&snapshot.search_query);
        }
        self.root_stack.set_visible_child_name(&snapshot.root);
        self.page_stack.set_visible_child_name(&snapshot.page);
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
        self.details[0].restore(
            &snapshot.album_view,
            snapshot.album_id,
            snapshot.root == "library" && snapshot.page == "albums",
        );
        self.details[1].restore(
            &snapshot.artist_view,
            snapshot.artist_id,
            snapshot.root == "library" && snapshot.page == "artists",
        );
        self.details[2].restore(
            &snapshot.genre_view,
            snapshot.genre_id,
            snapshot.root == "library" && snapshot.page == "genres",
        );
        self.details[3].restore(
            &snapshot.playlist_view,
            snapshot.playlist_id,
            snapshot.root == "library" && snapshot.page == "playlists",
        );

        self.history.borrow_mut().replaying = false;
    }

    fn navigate_back(&self) -> bool {
        self.flush_pending_record();
        let snapshot = self.history.borrow_mut().back();
        if let Some(snapshot) = snapshot {
            self.restore(snapshot);
            true
        } else {
            false
        }
    }

    fn navigate_forward(&self) -> bool {
        self.flush_pending_record();
        let snapshot = self.history.borrow_mut().forward();
        if let Some(snapshot) = snapshot {
            self.restore(snapshot);
            true
        } else {
            false
        }
    }

    fn flush_pending_record(&self) {
        if let Some(source) = self.pending_record.borrow_mut().take() {
            source.remove();
        }
        self.record_current();
    }
}

fn playlist_navigation_metadata(model: &gtk::StringList, playlist_id: i64) -> (String, String) {
    for position in 0..model.n_items() {
        let Some(value) = model.string(position) else {
            continue;
        };
        let mut fields = value.splitn(3, '\t');
        let Some(id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        if id == playlist_id {
            let name = fields.next().unwrap_or("Playlist").to_owned();
            let count = playlist_track_count_from_summary_row(&value).filter(|count| *count > 0);
            let subtitle = count.map(format_track_count).unwrap_or_default();
            return (name, subtitle);
        }
    }
    ("Playlist".to_owned(), String::new())
}

fn attach_app_mouse_navigation(
    window: &adw::ApplicationWindow,
    navigation: Rc<AppNavigationController>,
) {
    let active_button = Rc::new(Cell::new(None::<u32>));
    let active_button_for_event = Rc::clone(&active_button);
    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Bubble);
    controller.connect_event(move |_, event| {
        let Some(button_event) = event.downcast_ref::<gtk::gdk::ButtonEvent>() else {
            return gtk::glib::Propagation::Proceed;
        };
        let button = button_event.button();

        match event.event_type() {
            gtk::gdk::EventType::ButtonPress => {
                let handled = match button {
                    MOUSE_BACK_BUTTON => navigation.navigate_back(),
                    MOUSE_FORWARD_BUTTON => navigation.navigate_forward(),
                    _ => false,
                };
                if !handled {
                    return gtk::glib::Propagation::Proceed;
                }
                active_button_for_event.set(Some(button));
                gtk::glib::Propagation::Stop
            }
            gtk::gdk::EventType::ButtonRelease if active_button_for_event.get() == Some(button) => {
                active_button_for_event.set(None);
                gtk::glib::Propagation::Stop
            }
            _ => gtk::glib::Propagation::Proceed,
        }
    });
    window.add_controller(controller);
}

fn attach_files_mouse_priority_navigation(
    files_page: &impl IsA<gtk::Widget>,
    content_stack: &gtk::Stack,
    page_stack: &gtk::Stack,
    back_button: &gtk::Button,
    forward_button: &gtk::Button,
) {
    let content_stack = content_stack.clone();
    let page_stack = page_stack.clone();
    let back_button = back_button.clone();
    let forward_button = forward_button.clone();
    let active_button = Rc::new(Cell::new(None::<u32>));
    let active_button_for_event = Rc::clone(&active_button);

    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    controller.connect_event(move |_, event| {
        let Some(button_event) = event.downcast_ref::<gtk::gdk::ButtonEvent>() else {
            return gtk::glib::Propagation::Proceed;
        };
        let button = button_event.button();

        match event.event_type() {
            gtk::gdk::EventType::ButtonPress => {
                let action = files_mouse_navigation_action(
                    button,
                    content_stack.visible_child_name().as_deref() == Some("library"),
                    page_stack.visible_child_name().as_deref() == Some("files"),
                    back_button.is_sensitive(),
                    forward_button.is_sensitive(),
                );
                let Some(action) = action else {
                    return gtk::glib::Propagation::Proceed;
                };

                active_button_for_event.set(Some(button));
                match action {
                    FilesMouseNavigationAction::Back => back_button.emit_clicked(),
                    FilesMouseNavigationAction::Forward => forward_button.emit_clicked(),
                }
                gtk::glib::Propagation::Stop
            }
            gtk::gdk::EventType::ButtonRelease if active_button_for_event.get() == Some(button) => {
                active_button_for_event.set(None);
                gtk::glib::Propagation::Stop
            }
            _ => gtk::glib::Propagation::Proceed,
        }
    });
    files_page.add_controller(controller);
}

pub(crate) type OpenFilesHandler = Rc<RefCell<Option<Rc<dyn Fn(Vec<PathBuf>)>>>>;

#[derive(Clone)]
struct ToastManager {
    overlay: gtk::glib::WeakRef<adw::ToastOverlay>,
    active: Rc<RefCell<Option<adw::Toast>>>,
}

impl ToastManager {
    fn new(overlay: &adw::ToastOverlay) -> Self {
        Self {
            overlay: overlay.downgrade(),
            active: Rc::new(RefCell::new(None)),
        }
    }

    fn add_toast(&self, toast: adw::Toast) {
        let Some(overlay) = self.overlay.upgrade() else {
            return;
        };

        let previous = self.active.borrow_mut().take();
        if let Some(previous) = previous {
            previous.dismiss();
        }

        let active = toast.clone();
        overlay.add_toast(toast);
        *self.active.borrow_mut() = Some(active);
    }
}

fn queue_finished_transition(previous: PlaybackStatus, current: PlaybackStatus) -> bool {
    previous != PlaybackStatus::Finished && current == PlaybackStatus::Finished
}

#[derive(Default)]
struct TrackPageState {
    tracks: Vec<LibraryTrack>,
    query: String,
    cursor: Option<TrackPageCursor>,
    has_more: bool,
    loading_more: bool,
    reset_pending: bool,
    generation: u64,
}

type TrackPageCompletion = Box<dyn FnOnce(bool) + 'static>;

type EntityTrackLoader = fn(
    &mut crate::database::Database,
    i64,
    usize,
    Option<TrackPageCursor>,
) -> anyhow::Result<LibraryTrackPage>;

#[derive(Clone)]
struct EntityTrackPage {
    worker: Rc<DatabaseWorker>,
    model: gtk::StringList,
    load_more: gtk::Button,
    state: Rc<RefCell<TrackPageState>>,
    entity_id: Rc<Cell<Option<i64>>>,
    load_tracks: EntityTrackLoader,
}

impl EntityTrackPage {
    fn new(
        worker: Rc<DatabaseWorker>,
        model: gtk::StringList,
        state: Rc<RefCell<TrackPageState>>,
        entity_id: Rc<Cell<Option<i64>>>,
        load_tracks: EntityTrackLoader,
    ) -> Self {
        let page = Self {
            worker,
            model,
            load_more: gtk::Button::with_label("Load more"),
            state,
            entity_id,
            load_tracks,
        };
        page.load_more.add_css_class("flat");
        page.load_more.set_halign(gtk::Align::Center);
        page.load_more.set_margin_top(8);
        page.load_more.set_margin_bottom(8);
        page.load_more.set_visible(false);

        let button = page.load_more.downgrade();
        let worker = Rc::clone(&page.worker);
        let model = page.model.clone();
        let state = Rc::clone(&page.state);
        let entity_id = Rc::clone(&page.entity_id);
        let load_tracks = page.load_tracks;
        page.load_more.connect_clicked(move |_| {
            let Some(load_more) = button.upgrade() else {
                return;
            };
            let page = Self {
                worker: Rc::clone(&worker),
                model: model.clone(),
                load_more,
                state: Rc::clone(&state),
                entity_id: Rc::clone(&entity_id),
                load_tracks,
            };
            if let Err(error) = page.request(false, None) {
                tracing::warn!(%error, "Could not schedule an entity track page");
            }
        });
        page
    }

    fn refresh(&self) -> anyhow::Result<()> {
        self.request(true, None)
    }

    fn refresh_with_completion(
        &self,
        completed: impl FnOnce(bool) + 'static,
    ) -> anyhow::Result<()> {
        self.request(true, Some(Box::new(completed)))
    }

    fn request(
        &self,
        mut reset: bool,
        completed: Option<TrackPageCompletion>,
    ) -> anyhow::Result<()> {
        if !reset && self.state.borrow().reset_pending {
            reset = true;
        }

        let Some(entity_id) = self.entity_id.get() else {
            {
                let mut state = self.state.borrow_mut();
                state.generation = state.generation.wrapping_add(1);
                state.tracks.clear();
                state.query.clear();
                state.cursor = None;
                state.has_more = false;
                state.loading_more = false;
                state.reset_pending = false;
            }
            clear_model(&self.model);
            self.load_more.set_label("Load more");
            self.load_more.set_sensitive(true);
            self.load_more.set_visible(false);
            if let Some(completed) = completed {
                completed(true);
            }
            return Ok(());
        };

        let (cursor, generation) = {
            let mut state = self.state.borrow_mut();
            if reset {
                state.generation = state.generation.wrapping_add(1);
                state.cursor = None;
                state.has_more = false;
                state.loading_more = true;
                state.reset_pending = true;
                (None, state.generation)
            } else {
                if !state.has_more || state.loading_more {
                    return Ok(());
                }
                state.loading_more = true;
                (state.cursor.clone(), state.generation)
            }
        };

        self.load_more.set_sensitive(false);
        self.load_more.set_label("Loading...");
        self.load_more.set_visible(true);

        let load_tracks = self.load_tracks;
        let receiver = match self
            .worker
            .submit(move |database| load_tracks(database, entity_id, PAGE_SIZE, cursor))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                let mut state = self.state.borrow_mut();
                state.loading_more = false;
                state.has_more = true;
                self.load_more.set_sensitive(true);
                self.load_more.set_label("Retry");
                self.load_more.set_visible(true);
                return Err(error);
            }
        };

        let page = self.clone();
        receive_result(receiver, move |result| {
            let mut state = page.state.borrow_mut();
            if state.generation != generation || page.entity_id.get() != Some(entity_id) {
                return;
            }
            state.loading_more = false;
            page.load_more.set_sensitive(true);
            let loaded = result.is_ok();
            match result {
                Ok(page_result) => {
                    state.cursor = page_result.next_cursor;
                    state.has_more = state.cursor.is_some();
                    let tracks = page_result.tracks;
                    if reset {
                        let rows = tracks.iter().map(track_row).collect::<Vec<_>>();
                        let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
                        page.model
                            .splice(0, page.model.n_items(), additions.as_slice());
                        state.tracks = tracks;
                        state.query.clear();
                        state.reset_pending = false;
                    } else {
                        for track in &tracks {
                            page.model.append(&track_row(track));
                        }
                        state.tracks.extend(tracks);
                    }
                    page.load_more.set_label("Load more");
                    page.load_more.set_visible(state.has_more);
                }
                Err(error) => {
                    state.has_more = true;
                    page.load_more.set_label("Retry");
                    page.load_more.set_visible(true);
                    tracing::warn!(%error, entity_id, "Could not load collection tracks");
                }
            }
            drop(state);
            if let Some(completed) = completed {
                completed(loaded);
            }
        });
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CollectionPageKind {
    Albums,
    Artists,
    Genres,
}

enum CollectionPageResult {
    Albums(Vec<LibraryAlbum>),
    Artists(Vec<LibraryEntity>),
    Genres(Vec<LibraryEntity>),
}

#[derive(Default)]
struct CollectionPageState {
    cursor: Option<(String, i64)>,
    has_more: bool,
    loading: bool,
    generation: u64,
}

#[derive(Clone)]
struct CollectionPage {
    worker: Rc<DatabaseWorker>,
    model: gtk::StringList,
    load_more: gtk::Button,
    kind: CollectionPageKind,
    state: Rc<RefCell<CollectionPageState>>,
}

impl CollectionPage {
    fn new(worker: Rc<DatabaseWorker>, kind: CollectionPageKind) -> Self {
        let page = Self {
            worker,
            model: gtk::StringList::new(&[]),
            load_more: gtk::Button::with_label("Load more"),
            kind,
            state: Rc::new(RefCell::new(CollectionPageState::default())),
        };
        page.load_more.add_css_class("flat");
        page.load_more.set_halign(gtk::Align::Center);
        page.load_more.set_margin_top(8);
        page.load_more.set_margin_bottom(8);
        page.load_more.set_visible(false);

        let button = page.load_more.downgrade();
        let worker = Rc::clone(&page.worker);
        let model = page.model.clone();
        let state = Rc::clone(&page.state);
        let kind = page.kind;
        page.load_more.connect_clicked(move |_| {
            let Some(button) = button.upgrade() else {
                return;
            };
            let page = Self {
                worker: Rc::clone(&worker),
                model: model.clone(),
                load_more: button,
                kind,
                state: Rc::clone(&state),
            };
            let reset = page.state.borrow().cursor.is_none();
            if let Err(error) = page.request(reset) {
                tracing::warn!(%error, "Could not schedule collection page");
            }
        });
        page
    }

    fn refresh(&self) {
        if let Err(error) = self.request(true) {
            tracing::warn!(%error, "Could not schedule collection refresh");
        }
    }

    fn request(&self, reset: bool) -> anyhow::Result<()> {
        let (cursor, generation) = {
            let mut state = self.state.borrow_mut();
            if !reset && (!state.has_more || state.loading) {
                return Ok(());
            }
            if reset {
                state.generation = state.generation.wrapping_add(1);
                state.cursor = None;
                state.has_more = false;
            }
            state.loading = true;
            (
                if reset { None } else { state.cursor.clone() },
                state.generation,
            )
        };

        self.load_more.set_sensitive(false);
        self.load_more.set_label("Loading...");
        if !reset || self.model.n_items() > 0 {
            self.load_more.set_visible(true);
        }

        let kind = self.kind;
        let receiver = match self.worker.submit(move |database| {
            let cursor = cursor.as_ref().map(|(name, id)| (name.as_str(), *id));
            match kind {
                CollectionPageKind::Albums => Ok(CollectionPageResult::Albums(
                    database.list_albums_with_artwork_page(PAGE_SIZE + 1, cursor)?,
                )),
                CollectionPageKind::Artists => Ok(CollectionPageResult::Artists(
                    database.list_artists_page(PAGE_SIZE + 1, cursor)?,
                )),
                CollectionPageKind::Genres => Ok(CollectionPageResult::Genres(
                    database.list_genres_page(PAGE_SIZE + 1, cursor)?,
                )),
            }
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                self.state.borrow_mut().loading = false;
                self.load_more.set_sensitive(true);
                self.load_more.set_label("Retry");
                self.load_more.set_visible(true);
                return Err(error);
            }
        };

        let page = self.clone();
        receive_result(receiver, move |result| {
            let mut state = page.state.borrow_mut();
            if state.generation != generation {
                return;
            }
            state.loading = false;
            page.load_more.set_sensitive(true);
            match result {
                Ok(result) => {
                    let (rows, has_more, cursor) = match result {
                        CollectionPageResult::Albums(albums) => {
                            let has_more = albums.len() > PAGE_SIZE;
                            let visible = albums.into_iter().take(PAGE_SIZE).collect::<Vec<_>>();
                            let cursor = visible.last().map(|album| (album.name.clone(), album.id));
                            let rows = visible
                                .into_iter()
                                .map(|album| {
                                    let artist = clean_field(&album.artist);
                                    let track_count = album.track_count.to_string();
                                    format!(
                                        "{}\t{}\t{}\t{}\t{}",
                                        album.id,
                                        clean_field(&album.name),
                                        artist,
                                        track_count,
                                        clean_field(&album.first_track_path)
                                    )
                                })
                                .collect::<Vec<_>>();
                            (rows, has_more, cursor)
                        }
                        CollectionPageResult::Artists(entities)
                        | CollectionPageResult::Genres(entities) => {
                            let has_more = entities.len() > PAGE_SIZE;
                            let visible = entities.into_iter().take(PAGE_SIZE).collect::<Vec<_>>();
                            let cursor = visible
                                .last()
                                .map(|entity| (entity.name.clone(), entity.id));
                            let rows = visible
                                .into_iter()
                                .map(|entity| {
                                    format!(
                                        "{}\t{}\t{}",
                                        entity.id,
                                        clean_field(&entity.name),
                                        format_track_count(entity.track_count)
                                    )
                                })
                                .collect::<Vec<_>>();
                            (rows, has_more, cursor)
                        }
                    };
                    state.has_more = has_more;
                    state.cursor = cursor;
                    if reset {
                        let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
                        page.model
                            .splice(0, page.model.n_items(), additions.as_slice());
                    } else {
                        for row in &rows {
                            page.model.append(row);
                        }
                    }
                    page.load_more.set_label("Load more");
                    page.load_more.set_visible(state.has_more);
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not load a collection page");
                    page.load_more.set_label("Retry");
                    page.load_more.set_visible(true);
                }
            }
        });
        Ok(())
    }
}

const PLAYLIST_TRACK_PAGE_SIZE: usize = 100;

#[derive(Clone, Copy)]
enum PlaylistTrackPageKind {
    Favorites,
    Playlist,
}

#[derive(Default)]
struct PlaylistTrackPageState {
    active_playlist_id: Option<i64>,
    offset: usize,
    cursor: Option<TrackPageCursor>,
    has_more: bool,
    loading: bool,
    reset_pending: bool,
    generation: u64,
}

fn can_append_playlist_membership(state: &mut PlaylistTrackPageState) -> bool {
    if state.has_more || state.offset >= PLAYLIST_TRACK_PAGE_SIZE {
        state.has_more = true;
        return false;
    }
    true
}

#[derive(Clone)]
struct PlaylistTrackPage {
    worker: Rc<DatabaseWorker>,
    playlist_id: Rc<Cell<Option<i64>>>,
    model: gtk::StringList,
    load_more: gtk::Button,
    kind: PlaylistTrackPageKind,
    state: Rc<RefCell<PlaylistTrackPageState>>,
}

impl PlaylistTrackPage {
    fn new(
        worker: Rc<DatabaseWorker>,
        playlist_id: Rc<Cell<Option<i64>>>,
        kind: PlaylistTrackPageKind,
    ) -> Self {
        let page = Self {
            worker,
            playlist_id,
            model: gtk::StringList::new(&[]),
            load_more: gtk::Button::with_label("Load more"),
            kind,
            state: Rc::new(RefCell::new(PlaylistTrackPageState::default())),
        };
        page.load_more.add_css_class("flat");
        page.load_more.set_halign(gtk::Align::Center);
        page.load_more.set_margin_top(8);
        page.load_more.set_margin_bottom(8);
        page.load_more.set_visible(false);

        let button = page.load_more.downgrade();
        let worker = Rc::clone(&page.worker);
        let playlist_id = Rc::clone(&page.playlist_id);
        let model = page.model.clone();
        let kind = page.kind;
        let state = Rc::clone(&page.state);
        page.load_more.connect_clicked(move |_| {
            let Some(button) = button.upgrade() else {
                return;
            };
            let page = Self {
                worker: Rc::clone(&worker),
                playlist_id: Rc::clone(&playlist_id),
                model: model.clone(),
                load_more: button,
                kind,
                state: Rc::clone(&state),
            };
            let reset = {
                let state = page.state.borrow();
                state.reset_pending || state.active_playlist_id != page.playlist_id.get()
            };
            if let Err(error) = page.request(reset, None) {
                tracing::warn!(%error, "Could not schedule a playlist track page");
            }
        });
        page
    }

    fn refresh(&self) {
        if let Err(error) = self.request(true, None) {
            tracing::warn!(%error, "Could not schedule a playlist track refresh");
        }
    }

    fn refresh_with_completion(
        &self,
        completed: impl FnOnce(bool) + 'static,
    ) -> anyhow::Result<()> {
        self.request(true, Some(Box::new(completed)))
    }

    fn update_membership(
        &self,
        playlist_id: i64,
        track_id: i64,
        is_member: bool,
        track: Option<LibraryTrack>,
    ) {
        if self.playlist_id.get() != Some(playlist_id) {
            return;
        }

        let mut state = self.state.borrow_mut();
        if state.active_playlist_id != Some(playlist_id) {
            return;
        }
        if state.loading || state.reset_pending {
            drop(state);
            self.refresh();
            return;
        }

        let position = (0..self.model.n_items()).find(|position| {
            self.model.string(*position).is_some_and(|value| {
                let key = value.split('\t').next().unwrap_or_default();
                match self.kind {
                    PlaylistTrackPageKind::Favorites => key.parse::<i64>().ok() == Some(track_id),
                    PlaylistTrackPageKind::Playlist => {
                        key.split_once(':')
                            .and_then(|(_, id)| id.parse::<i64>().ok())
                            == Some(track_id)
                    }
                }
            })
        });

        if is_member {
            if position.is_some() {
                return;
            }
            let Some(track) = track else {
                return;
            };
            if !can_append_playlist_membership(&mut state) {
                self.load_more.set_label("Load more");
                self.load_more.set_sensitive(true);
                self.load_more.set_visible(true);
                return;
            }
            let row = match self.kind {
                PlaylistTrackPageKind::Favorites => track_row(&track),
                PlaylistTrackPageKind::Playlist => playlist_track_row(playlist_id, &track),
            };
            self.model.append(&row);
            state.offset = state.offset.saturating_add(1);
        } else if let Some(position) = position {
            self.model.remove(position);
            state.offset = state.offset.saturating_sub(1);
        }
    }

    fn update_memberships(&self, playlist_id: i64, tracks: Vec<LibraryTrack>) {
        if self.playlist_id.get() != Some(playlist_id) {
            return;
        }

        let state = self.state.borrow();
        if state.active_playlist_id != Some(playlist_id) {
            return;
        }
        let refresh = state.loading || state.reset_pending;
        drop(state);

        if refresh {
            self.refresh();
            return;
        }

        for track in tracks {
            self.update_membership(playlist_id, track.id, true, Some(track));
        }
    }

    fn request(
        &self,
        mut reset: bool,
        completed: Option<TrackPageCompletion>,
    ) -> anyhow::Result<()> {
        let Some(playlist_id) = self.playlist_id.get() else {
            {
                let mut state = self.state.borrow_mut();
                state.generation = state.generation.wrapping_add(1);
                state.active_playlist_id = None;
                state.offset = 0;
                state.cursor = None;
                state.has_more = false;
                state.loading = false;
                state.reset_pending = false;
            }
            clear_model(&self.model);
            self.load_more.set_label("Load more");
            self.load_more.set_sensitive(true);
            self.load_more.set_visible(false);
            if let Some(completed) = completed {
                completed(true);
            }
            return Ok(());
        };

        {
            let state = self.state.borrow();
            if !reset && (state.reset_pending || state.active_playlist_id != Some(playlist_id)) {
                reset = true;
            }
        }

        let (cursor, generation) = {
            let mut state = self.state.borrow_mut();
            if !reset {
                if !state.has_more || state.loading {
                    return Ok(());
                }
                state.loading = true;
                (state.cursor.clone(), state.generation)
            } else {
                state.generation = state.generation.wrapping_add(1);
                state.active_playlist_id = Some(playlist_id);
                state.offset = 0;
                state.cursor = None;
                state.has_more = false;
                state.reset_pending = true;
                state.loading = true;
                (None, state.generation)
            }
        };

        self.load_more.set_sensitive(false);
        self.load_more.set_label("Loading...");
        self.load_more.set_visible(true);

        let receiver = match self.worker.submit(move |database| {
            database.playlist_tracks_keyset_page(playlist_id, PLAYLIST_TRACK_PAGE_SIZE, cursor)
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                let mut state = self.state.borrow_mut();
                state.loading = false;
                state.has_more = true;
                self.load_more.set_sensitive(true);
                self.load_more.set_label("Retry");
                self.load_more.set_visible(true);
                return Err(error);
            }
        };

        let page = self.clone();
        receive_result(receiver, move |result| {
            let mut state = page.state.borrow_mut();
            if state.generation != generation || page.playlist_id.get() != Some(playlist_id) {
                return;
            }
            state.loading = false;
            page.load_more.set_sensitive(true);
            let loaded = result.is_ok();
            match result {
                Ok(page_result) => {
                    state.cursor = page_result.next_cursor;
                    state.has_more = state.cursor.is_some();
                    let visible = page_result.tracks;
                    state.offset = state.offset.saturating_add(visible.len());
                    let rows = visible
                        .iter()
                        .map(|track| match page.kind {
                            PlaylistTrackPageKind::Favorites => track_row(track),
                            PlaylistTrackPageKind::Playlist => {
                                playlist_track_row(playlist_id, track)
                            }
                        })
                        .collect::<Vec<_>>();
                    if reset {
                        let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
                        page.model
                            .splice(0, page.model.n_items(), additions.as_slice());
                        state.reset_pending = false;
                    } else {
                        for row in &rows {
                            page.model.append(row);
                        }
                    }
                    page.load_more.set_label("Load more");
                    page.load_more.set_visible(state.has_more);
                }
                Err(error) => {
                    state.has_more = true;
                    page.load_more.set_label("Retry");
                    page.load_more.set_visible(true);
                    tracing::warn!(%error, playlist_id, "Could not load a playlist track page");
                }
            }
            drop(state);
            if let Some(completed) = completed {
                completed(loaded);
            }
        });
        Ok(())
    }
}

fn collection_load_more_is_at_end(
    adjustment_value: f64,
    adjustment_upper: f64,
    page_size: f64,
    button_height: f64,
    button_revealed: bool,
) -> bool {
    let threshold = if button_revealed {
        button_height.max(1.0) + 2.0
    } else {
        2.0
    };
    adjustment_value + page_size >= adjustment_upper - threshold
}

fn append_collection_viewport_page_button(
    page: &adw::Clamp,
    model: &gtk::StringList,
    button: &gtk::Button,
) {
    let Some(content) = page.child().and_downcast::<gtk::Box>() else {
        return;
    };
    let mut child = content.first_child();
    let viewport = loop {
        let Some(current) = child else {
            return;
        };
        child = current.next_sibling();
        if current.has_css_class("collection-viewport") {
            let Ok(viewport) = current.downcast::<gtk::Box>() else {
                return;
            };
            break viewport;
        }
    };
    let Some(stack) = viewport.first_child().and_downcast::<gtk::Stack>() else {
        return;
    };
    let Some(items_page) = stack.child_by_name("items") else {
        return;
    };
    let scroll = if let Some(scroll) = items_page.downcast_ref::<gtk::ScrolledWindow>() {
        scroll.clone()
    } else if let Some(centered) = items_page.downcast_ref::<gtk::CenterBox>() {
        let Some(scroll) = centered
            .center_widget()
            .and_downcast::<gtk::ScrolledWindow>()
        else {
            return;
        };
        scroll
    } else {
        return;
    };
    if scroll.child().is_none() {
        return;
    }

    if let Some(parent) = button.parent() {
        let Ok(parent) = parent.downcast::<gtk::Box>() else {
            return;
        };
        parent.remove(button);
    }

    viewport.remove(&stack);

    let page_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    page_content.set_hexpand(true);
    page_content.set_vexpand(true);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    page_content.append(&stack);

    let load_more_revealer = gtk::Revealer::new();
    load_more_revealer.set_transition_type(gtk::RevealerTransitionType::SlideUp);
    load_more_revealer.set_transition_duration(160);
    load_more_revealer.set_child(Some(button));
    page_content.append(&load_more_revealer);
    viewport.append(&page_content);

    let adjustment = scroll.vadjustment();
    let update_visibility: Rc<dyn Fn()> = {
        let adjustment = adjustment.downgrade();
        let button = button.downgrade();
        let revealer = load_more_revealer.downgrade();
        Rc::new(move || {
            let (Some(adjustment), Some(button), Some(revealer)) =
                (adjustment.upgrade(), button.upgrade(), revealer.upgrade())
            else {
                return;
            };
            let button_height = f64::from(button.measure(gtk::Orientation::Vertical, -1).1);
            let at_end = collection_load_more_is_at_end(
                adjustment.value(),
                adjustment.upper(),
                adjustment.page_size(),
                button_height,
                revealer.reveals_child(),
            );
            revealer.set_reveal_child(button.is_visible() && at_end);
        })
    };

    let update_for_value = Rc::clone(&update_visibility);
    adjustment.connect_value_changed(move |_| update_for_value());
    let update_for_range = Rc::clone(&update_visibility);
    adjustment.connect_changed(move |_| update_for_range());
    let update_for_button = Rc::clone(&update_visibility);
    button.connect_visible_notify(move |_| update_for_button());
    update_visibility();

    stack.set_visible_child_name(if model.n_items() == 0 {
        "empty"
    } else {
        "items"
    });
}

type FilesRefreshSlot = Rc<RefCell<Option<Rc<dyn Fn(Option<PathBuf>)>>>>;
type TrackRowServicesSlot = Rc<RefCell<Option<ContextMenuServices>>>;
type FilesDevicesRefreshSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
type RemoveMusicFolderCallback = Rc<dyn Fn(PathBuf)>;
type RemoveMusicFolderSlot = Rc<RefCell<Option<RemoveMusicFolderCallback>>>;
type WeakRemoveMusicFolderSlot = std::rc::Weak<RefCell<Option<RemoveMusicFolderCallback>>>;

#[derive(Clone, Copy)]
enum ContextListKind {
    Track,
    AllTracks,
    AlbumTrack,
    ArtistTrack,
    GenreTrack,
    Favorites,
    Queue,
    PlaylistTrack,
}

#[derive(Clone, Copy)]
enum TrackPageKind {
    AllTracks,
    Album,
    Artist,
    Genre,
}

#[derive(Clone, Default)]
struct PlaybackHighlightState {
    track_id: Rc<Cell<Option<i64>>>,
    queue_index: Rc<Cell<Option<usize>>>,
    path: Rc<RefCell<Option<PathBuf>>>,
    generation: Rc<Cell<u64>>,
    playing: Rc<Cell<bool>>,
    paused: Rc<Cell<bool>>,
}

#[derive(Clone)]
enum ContextMenuTarget {
    TrackId(i64),
    TrackPage {
        kind: TrackPageKind,
        track_id: i64,
    },
    QueueIndex(usize),
    Album(i64),
    Artist(i64),
    Genre(i64),
    Playlist(i64),
    PlaylistTrack {
        playlist_id: i64,
        track_id: i64,
    },
    StorageDevice {
        volume: Option<gtk::gio::Volume>,
        mount: Option<gtk::gio::Mount>,
        path: Option<PathBuf>,
    },
    FilesSelection {
        selected: Vec<(PathBuf, bool)>,
        folder_tracks: Arc<Vec<PathBuf>>,
    },
    CurrentTrack,
    Background,
}

#[derive(Default)]
struct TrackMenuOptions {
    queue_context: Option<(Arc<Vec<PathBuf>>, usize)>,
    playback_queue_context: Option<(Arc<Vec<PathBuf>>, usize)>,
    resume_track_path: Option<PathBuf>,
    restore_lyrics_on_close: bool,
    queue_entry: bool,
    playback_page: Option<(TrackPageKind, i64)>,
}

type ContextMenuHandler = Rc<dyn Fn(ContextMenuTarget, gtk::Widget, f64, f64)>;
type ContextMenuSlot = Rc<RefCell<Option<ContextMenuHandler>>>;
type WeakContextMenuSlot = std::rc::Weak<RefCell<Option<ContextMenuHandler>>>;

#[derive(Clone, Copy)]
enum ContextCollectionKind {
    Album,
    Artist,
    Genre,
}

struct ContextMenuItem {
    label: String,
    enabled: bool,
    section: u8,
    action: Rc<dyn Fn()>,
}

impl ContextMenuItem {
    fn new(label: impl Into<String>, action: impl Fn() + 'static) -> Self {
        Self {
            label: label.into(),
            enabled: true,
            section: 0,
            action: Rc::new(action),
        }
    }

    fn disabled(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            enabled: false,
            section: 0,
            action: Rc::new(|| {}),
        }
    }

    fn in_section(mut self, section: u8) -> Self {
        self.section = section;
        self
    }
}

const LYRICS_FADE_HEIGHT: f32 = 56.0;
const LYRICS_FADE_MIDPOINT: f32 = 0.55;
const LYRICS_FADE_MIDPOINT_ALPHA: f32 = 0.46;
const LYRICS_FADE_EDGE_TOLERANCE: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LyricsFadeEdges {
    top: bool,
    bottom: bool,
}

fn lyrics_fade_mask_edges(value: f64, lower: f64, upper: f64, page_size: f64) -> LyricsFadeEdges {
    let maximum = (upper - page_size).max(lower);
    if maximum - lower <= LYRICS_FADE_EDGE_TOLERANCE {
        return LyricsFadeEdges::default();
    }

    let value = value.clamp(lower, maximum);
    LyricsFadeEdges {
        top: value > lower + LYRICS_FADE_EDGE_TOLERANCE,
        bottom: value < maximum - LYRICS_FADE_EDGE_TOLERANCE,
    }
}

fn lyrics_fade_mask_stops(height: f32, edges: LyricsFadeEdges) -> Vec<(f32, f32)> {
    let height = height.max(0.0);
    if height <= 0.0 {
        return Vec::new();
    }

    let fade_height = LYRICS_FADE_HEIGHT.min(height * 0.5);
    let midpoint = fade_height * LYRICS_FADE_MIDPOINT;
    let positions = [
        (0.0, if edges.top { 0.0 } else { 1.0 }),
        (
            midpoint / height,
            if edges.top {
                LYRICS_FADE_MIDPOINT_ALPHA
            } else {
                1.0
            },
        ),
        (fade_height / height, 1.0),
        (1.0 - fade_height / height, 1.0),
        (
            1.0 - midpoint / height,
            if edges.bottom {
                LYRICS_FADE_MIDPOINT_ALPHA
            } else {
                1.0
            },
        ),
        (1.0, if edges.bottom { 0.0 } else { 1.0 }),
    ];
    let mut stops: Vec<(f32, f32)> = Vec::with_capacity(positions.len());
    for (position, alpha) in positions {
        if let Some(last) = stops.last_mut()
            && position <= last.0
        {
            if (position - last.0).abs() <= f32::EPSILON {
                last.1 = alpha;
            }
            continue;
        }
        stops.push((position, alpha));
    }

    stops
}

mod lyrics_fade_mask_imp {
    use gtk::gdk;
    use gtk::glib;
    use gtk::graphene;
    use gtk::gsk;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    #[derive(Default)]
    pub struct LyricsFadeMask;

    #[glib::object_subclass]
    impl ObjectSubclass for LyricsFadeMask {
        const NAME: &'static str = "NeyvaLyricsFadeMask";
        type Type = super::LyricsFadeMask;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for LyricsFadeMask {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_layout_manager(Some(gtk::BinLayout::new()));
        }

        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for LyricsFadeMask {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let Some(child) = widget.first_child() else {
                return;
            };
            let width = widget.width() as f32;
            let height = widget.height() as f32;
            if width <= 0.0 || height <= 0.0 {
                widget.snapshot_child(&child, snapshot);
                return;
            }

            let Some(scroll) = child.downcast_ref::<gtk::ScrolledWindow>() else {
                widget.snapshot_child(&child, snapshot);
                return;
            };
            let adjustment = scroll.vadjustment();
            let edges = super::lyrics_fade_mask_edges(
                adjustment.value(),
                adjustment.lower(),
                adjustment.upper(),
                adjustment.page_size(),
            );
            if !edges.top && !edges.bottom {
                widget.snapshot_child(&child, snapshot);
                return;
            }

            let bounds = graphene::Rect::new(0.0, 0.0, width, height);
            let start_point = graphene::Point::new(0.0, 0.0);
            let end_point = graphene::Point::new(0.0, height);
            let stops = super::lyrics_fade_mask_stops(height, edges)
                .into_iter()
                .map(|(position, alpha)| {
                    gsk::ColorStop::new(position, gdk::RGBA::new(1.0, 1.0, 1.0, alpha))
                })
                .collect::<Vec<_>>();

            snapshot.push_mask(gsk::MaskMode::Alpha);
            snapshot.append_linear_gradient(&bounds, &start_point, &end_point, &stops);
            snapshot.pop();
            widget.snapshot_child(&child, snapshot);
            snapshot.pop();
        }
    }
}

gtk::glib::wrapper! {
    pub struct LyricsFadeMask(ObjectSubclass<lyrics_fade_mask_imp::LyricsFadeMask>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LyricsFadeMask {
    fn new(child: &impl IsA<gtk::Widget>) -> Self {
        let mask = gtk::glib::Object::new::<Self>();
        child.set_parent(&mask);
        mask.set_hexpand(true);
        mask.set_vexpand(true);

        let child_widget: &gtk::Widget = child.as_ref();
        if let Some(scroll) = child_widget.downcast_ref::<gtk::ScrolledWindow>() {
            let adjustment = scroll.vadjustment();
            let weak_mask = mask.downgrade();
            adjustment.connect_value_changed(move |_| {
                if let Some(mask) = weak_mask.upgrade() {
                    mask.queue_draw();
                }
            });
            let weak_mask = mask.downgrade();
            adjustment.connect_changed(move |_| {
                if let Some(mask) = weak_mask.upgrade() {
                    mask.queue_draw();
                }
            });
        }

        mask
    }
}

#[derive(Clone)]
struct LyricsLine {
    timestamp: Option<Duration>,
    end_timestamp: Option<Duration>,
    text: String,
}

#[derive(Clone)]
struct LyricsDocument {
    lines: Vec<LyricsLine>,
}

struct NowPlayingInfo {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    metadata_only: bool,
    audio_format: String,
    source_quality: Option<SourceQualityReport>,
    lyrics: Option<LyricsDocument>,
    identified_metadata: Option<ScannedTrack>,
    track_metadata: Option<ScannedTrack>,
}

struct LyricsRow {
    timestamp: Option<Duration>,
    end_timestamp: Option<Duration>,
    seek_position: Rc<Cell<Option<Duration>>>,
    row: gtk::ListBoxRow,
    label: gtk::Label,
}

#[derive(Default)]
struct LyricsViewState {
    rows: Vec<LyricsRow>,
    active: Option<usize>,
    scroll_pending: bool,
}

fn lyrics_scroll_should_retry(
    active_changed: bool,
    scroll_pending: bool,
    scroll_ready: bool,
) -> bool {
    active_changed || scroll_pending || !scroll_ready
}

fn lyrics_highlight_position(position: Duration) -> Duration {
    position
}

fn configure_label_overflow_tooltip(label: &gtk::Label) {
    label.set_has_tooltip(true);
    label.connect_query_tooltip(|label, _, _, _, tooltip| {
        if !label.layout().is_ellipsized() {
            return false;
        }

        tooltip.set_text(Some(label.text().as_str()));
        true
    });
}

fn configure_ellipsized_label(label: &gtk::Label) {
    label.set_hexpand(true);
    label.set_halign(gtk::Align::Fill);
    label.set_single_line_mode(true);
    label.set_wrap(false);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(label);
}

fn configure_wrapped_label(label: &gtk::Label) {
    label.set_hexpand(true);
    label.set_halign(gtk::Align::Fill);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
}

fn label_contains_text(label: &gtk::Label, x: f64, y: f64) -> bool {
    let (offset_x, offset_y) = label.layout_offsets();
    let layout = label.layout();
    let scale = f64::from(gtk::pango::SCALE);
    let layout_x = ((x - f64::from(offset_x)) * scale).round() as i32;
    let layout_y = ((y - f64::from(offset_y)) * scale).round() as i32;
    let (inside, index, _) = layout.xy_to_index(layout_x, layout_y);
    if !inside {
        return false;
    }

    let character = layout.index_to_pos(index);
    let left = character.x().min(character.x() + character.width());
    let right = character.x().max(character.x() + character.width());
    let top = character.y().min(character.y() + character.height());
    let bottom = character.y().max(character.y() + character.height());

    (left..=right).contains(&layout_x) && (top..=bottom).contains(&layout_y)
}

fn set_now_playing_link_hover(label: &gtk::Label, enabled: bool, x: f64, y: f64) {
    let hovered = enabled && label_contains_text(label, x, y);
    label.set_cursor_from_name(enabled.then_some("default"));
    if hovered {
        label.add_css_class("now-playing-link-hover");
    } else {
        label.remove_css_class("now-playing-link-hover");
    }
}

fn keep_now_playing_link_cursor_default(label: &gtk::Label) {
    label.connect_notify_local(Some("cursor"), |label, _| {
        if !label.has_css_class("now-playing-link-enabled") {
            return;
        }
        let cursor_is_default = label
            .cursor()
            .and_then(|cursor| cursor.name())
            .is_some_and(|name| name.as_str() == "default");
        if !cursor_is_default {
            label.set_cursor_from_name(Some("default"));
        }
    });
}

fn set_about_github_link_title(widget: &gtk::Widget) -> bool {
    if widget.type_().name() == "AdwLinkRow"
        && widget.property::<String>("uri") == "https://github.com/rekt0ro/Neyva"
    {
        widget.set_property("title", "GitHub");
        return true;
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        if set_about_github_link_title(&current) {
            return true;
        }
        child = current.next_sibling();
    }

    false
}

fn collect_ellipsized_label_text(widget: &gtk::Widget, texts: &mut Vec<String>) {
    if let Some(label) = widget.downcast_ref::<gtk::Label>() {
        let classes = label.css_classes();
        let is_row_text = classes
            .iter()
            .any(|class| class.as_str() == "title" || class.as_str() == "subtitle");
        if is_row_text && label.layout().is_ellipsized() {
            texts.push(label.text().to_string());
        }
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        collect_ellipsized_label_text(&current, texts);
        child = current.next_sibling();
    }
}

fn configure_widget_overflow_tooltip(widget: &gtk::Widget) {
    widget.set_has_tooltip(true);
    widget.connect_query_tooltip(|widget, _, _, _, tooltip| {
        let mut texts = Vec::new();
        collect_ellipsized_label_text(widget, &mut texts);
        if texts.is_empty() {
            return false;
        }

        let text = texts.join("\n");
        tooltip.set_text(Some(&text));
        true
    });
}

fn configure_action_row_text(row: &impl IsA<adw::ActionRow>) {
    let row = row.upcast_ref::<adw::ActionRow>();
    row.set_title_lines(1);
    row.set_subtitle_lines(3);
    configure_widget_overflow_tooltip(row.upcast_ref());
}

fn format_now_playing_location(track_path: &Path) -> String {
    let directory = track_path.parent().unwrap_or(track_path);
    let directory_names = directory
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();

    if directory_names.is_empty() {
        return directory.display().to_string();
    }

    let first_visible = directory_names.len().saturating_sub(2);
    directory_names[first_visible..].join(" / ")
}

fn configure_now_playing_text(label: &gtk::Label) {
    configure_ellipsized_label(label);
}

fn configure_collection_card(card: &gtk::Box) {
    card.add_css_class("card");
    card.set_spacing(4);
    card.set_size_request(COLLECTION_CARD_WIDTH, COLLECTION_CARD_HEIGHT);
    card.set_hexpand(true);
    card.set_vexpand(false);
    card.set_halign(gtk::Align::Fill);
    card.set_valign(gtk::Align::Center);
}

fn configure_collection_grid(grid: &gtk::GridView) {
    grid.add_css_class("collection-grid");
    grid.set_min_columns(3);
    grid.set_max_columns(COLLECTION_GRID_MAX_COLUMNS);
    grid.set_single_click_activate(true);
    grid.set_hexpand(true);
    grid.set_vexpand(true);
}

fn collection_grid_cell_width() -> i32 {
    COLLECTION_CARD_WIDTH + COLLECTION_CARD_SHADOW_PADDING[1] + COLLECTION_CARD_SHADOW_PADDING[3]
}

fn collection_grid_columns_for_available_width(available_width: i32) -> u32 {
    ((available_width - 2 * COLLECTION_VIEWPORT_CONTENT_INSET) / collection_grid_cell_width())
        .clamp(
            COLLECTION_GRID_MIN_COLUMNS as i32,
            COLLECTION_GRID_MAX_COLUMNS as i32,
        ) as u32
}

fn collection_grid_minimum_width_for_columns(columns: u32) -> i32 {
    columns as i32 * collection_grid_cell_width() + 2 * COLLECTION_VIEWPORT_CONTENT_INSET
}

#[cfg(test)]
fn collection_grid_layout_geometry(available_width: i32) -> (u32, i32) {
    (
        collection_grid_columns_for_available_width(available_width),
        available_width,
    )
}

#[cfg(test)]
fn collection_grid_card_width_for_available_width(available_width: i32) -> i32 {
    let columns = collection_grid_columns_for_available_width(available_width) as i32;
    let grid_width = available_width - 2 * COLLECTION_VIEWPORT_CONTENT_INSET;
    let horizontal_shadow_padding =
        COLLECTION_CARD_SHADOW_PADDING[1] + COLLECTION_CARD_SHADOW_PADDING[3];
    grid_width / columns - horizontal_shadow_padding
}

fn main_navigation_sidebar_width(window_width: i32) -> i32 {
    ((window_width as f64 * MAIN_NAV_SIDEBAR_WIDTH_FRACTION).round() as i32).clamp(
        MAIN_NAV_SIDEBAR_MIN_WIDTH.round() as i32,
        MAIN_NAV_SIDEBAR_MAX_WIDTH.round() as i32,
    )
}

fn collection_page_available_width(
    window_width: i32,
    sidebar_width: i32,
    sidebar_collapsed: bool,
) -> i32 {
    let content_width = if sidebar_collapsed {
        window_width
    } else {
        window_width - sidebar_width
    };
    content_width
        .min(PAGE_CONTENT_MAXIMUM_WIDTH)
        .saturating_sub(2 * PAGE_CONTENT_MARGIN)
}

fn update_collection_grid_layouts(available_width: i32, grid_views: &[gtk::GridView]) {
    let columns = collection_grid_columns_for_available_width(available_width);
    for grid in grid_views {
        grid.set_min_columns(COLLECTION_GRID_MIN_COLUMNS);
        grid.set_max_columns(columns);
    }
}

fn configure_collection_grid_resize_updates(
    window: &adw::ApplicationWindow,
    split: &adw::OverlaySplitView,
    library_stack: &gtk::Stack,
    content_stack: &gtk::Stack,
    grid_views: Vec<gtk::GridView>,
) {
    if grid_views.is_empty() {
        return;
    }
    let grid_views = Rc::new(grid_views);
    let split_for_realize = split.clone();
    let library_stack_for_realize = library_stack.clone();
    let content_stack_for_realize = content_stack.clone();
    window.connect_realize(move |window| {
        let Some(surface) = window.surface() else {
            return;
        };
        let window_weak = window.downgrade();
        let split_weak = split_for_realize.downgrade();
        let grid_views = Rc::clone(&grid_views);
        let schedule_update: Rc<dyn Fn()> = Rc::new(move || {
            let window = window_weak.clone();
            let split = split_weak.clone();
            let grid_views = Rc::clone(&grid_views);
            gtk::glib::idle_add_local_once(move || {
                let (Some(window), Some(split)) = (window.upgrade(), split.upgrade()) else {
                    return;
                };
                let window_width = window.width();
                if window_width <= 0 {
                    return;
                }
                let sidebar_collapsed = split.is_collapsed();
                let sidebar_width = if sidebar_collapsed {
                    0
                } else {
                    main_navigation_sidebar_width(window_width)
                };
                let available_width =
                    collection_page_available_width(window_width, sidebar_width, sidebar_collapsed);
                update_collection_grid_layouts(available_width, &grid_views);
            });
        });
        schedule_update();
        let schedule_for_width = Rc::clone(&schedule_update);
        surface.connect_width_notify(move |_| schedule_for_width());
        let schedule_for_collapse = Rc::clone(&schedule_update);
        split_for_realize.connect_collapsed_notify(move |_| schedule_for_collapse());
        let schedule_for_library_page = Rc::clone(&schedule_update);
        library_stack_for_realize
            .connect_visible_child_notify(move |_| schedule_for_library_page());
        let schedule_for_content_page = Rc::clone(&schedule_update);
        content_stack_for_realize
            .connect_visible_child_notify(move |_| schedule_for_content_page());
    });
}

fn configure_collection_viewport(viewport: &gtk::Box) {
    for class in COLLECTION_VIEWPORT_CSS_CLASSES {
        viewport.add_css_class(class);
    }
    viewport.set_hexpand(false);
    viewport.set_halign(COLLECTION_VIEWPORT_ALIGNMENT);
    viewport.set_vexpand(true);
}

fn collection_grid_css_text() -> String {
    let [top, right, bottom, left] = COLLECTION_CARD_SHADOW_PADDING;
    format!(
        ".collection-viewport-scroll, .collection-viewport-scroll listview.view, .collection-grid.view {{ background-color: transparent; }}\n\
         .collection-grid {{ border-spacing: {COLLECTION_GRID_SPACING}px; }}\n\
         .collection-grid > child {{ padding: {top}px {right}px {bottom}px {left}px; }}\n\
         .collection-grid > child:hover > .card {{ background-color: alpha(@theme_fg_color, 0.08); }}"
    )
}

fn configure_collection_card_artwork_slot(slot: &gtk::Overlay, artwork: &gtk::Picture) {
    slot.set_size_request(COLLECTION_CARD_ARTWORK_SIZE, COLLECTION_CARD_ARTWORK_SIZE);
    slot.add_overlay(artwork);
    slot.set_measure_overlay(artwork, false);
    slot.set_clip_overlay(artwork, true);
}

fn configure_collection_card_label(label: &gtk::Label) {
    label.set_hexpand(true);
    label.set_halign(gtk::Align::Fill);
    label.set_xalign(0.5);
    label.set_justify(gtk::Justification::Center);
    label.set_single_line_mode(true);
    label.set_wrap(false);
    label.set_width_chars(COLLECTION_CARD_LABEL_WIDTH_CHARS);
    label.set_max_width_chars(COLLECTION_CARD_LABEL_WIDTH_CHARS);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_margin_start(6);
    label.set_margin_end(6);
    configure_label_overflow_tooltip(label);
}

fn music_folder_summary(folders: &[PathBuf]) -> String {
    match folders.len() {
        0 => "No music folders added".to_owned(),
        1 => "1 folder added".to_owned(),
        count => format!("{count} folders added"),
    }
}

fn rebuild_music_folder_rows(
    container: &gtk::ListBox,
    folders: &[PathBuf],
    remove_callback: &RemoveMusicFolderSlot,
) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    if folders.is_empty() {
        let empty = gtk::Label::new(Some("Add a music folder from the Files context menu."));
        empty.set_xalign(0.0);
        configure_wrapped_label(&empty);
        empty.add_css_class("dimmed");
        empty.set_margin_top(8);
        empty.set_margin_bottom(8);
        container.append(&empty);
        return;
    }

    for folder in folders {
        let row = adw::ActionRow::new();
        configure_action_row_text(&row);
        let icon = gtk::Image::from_icon_name("folder-symbolic");
        icon.set_pixel_size(20);
        row.add_prefix(&icon);
        let title = folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| folder.display().to_string());
        row.set_title(&title);
        row.set_subtitle(&folder.display().to_string());
        row.set_subtitle_lines(1);

        let remove = gtk::Button::with_label("Remove");
        remove.add_css_class("flat");
        let callback = Rc::clone(remove_callback);
        let path = folder.clone();
        remove.connect_clicked(move |_| {
            let callback = callback.borrow().as_ref().cloned();
            if let Some(callback) = callback {
                callback(path.clone());
            }
        });
        row.add_suffix(&remove);
        container.append(&row);
    }
}

fn confirm_library_action<F>(
    window: &adw::ApplicationWindow,
    title: &str,
    description: &str,
    accept_label: &str,
    action: F,
) where
    F: FnOnce() + 'static,
{
    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_content_width(420);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.set_margin_top(24);
    body.set_margin_bottom(24);
    body.set_margin_start(24);
    body.set_margin_end(24);

    let message = gtk::Label::new(Some(description));
    configure_wrapped_label(&message);
    message.set_xalign(0.0);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let accept = gtk::Button::with_label(accept_label);
    accept.add_css_class("destructive-action");
    actions.append(&cancel);
    actions.append(&accept);

    body.append(&message);
    body.append(&actions);
    dialog.set_child(Some(&body));

    let cancel_dialog = dialog.clone();
    cancel.connect_clicked(move |_| {
        cancel_dialog.close();
    });

    let accept_dialog = dialog.clone();
    let action = Rc::new(RefCell::new(Some(action)));
    let accept_action = Rc::clone(&action);
    accept.connect_clicked(move |_| {
        accept_dialog.close();
        let action = accept_action.borrow_mut().take();
        if let Some(action) = action {
            action();
        }
    });

    dialog.present(Some(window));
}

fn audio_output_device_machine_name(device_id: &str) -> String {
    device_id
        .strip_prefix("sink:")
        .unwrap_or(device_id)
        .to_owned()
}

fn build_audio_output_device_model(
    devices: &[crate::audio::AudioOutputDevice],
    selected_device: Option<&str>,
) -> (gtk::StringList, Vec<Option<String>>, u32, Vec<String>) {
    let mut labels = vec!["System Default (Auto)".to_owned()];
    let mut subtitles = vec!["Follows the system default output".to_owned()];
    let mut values = vec![None];
    let selected_id = selected_device.map(|selected| {
        if selected.starts_with("hw:") {
            return devices
                .iter()
                .find(|device| device.alsa_device.as_deref() == Some(selected))
                .map(|device| device.id.clone())
                .unwrap_or_else(|| selected.to_owned());
        }
        if let Some(name) = selected.strip_prefix("sink:") {
            return format!("sink:{name}");
        }
        format!("sink:{selected}")
    });

    for device in devices {
        labels.push(device.label.clone());
        subtitles.push(audio_output_device_machine_name(&device.id));
        values.push(Some(device.id.clone()));
    }

    let mut selected = selected_id
        .as_deref()
        .and_then(|id| values.iter().position(|value| value.as_deref() == Some(id)))
        .unwrap_or(0);

    if let Some(selected_id) = selected_id
        && selected == 0
    {
        let label = if selected_id.starts_with("hw:") {
            "Saved direct ALSA device".to_owned()
        } else {
            "Saved output is not currently available".to_owned()
        };
        subtitles.push(audio_output_device_machine_name(&selected_id));
        labels.push(label);
        values.push(Some(selected_id));
        selected = values.len() - 1;
    }

    let label_refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    (
        gtk::StringList::new(&label_refs),
        values,
        selected as u32,
        subtitles,
    )
}

fn audio_backend_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };

        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_halign(gtk::Align::Start);
        label.set_hexpand(true);
        list_item.set_child(Some(&label));
    });

    factory.connect_bind(|_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(item) = list_item.item() else {
            return;
        };
        let Some(string_item) = item.downcast_ref::<gtk::StringObject>() else {
            return;
        };
        let Some(child) = list_item.child() else {
            return;
        };
        let Some(label) = child.downcast_ref::<gtk::Label>() else {
            return;
        };

        label.set_text(string_item.string().as_str());
    });

    factory
}

fn audio_output_device_factory(subtitles: Vec<String>) -> gtk::SignalListItemFactory {
    let subtitles = Rc::new(subtitles);
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };

        let row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_halign(gtk::Align::Start);
        title.set_hexpand(true);

        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_halign(gtk::Align::Start);
        subtitle.set_hexpand(true);
        subtitle.add_css_class("dimmed");
        subtitle.add_css_class("caption");

        row.append(&title);
        row.append(&subtitle);
        list_item.set_child(Some(&row));
    });

    factory.connect_bind(move |_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(item) = list_item.item() else {
            return;
        };
        let Some(string_item) = item.downcast_ref::<gtk::StringObject>() else {
            return;
        };
        let Some(child) = list_item.child() else {
            return;
        };
        let Some(row) = child.downcast_ref::<gtk::Box>() else {
            return;
        };
        let Some(title_widget) = row.first_child() else {
            return;
        };
        let Some(title) = title_widget.downcast_ref::<gtk::Label>() else {
            return;
        };
        let Some(subtitle_widget) = title.next_sibling() else {
            return;
        };
        let Some(subtitle) = subtitle_widget.downcast_ref::<gtk::Label>() else {
            return;
        };

        title.set_text(string_item.string().as_str());
        let subtitle_text = subtitles
            .get(list_item.position() as usize)
            .map(String::as_str)
            .unwrap_or_default();
        subtitle.set_text(subtitle_text);
        subtitle.set_visible(!subtitle_text.is_empty());
    });

    factory
}

fn populate_audio_output_selector(
    selector: &adw::ComboRow,
    devices: &[crate::audio::AudioOutputDevice],
    selected_device: Option<&str>,
    values: &Rc<RefCell<Vec<Option<String>>>>,
    syncing: &Cell<bool>,
) {
    let (model, options, selected, subtitles) =
        build_audio_output_device_model(devices, selected_device);
    let factory = audio_output_device_factory(subtitles);
    let expression = gtk::PropertyExpression::new(
        gtk::StringObject::static_type(),
        None::<&gtk::Expression>,
        "string",
    );
    syncing.set(true);
    *values.borrow_mut() = options;
    selector.set_expression(Some(&expression));
    selector.set_factory(Some(&factory));
    selector.set_model(Some(&model));
    selector.set_selected(selected);
    syncing.set(false);
}

fn start_audio_output_device_discovery<F>(
    discover: F,
) -> anyhow::Result<Receiver<std::result::Result<Vec<crate::audio::AudioOutputDevice>, String>>>
where
    F: FnOnce() -> Vec<crate::audio::AudioOutputDevice> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("neyva-audio-device-discovery".to_owned())
        .spawn(move || {
            let _ = sender.send(Ok(discover()));
        })
        .context("Could not start audio output device discovery")?;
    Ok(receiver)
}

fn refresh_audio_output_devices_async(
    selector: &adw::ComboRow,
    refresh_button: &gtk::Button,
    discovered_devices: &Rc<RefCell<Vec<crate::audio::AudioOutputDevice>>>,
    values: &Rc<RefCell<Vec<Option<String>>>>,
    syncing: &Rc<Cell<bool>>,
    config_state: &Rc<RefCell<AppConfig>>,
) {
    selector.set_sensitive(false);
    selector.set_subtitle("Checking available audio outputs…");
    refresh_button.set_sensitive(false);
    refresh_button.set_label("Scanning…");

    let receiver =
        match start_audio_output_device_discovery(crate::audio::available_audio_output_devices) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not start audio output device discovery");
                selector.set_subtitle(
                    "Could not check audio outputs. System Default remains available.",
                );
                selector.set_sensitive(true);
                refresh_button.set_sensitive(true);
                refresh_button.set_label("Refresh");
                return;
            }
        };

    let selector = selector.downgrade();
    let refresh_button = refresh_button.downgrade();
    let discovered_devices = Rc::clone(discovered_devices);
    let values = Rc::clone(values);
    let syncing = Rc::clone(syncing);
    let config_state = Rc::clone(config_state);

    receive_result(receiver, move |result| {
        let Some(selector) = selector.upgrade() else {
            return;
        };

        let (devices, subtitle) = match result {
            Ok(devices) => {
                *discovered_devices.borrow_mut() = devices.clone();
                let subtitle = if devices.is_empty() {
                    "No additional output devices found. System Default remains available."
                } else {
                    "Follow your desktop's default output or pin Neyva to a specific device."
                };
                (devices, subtitle)
            }
            Err(error) => {
                tracing::warn!(%error, "Audio output device discovery stopped unexpectedly");
                (
                    discovered_devices.borrow().clone(),
                    "Could not refresh output devices. Showing the last available list.",
                )
            }
        };

        let selected_device = config_state.borrow().audio.device.clone();
        populate_audio_output_selector(
            &selector,
            &devices,
            selected_device.as_deref(),
            &values,
            &syncing,
        );
        selector.set_subtitle(subtitle);
        selector.set_sensitive(true);

        if let Some(refresh_button) = refresh_button.upgrade() {
            refresh_button.set_label("Refresh");
            refresh_button.set_sensitive(true);
        }
    });
}

#[cfg(test)]
mod audio_output_device_discovery_tests {
    use super::start_audio_output_device_discovery;
    use crate::audio::AudioOutputDevice;
    use std::sync::mpsc::{self, TryRecvError};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn audio_output_device_discovery_runs_off_the_calling_thread() {
        let caller_thread = thread::current().id();
        let (started_sender, started_receiver) = mpsc::sync_channel(1);
        let (continue_sender, continue_receiver) = mpsc::sync_channel(1);
        let device = AudioOutputDevice {
            id: "sink:test".to_owned(),
            label: "Test output".to_owned(),
            alsa_device: None,
        };
        let expected_device = device.clone();

        let receiver = start_audio_output_device_discovery(move || {
            started_sender
                .send(thread::current().id())
                .expect("worker start should be observable");
            continue_receiver
                .recv()
                .expect("test should release the worker");
            vec![device]
        })
        .expect("audio discovery worker should start");

        let worker_thread = started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("audio discovery should start promptly");
        assert_ne!(worker_thread, caller_thread);
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));

        continue_sender
            .send(())
            .expect("test should release the worker");
        let result = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("audio discovery should finish")
            .expect("audio discovery worker should return a result");
        assert_eq!(result, vec![expected_device]);
    }
}

fn update_audio_preference(
    config_state: &Rc<RefCell<AppConfig>>,
    config_path: &Path,
    status_row: &adw::ActionRow,
    running_audio: &AudioOutputConfig,
    update: impl FnOnce(&mut AudioOutputConfig),
) -> bool {
    let mut config = config_state.borrow_mut();
    let previous_audio = config.audio.clone();
    update(&mut config.audio);

    if let Err(error) = config
        .audio
        .validate()
        .and_then(|()| config.save(config_path))
    {
        config.audio = previous_audio;
        status_row.set_subtitle("Could not save audio preferences. Check the application log.");
        tracing::warn!(%error, "Could not save audio preferences");
        return false;
    }

    if audio_restart_required(&config.audio, running_audio) {
        status_row.set_subtitle("Saved. Restart Neyva to apply these audio changes.");
    } else {
        status_row.set_subtitle("Saved. Audio settings are up to date.");
    }
    true
}

fn update_playback_volume(
    audio_engine: &AudioEngine,
    config_state: &Rc<RefCell<AppConfig>>,
    config_path: &Path,
    value: f32,
) -> anyhow::Result<()> {
    let previous = config_state.borrow().audio.volume;
    audio_engine.set_volume(value)?;

    let mut config = config_state.borrow_mut();
    config.audio.volume = value;
    if let Err(error) = config.save(config_path) {
        config.audio.volume = previous;
        drop(config);
        if let Err(restore_error) = audio_engine.set_volume(previous) {
            tracing::warn!(%restore_error, "Could not restore playback volume after a settings save failure");
        }
        return Err(error);
    }

    Ok(())
}

fn audio_restart_required(current: &AudioOutputConfig, running: &AudioOutputConfig) -> bool {
    current.backend != running.backend
        || current.device != running.device
        || current.native_pcm != running.native_pcm
        || current.mixer_control != running.mixer_control
}

fn prompt_audio_restart_if_needed(
    application: &gtk::glib::WeakRef<adw::Application>,
    window: &gtk::glib::WeakRef<adw::ApplicationWindow>,
    config_state: &Rc<RefCell<AppConfig>>,
    running_audio: &AudioOutputConfig,
) {
    let restart_required = {
        let config = config_state.borrow();
        audio_restart_required(&config.audio, running_audio)
    };

    if restart_required
        && let (Some(application), Some(window)) = (application.upgrade(), window.upgrade())
    {
        show_audio_restart_dialog(&application, &window);
    }
}

fn show_audio_restart_dialog(application: &adw::Application, window: &adw::ApplicationWindow) {
    let dialog = adw::AlertDialog::new(
        Some("Restart Neyva to apply audio changes?"),
        Some(
            "Your audio settings have been saved. Restart now to apply them, or choose Later to keep using the current audio configuration for this session.",
        ),
    );
    dialog.add_response("later", "Later");
    dialog.add_response("restart", "Restart Now");
    dialog.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("later"));
    dialog.set_close_response("later");

    let application = application.downgrade();
    let window_weak = window.downgrade();
    dialog.connect_response(None, move |_, response| {
        if response != "restart" {
            return;
        }
        let Some(application) = application.upgrade() else {
            return;
        };

        if let Err(error) = crate::app::restart(&application) {
            tracing::error!(%error, "Could not restart Neyva");
            if let Some(window) = window_weak.upgrade() {
                let error_dialog = adw::AlertDialog::new(
                    Some("Could not restart Neyva"),
                    Some(
                        "The current session is still running. Close and reopen Neyva manually to apply the saved audio changes.",
                    ),
                );
                error_dialog.add_response("ok", "OK");
                error_dialog.set_close_response("ok");
                error_dialog.present(Some(&window));
            }
        }
    });
    dialog.present(Some(window));
}

fn parse_lrc_timestamp(value: &str) -> Option<Duration> {
    let (minutes, seconds) = value.split_once(':')?;
    let minutes = minutes.parse::<u64>().ok()?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 {
        return None;
    }
    let milliseconds = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()?.saturating_mul(100),
        2 => fraction.parse::<u64>().ok()?.saturating_mul(10),
        _ => fraction.get(..3)?.parse::<u64>().ok()?,
    };
    Some(
        Duration::from_secs(minutes.saturating_mul(60).saturating_add(seconds))
            + Duration::from_millis(milliseconds),
    )
}

fn parse_lrc(contents: &str) -> Option<LyricsDocument> {
    let mut lines = Vec::new();
    for source_line in contents.lines() {
        let mut remaining = source_line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = remaining.strip_prefix('[') {
            let Some((tag, after_tag)) = after_open.split_once(']') else {
                break;
            };
            let Some(timestamp) = parse_lrc_timestamp(tag) else {
                break;
            };
            timestamps.push(timestamp);
            remaining = after_tag;
        }
        if timestamps.is_empty() {
            continue;
        }
        let text = remaining.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        for timestamp in timestamps {
            lines.push(LyricsLine {
                timestamp: Some(timestamp),
                end_timestamp: None,
                text: text.clone(),
            });
        }
    }
    if lines.is_empty() {
        return None;
    }
    lines.sort_by_key(|line| line.timestamp);
    Some(LyricsDocument { lines })
}

fn parse_plain_lyrics(contents: &str) -> Option<LyricsDocument> {
    let lines = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| LyricsLine {
            timestamp: None,
            end_timestamp: None,
            text: line.to_owned(),
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then_some(LyricsDocument { lines })
}

fn read_lyrics_candidate(candidate: &Path) -> Option<String> {
    let metadata = fs::metadata(candidate).ok()?;
    if !metadata.is_file() || metadata.len() > 1_048_576 {
        return None;
    }
    fs::read_to_string(candidate).ok()
}

fn lyrics_document_is_synchronized(document: &LyricsDocument) -> bool {
    document.lines.iter().any(|line| line.timestamp.is_some())
}

fn lyrics_line_is_active(
    timestamp: Option<Duration>,
    end_timestamp: Option<Duration>,
    position: Duration,
) -> bool {
    timestamp
        .is_some_and(|start| start <= position && end_timestamp.is_none_or(|end| position < end))
}

fn lyrics_active_line_index(
    lines: impl Iterator<Item = (Option<Duration>, Option<Duration>)>,
    position: Duration,
) -> Option<usize> {
    lines
        .enumerate()
        .filter_map(|(index, (start, end))| {
            lyrics_line_is_active(start, end, position).then_some(index)
        })
        .last()
}

fn lyrics_document_has_complete_timing(document: &LyricsDocument) -> bool {
    !document.lines.is_empty()
        && document.lines.iter().all(|line| {
            line.timestamp.is_some()
                && line
                    .end_timestamp
                    .is_some_and(|end| line.timestamp.is_some_and(|start| end > start))
        })
}

fn lyrics_documents_match_text(left: &LyricsDocument, right: &LyricsDocument) -> bool {
    !left.lines.is_empty()
        && left.lines.len() == right.lines.len()
        && left.lines.iter().zip(&right.lines).all(|(left, right)| {
            crate::library::lyrics::lyrics_text_matches(&left.text, &right.text)
        })
}

fn merge_lyrics_timing(text: &LyricsDocument, timing: &LyricsDocument) -> Option<LyricsDocument> {
    if !lyrics_documents_match_text(text, timing) {
        return None;
    }

    Some(LyricsDocument {
        lines: text
            .lines
            .iter()
            .zip(&timing.lines)
            .map(|(text, timing)| LyricsLine {
                timestamp: timing.timestamp,
                end_timestamp: timing.end_timestamp,
                text: text.text.clone(),
            })
            .collect(),
    })
}

fn parse_fetched_lyrics(fetched: &crate::library::lyrics::FetchedLyrics) -> Option<LyricsDocument> {
    let text = if fetched.synchronized {
        parse_lrc(&fetched.text).or_else(|| parse_plain_lyrics(&fetched.text))
    } else {
        parse_plain_lyrics(&fetched.text)
    }?;

    match fetched.ttml.as_deref() {
        Some(ttml) => {
            let timing = parse_ttml_lyrics(ttml)?;
            merge_lyrics_timing(&text, &timing)
        }
        None => Some(text),
    }
}

fn lyrics_document_to_lrc(document: &LyricsDocument) -> Option<String> {
    let entries = document
        .lines
        .iter()
        .map(|line| {
            Some((
                u32::try_from(line.timestamp?.as_millis()).ok()?,
                line.text.clone(),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    crate::library::metadata_write::format_lrc_entries(&entries)
}

fn update_lyrics_timing_in_place(
    state: &Rc<RefCell<LyricsViewState>>,
    document: &LyricsDocument,
) -> bool {
    if document.lines.is_empty() {
        return false;
    }

    let mut view = state.borrow_mut();
    if view.rows.len() != document.lines.len()
        || !view.rows.iter().zip(&document.lines).all(|(row, line)| {
            let existing_text = row
                .label
                .text()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            existing_text == line.text.split_whitespace().collect::<Vec<_>>().join(" ")
        })
    {
        return false;
    }

    if let Some(previous) = view.active.and_then(|index| view.rows.get(index)) {
        previous.label.remove_css_class("lyrics-active-accent");
        previous.label.remove_css_class("title-3");
        previous.label.add_css_class("dimmed");
    }

    for (row, line) in view.rows.iter_mut().zip(&document.lines) {
        row.timestamp = line.timestamp;
        row.end_timestamp = line.end_timestamp;
        row.seek_position.set(line.timestamp);
        row.label.set_can_target(line.timestamp.is_some());
    }
    view.active = None;
    true
}

fn parse_ttml_lyrics(contents: &str) -> Option<LyricsDocument> {
    let lines = crate::library::lyrics::parse_ttml(contents)?;
    Some(LyricsDocument {
        lines: lines
            .into_iter()
            .map(|line| LyricsLine {
                timestamp: Some(line.start),
                end_timestamp: line.end,
                text: line.text,
            })
            .collect(),
    })
}

fn load_local_lyrics(path: &Path) -> (Option<LyricsDocument>, Option<LyricsDocument>) {
    let mut synchronized_candidates = vec![path.with_extension("lrc")];
    let mut plain_candidates = vec![path.with_extension("txt")];
    if let Some(directory) = path.parent() {
        synchronized_candidates.push(directory.join("lyrics.lrc"));
        plain_candidates.push(directory.join("lyrics.txt"));
    }

    for candidate in synchronized_candidates {
        let Some(contents) = read_lyrics_candidate(&candidate) else {
            continue;
        };
        if let Some(document) = parse_lrc(&contents) {
            return (Some(document), None);
        }
    }

    let mut plain_lyrics = None;
    for candidate in plain_candidates {
        let Some(contents) = read_lyrics_candidate(&candidate) else {
            continue;
        };
        if let Some(document) = parse_lrc(&contents).or_else(|| parse_plain_lyrics(&contents)) {
            if lyrics_document_is_synchronized(&document) {
                return (Some(document), plain_lyrics);
            }
            if plain_lyrics.is_none() {
                plain_lyrics = Some(document);
            }
        }
    }

    (None, plain_lyrics)
}

fn lower_source_analysis_thread_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::setpriority(libc::PRIO_PROCESS, 0, 10) != 0 {
            tracing::debug!(
                error = %std::io::Error::last_os_error(),
                "Could not lower source analysis worker priority"
            );
        }
    }
}

fn now_playing_title(path: &Path, metadata: Option<&ScannedTrack>) -> String {
    metadata
        .map(|track| track.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            path.file_stem()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Unknown track".to_owned())
}

fn load_cached_track_metadata(database_file: &Path, path: &Path) -> Option<ScannedTrack> {
    let database = match crate::database::Database::open_read_only(database_file) {
        Ok(database) => database,
        Err(error) => {
            tracing::debug!(
                database = %database_file.display(),
                %error,
                "Could not open the library database for playback metadata"
            );
            return None;
        }
    };

    match database.track_metadata_by_path(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::debug!(
                path = %path.display(),
                %error,
                "Could not read cached playback metadata"
            );
            None
        }
    }
}

fn send_now_playing_lyrics_preview(
    path: &Path,
    metadata: Option<&ScannedTrack>,
    lyrics: LyricsDocument,
    active_generation: &AtomicU64,
    generation: u64,
    sender: &std::sync::mpsc::Sender<(u64, PathBuf, NowPlayingInfo)>,
) -> bool {
    if active_generation.load(Ordering::Relaxed) != generation {
        return false;
    }

    let info = NowPlayingInfo {
        title: now_playing_title(path, metadata),
        artist: metadata.and_then(|track| track.artist.clone()),
        album: metadata.and_then(|track| track.album.clone()),
        metadata_only: true,
        audio_format: String::new(),
        source_quality: None,
        lyrics: Some(lyrics),
        identified_metadata: None,
        track_metadata: metadata.cloned(),
    };

    sender.send((generation, path.to_path_buf(), info)).is_ok()
}

fn load_now_playing_info(
    path: &Path,
    database_file: &Path,
    auto_save_metadata: bool,
    active_generation: &AtomicU64,
    generation: u64,
    sender: &std::sync::mpsc::Sender<(u64, PathBuf, NowPlayingInfo)>,
) {
    let mut metadata = load_cached_track_metadata(database_file, path)
        .or_else(|| crate::library::metadata::extract(path).ok());
    let initial_info = NowPlayingInfo {
        title: now_playing_title(path, metadata.as_ref()),
        artist: metadata.as_ref().and_then(|track| track.artist.clone()),
        album: metadata.as_ref().and_then(|track| track.album.clone()),
        metadata_only: true,
        audio_format: String::new(),
        source_quality: None,
        lyrics: None,
        identified_metadata: None,
        track_metadata: metadata.clone(),
    };
    if active_generation.load(Ordering::Relaxed) != generation
        || sender
            .send((generation, path.to_path_buf(), initial_info))
            .is_err()
    {
        return;
    }

    if active_generation.load(Ordering::Relaxed) != generation {
        return;
    }

    let mut identified_metadata = None;
    let mut metadata_changed_on_disk = false;
    if let Some(track) = metadata.as_mut()
        && crate::library::identification::enrich_missing_metadata(path, track)
    {
        if auto_save_metadata {
            match crate::library::metadata_write::save_identified_tags(path, track) {
                Ok(true) => {
                    metadata_changed_on_disk = true;
                    if let Ok(updated) = crate::library::metadata::extract(path) {
                        *track = updated;
                        metadata_changed_on_disk = false;
                    }
                }
                Ok(false) => {}
                Err(error) => tracing::debug!(
                    path = %path.display(),
                    %error,
                    "Could not save identified tags to audio metadata"
                ),
            }
        }
        if auto_save_metadata {
            identified_metadata = Some(track.clone());
        }
    }

    if active_generation.load(Ordering::Relaxed) != generation {
        return;
    }

    let (local_synchronized, local_plain) = load_local_lyrics(path);
    let embedded_lyrics = crate::library::metadata_write::read_embedded_lyrics(path)
        .and_then(|lyrics| parse_lrc(&lyrics).or_else(|| parse_plain_lyrics(&lyrics)));
    let embedded_synchronized = embedded_lyrics
        .clone()
        .filter(lyrics_document_is_synchronized);
    let embedded_plain = embedded_lyrics.filter(|lyrics| !lyrics_document_is_synchronized(lyrics));
    let existing_lyrics = local_synchronized
        .as_ref()
        .or(local_plain.as_ref())
        .or(embedded_synchronized.as_ref())
        .or(embedded_plain.as_ref());
    let embedded_ttml = crate::library::metadata_write::read_embedded_ttml(path)
        .and_then(|ttml| parse_ttml_lyrics(&ttml))
        .and_then(|rich| match existing_lyrics {
            Some(existing) => merge_lyrics_timing(existing, &rich),
            None => Some(rich),
        });
    let has_local_plain = local_plain.is_some();
    let synchronized_lyrics = embedded_ttml.or(local_synchronized).or_else(|| {
        (!has_local_plain)
            .then_some(embedded_synchronized)
            .flatten()
    });
    let plain_fallback = local_plain.or(embedded_plain);
    let preview_lyrics = synchronized_lyrics
        .clone()
        .or_else(|| plain_fallback.clone());

    if let Some(lyrics) = preview_lyrics
        && !send_now_playing_lyrics_preview(
            path,
            metadata.as_ref(),
            lyrics,
            active_generation,
            generation,
            sender,
        )
    {
        return;
    }

    let lyrics = if let Some(existing) = synchronized_lyrics {
        if lyrics_document_has_complete_timing(&existing) {
            Some(existing)
        } else {
            if active_generation.load(Ordering::Relaxed) != generation {
                return;
            }
            let enriched = metadata.as_ref().and_then(|track| {
                let artist = track.artist.as_deref()?;
                crate::library::lyrics::fetch_amll_lyrics(
                    track.title.trim(),
                    artist,
                    track.album.as_deref(),
                    track.duration_ms,
                )
            });
            if active_generation.load(Ordering::Relaxed) != generation {
                return;
            }
            match enriched.and_then(|fetched| {
                let timing = fetched.ttml.as_deref().and_then(parse_ttml_lyrics)?;
                let document = merge_lyrics_timing(&existing, &timing)?;
                Some((fetched, document))
            }) {
                Some((fetched, document)) => {
                    if auto_save_metadata
                        && let (Some(ttml), Some(lyrics)) =
                            (fetched.ttml.as_deref(), lyrics_document_to_lrc(&document))
                    {
                        match crate::library::metadata_write::save_online_lyrics_with_ttml(
                            path, &lyrics, ttml,
                        ) {
                            Ok(changed) => metadata_changed_on_disk |= changed,
                            Err(error) => tracing::debug!(
                                path = %path.display(),
                                %error,
                                "Could not save enriched synchronized timing"
                            ),
                        }
                    }
                    Some(document)
                }
                None => Some(existing),
            }
        }
    } else {
        if active_generation.load(Ordering::Relaxed) != generation {
            return;
        }
        let fetched = metadata.as_ref().and_then(|track| {
            let artist = track.artist.as_deref()?;
            crate::library::lyrics::fetch_lyrics(
                track.title.trim(),
                artist,
                track.album.as_deref(),
                track.duration_ms,
                plain_fallback.is_some(),
                |primary| {
                    let preview = match (plain_fallback.as_ref(), parse_fetched_lyrics(primary)) {
                        (Some(existing), Some(candidate)) => {
                            merge_lyrics_timing(existing, &candidate)
                        }
                        (None, candidate) => candidate,
                        (Some(_), None) => None,
                    };
                    if let Some(preview) = preview {
                        let _ = send_now_playing_lyrics_preview(
                            path,
                            Some(track),
                            preview,
                            active_generation,
                            generation,
                            sender,
                        );
                    }
                },
            )
        });
        if active_generation.load(Ordering::Relaxed) != generation {
            return;
        }

        match fetched {
            Some(fetched) if fetched.synchronized => {
                let fetched_document =
                    match (plain_fallback.as_ref(), parse_fetched_lyrics(&fetched)) {
                        (Some(existing), Some(candidate)) => {
                            merge_lyrics_timing(existing, &candidate)
                        }
                        (None, candidate) => candidate,
                        (Some(_), None) => None,
                    };
                let matches_local = plain_fallback.is_none() || fetched_document.is_some();
                if !matches_local {
                    tracing::debug!(
                        path = %path.display(),
                        "Rejected online lyrics because their text did not match the local lyrics"
                    );
                    plain_fallback
                } else {
                    if auto_save_metadata
                        && let Some(lyrics) =
                            fetched_document.as_ref().and_then(lyrics_document_to_lrc)
                    {
                        let result = if let Some(ttml) = fetched.ttml.as_deref() {
                            crate::library::metadata_write::save_online_lyrics_with_ttml(
                                path, &lyrics, ttml,
                            )
                        } else {
                            crate::library::metadata_write::save_online_lyrics(path, &lyrics, true)
                        };
                        match result {
                            Ok(changed) => metadata_changed_on_disk |= changed,
                            Err(error) => tracing::debug!(
                                path = %path.display(),
                                %error,
                                "Could not save synchronized online lyrics to audio metadata"
                            ),
                        }
                    }
                    fetched_document.or(plain_fallback)
                }
            }
            Some(fetched) => {
                if auto_save_metadata && plain_fallback.is_none() {
                    match crate::library::metadata_write::save_online_lyrics(
                        path,
                        &fetched.text,
                        false,
                    ) {
                        Ok(changed) => metadata_changed_on_disk |= changed,
                        Err(error) => tracing::debug!(
                            path = %path.display(),
                            %error,
                            "Could not save plain online lyrics to audio metadata"
                        ),
                    }
                }
                plain_fallback.or_else(|| parse_plain_lyrics(&fetched.text))
            }
            None => plain_fallback,
        }
    };

    if metadata_changed_on_disk && let Ok(updated) = crate::library::metadata::extract(path) {
        metadata = Some(updated.clone());
        if identified_metadata.is_some() {
            identified_metadata = Some(updated);
        }
    }

    lower_source_analysis_thread_priority();
    let source_quality = match crate::audio::analyze_source_quality_cancellable(path, || {
        active_generation.load(Ordering::Relaxed) != generation
    }) {
        Ok(Some(report)) => Some(report),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                track = %path.display(),
                %error,
                "Could not analyse audio source quality"
            );
            None
        }
    };
    tracing::info!(
        track = %path.display(),
        container = path.extension().and_then(|extension| extension.to_str()).unwrap_or("unknown"),
        codec = metadata.as_ref().and_then(|track| track.codec.as_deref()).unwrap_or("unknown"),
        metadata_sample_rate_hz = ?metadata.as_ref().and_then(|track| track.sample_rate),
        metadata_bit_depth = ?metadata.as_ref().and_then(|track| track.bit_depth),
        metadata_channels = ?metadata.as_ref().and_then(|track| track.channels),
        file_size_bytes = metadata.as_ref().map(|track| track.file_size_bytes).unwrap_or_default(),
        source_is_lossless_codec = ?source_quality.as_ref().map(|report| report.source_is_lossless_codec),
        signal_verdict = source_quality.as_ref().map(|report| report.quality_label()).unwrap_or("unavailable"),
        estimated_bitrate_kbps = ?source_quality.as_ref().and_then(|report| report.estimated_bitrate_kbps),
        "Source quality metadata"
    );
    let audio_format = source_quality_capsule_label(source_quality.as_ref());
    let info = NowPlayingInfo {
        title: now_playing_title(path, metadata.as_ref()),
        artist: metadata.as_ref().and_then(|track| track.artist.clone()),
        album: metadata.as_ref().and_then(|track| track.album.clone()),
        metadata_only: false,
        audio_format,
        source_quality,
        lyrics,
        identified_metadata,
        track_metadata: metadata,
    };
    if active_generation.load(Ordering::Relaxed) == generation {
        let _ = sender.send((generation, path.to_path_buf(), info));
    }
}

fn reset_lyrics_scroll(scroll: &gtk::ScrolledWindow) {
    let adjustment = scroll.vadjustment();
    adjustment.set_value(adjustment.lower());
    let scroll = scroll.downgrade();
    gtk::glib::idle_add_local_once(move || {
        if let Some(scroll) = scroll.upgrade() {
            let adjustment = scroll.vadjustment();
            adjustment.set_value(adjustment.lower());
        }
    });
}

fn play_synchronized_lyrics_line(engine: &AudioEngine, expected_track: &Path, position: Duration) {
    let Ok(snapshot) = engine.snapshot() else {
        return;
    };
    if snapshot.current_track.as_deref() != Some(expected_track) {
        return;
    }

    let result = match snapshot.status {
        PlaybackStatus::Playing => engine.seek(position),
        PlaybackStatus::Paused => engine.seek(position).and_then(|()| engine.play()),
        PlaybackStatus::Stopped | PlaybackStatus::Finished | PlaybackStatus::Failed => {
            engine.play().and_then(|()| engine.seek(position))
        }
    };
    if let Err(error) = result {
        tracing::warn!(
            %error,
            path = %expected_track.display(),
            target_ms = position.as_millis() as u64,
            "Could not play synchronized lyrics line"
        );
    }
}

struct LyricsWidgets<'a> {
    list: &'a gtk::ListBox,
    scroll: &'a gtk::ScrolledWindow,
    content: &'a gtk::Stack,
    status: &'a gtk::Label,
}

fn populate_lyrics(
    widgets: LyricsWidgets<'_>,
    state: &Rc<RefCell<LyricsViewState>>,
    engine: &Rc<AudioEngine>,
    track: Option<PathBuf>,
    document: Option<LyricsDocument>,
) {
    let LyricsWidgets {
        list,
        scroll,
        content,
        status,
    } = widgets;

    let Some(document) = document.filter(|document| !document.lines.is_empty()) else {
        reset_lyrics_scroll(scroll);
        clear_list_box(list);
        let mut view = state.borrow_mut();
        view.rows.clear();
        view.active = None;
        view.scroll_pending = false;
        status.set_text("No lyrics found");
        content.set_visible_child_name("empty");
        return;
    };

    let synchronized = document.lines.iter().any(|line| line.timestamp.is_some());
    if update_lyrics_timing_in_place(state, &document) {
        status.set_text(if synchronized {
            "Synchronized lyrics"
        } else {
            "Plain lyrics"
        });
        content.set_visible_child_name("lyrics");
        return;
    }

    reset_lyrics_scroll(scroll);
    clear_list_box(list);
    let mut view = state.borrow_mut();
    view.rows.clear();
    view.active = None;
    view.scroll_pending = false;

    for line in document.lines {
        let label = gtk::Label::new(Some(&line.text));
        label.set_xalign(0.5);
        label.set_justify(gtk::Justification::Center);
        configure_wrapped_label(&label);
        label.set_margin_top(7);
        label.set_margin_bottom(7);
        label.set_margin_start(12);
        label.set_margin_end(12);
        label.add_css_class("dimmed");
        let seek_position = Rc::new(Cell::new(line.timestamp));
        if let Some(track) = track.as_deref() {
            label.set_can_target(line.timestamp.is_some());
            let engine = Rc::clone(engine);
            let track = track.to_path_buf();
            let seek_position = Rc::clone(&seek_position);
            let click_label = label.clone();
            let click = gtk::GestureClick::new();
            click.set_button(1);
            click.connect_released(move |_, _, x, y| {
                if label_contains_text(&click_label, x, y)
                    && let Some(position) = seek_position.get()
                {
                    play_synchronized_lyrics_line(&engine, &track, position);
                }
            });
            label.add_controller(click);
        } else {
            label.set_can_target(false);
        }
        let row = gtk::ListBoxRow::new();
        row.set_selectable(false);
        row.set_activatable(false);
        row.set_child(Some(&label));
        list.append(&row);
        view.rows.push(LyricsRow {
            timestamp: line.timestamp,
            end_timestamp: line.end_timestamp,
            seek_position,
            row,
            label,
        });
    }
    status.set_text(if synchronized {
        "Synchronized lyrics"
    } else {
        "Plain lyrics"
    });
    content.set_visible_child_name("lyrics");
    reset_lyrics_scroll(scroll);
}

fn scroll_lyrics_row_to_active_position(
    list: &gtk::ListBox,
    scroll: &gtk::ScrolledWindow,
    row: &gtk::ListBoxRow,
) -> bool {
    if !scroll.is_mapped() || !row.is_mapped() {
        return false;
    }
    let Some(bounds) = row.compute_bounds(list) else {
        return false;
    };
    if bounds.height() <= 0.0 {
        return false;
    }
    let adjustment = scroll.vadjustment();
    let maximum = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
    let target =
        (f64::from(bounds.y()) - adjustment.page_size() * 0.38).clamp(adjustment.lower(), maximum);
    adjustment.set_value(target);
    true
}

fn update_lyrics_highlight(
    list: &gtk::ListBox,
    scroll: &gtk::ScrolledWindow,
    state: &Rc<RefCell<LyricsViewState>>,
    position: Duration,
) {
    let mut view = state.borrow_mut();
    let active = lyrics_active_line_index(
        view.rows
            .iter()
            .map(|line| (line.timestamp, line.end_timestamp)),
        position,
    );
    let active_changed = view.active != active;

    if active_changed {
        if let Some(previous) = view.active.and_then(|index| view.rows.get(index)) {
            previous.label.remove_css_class("lyrics-active-accent");
            previous.label.remove_css_class("title-3");
            previous.label.add_css_class("dimmed");
        }

        if let Some(current) = active.and_then(|index| view.rows.get(index)) {
            current.label.remove_css_class("dimmed");
            current.label.add_css_class("lyrics-active-accent");
            current.label.add_css_class("title-3");
        }
    }

    let active_row = active.and_then(|index| view.rows.get(index).map(|line| line.row.clone()));
    let scroll_ready = scroll.is_mapped() && active_row.as_ref().is_some_and(|row| row.is_mapped());
    let should_scroll =
        lyrics_scroll_should_retry(active_changed, view.scroll_pending, scroll_ready);
    if let Some(row) = active_row {
        if should_scroll {
            view.scroll_pending = !scroll_lyrics_row_to_active_position(list, scroll, &row);
        }
    } else {
        view.scroll_pending = false;
    }
    view.active = active;
}

fn now_playing_link_markup(text: &str, uri: &str) -> String {
    format!(
        "<a href=\"{}\" class=\"now-playing-link\">{}</a>",
        gtk::glib::markup_escape_text(uri),
        gtk::glib::markup_escape_text(text)
    )
}

fn now_playing_link_target_matches(uri: &str, entity: &str, id: i64) -> bool {
    let Some(uri) = uri.strip_prefix("neyva://") else {
        return false;
    };
    let Some((uri_entity, uri_id)) = uri.split_once('/') else {
        return false;
    };
    uri_entity == entity && uri_id.parse::<i64>().ok() == Some(id)
}

fn set_now_playing_link_markup(label: &gtk::Label, uri: &str) {
    let text = label.text();
    label.set_markup(&now_playing_link_markup(text.as_str(), uri));
}

fn set_now_playing_link_enabled(label: &gtk::Label, enabled: bool) {
    label.set_can_target(enabled);
    label.set_focusable(enabled);
    if enabled {
        label.set_cursor_from_name(Some("default"));
        label.add_css_class("now-playing-link-enabled");
    } else {
        label.remove_css_class("now-playing-link-enabled");
        label.remove_css_class("now-playing-link-hover");
        label.set_cursor_from_name(None);
    }
}

thread_local! {
    static ACCENT_STYLE_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
    static ACCENT_GRAPHIC_COLOR_OVERRIDE: Cell<Option<(f32, f32, f32)>> = const { Cell::new(None) };
    static ACCENT_COLOR_PREFERENCE: Cell<AccentColorPreference> =
        const { Cell::new(AccentColorPreference::System) };
    static ACCENT_DARK_NOTIFY_CONNECTED: Cell<bool> = const { Cell::new(false) };
    static NOW_PLAYING_THEME_STYLE_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
    static NOW_PLAYING_THEME_DARK_NOTIFY_CONNECTED: Cell<bool> = const { Cell::new(false) };
}

fn apply_color_scheme(scheme: ColorScheme) {
    let color_scheme = match scheme {
        ColorScheme::System => adw::ColorScheme::Default,
        ColorScheme::Light => adw::ColorScheme::ForceLight,
        ColorScheme::Dark => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(color_scheme);
}

fn accent_color_data(preference: AccentColorPreference) -> Option<(&'static str, (f32, f32, f32))> {
    match preference {
        AccentColorPreference::System => None,
        AccentColorPreference::Blue => Some(("blue", (53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0))),
        AccentColorPreference::Teal => Some(("teal", (33.0 / 255.0, 144.0 / 255.0, 164.0 / 255.0))),
        AccentColorPreference::Green => {
            Some(("green", (58.0 / 255.0, 148.0 / 255.0, 74.0 / 255.0)))
        }
        AccentColorPreference::Yellow => Some(("yellow", (200.0 / 255.0, 136.0 / 255.0, 0.0))),
        AccentColorPreference::Orange => Some(("orange", (237.0 / 255.0, 91.0 / 255.0, 0.0))),
        AccentColorPreference::Red => Some(("red", (230.0 / 255.0, 45.0 / 255.0, 66.0 / 255.0))),
        AccentColorPreference::Pink => Some(("pink", (213.0 / 255.0, 97.0 / 255.0, 153.0 / 255.0))),
        AccentColorPreference::Purple => {
            Some(("purple", (145.0 / 255.0, 65.0 / 255.0, 172.0 / 255.0)))
        }
        AccentColorPreference::Slate => {
            Some(("slate", (111.0 / 255.0, 131.0 / 255.0, 150.0 / 255.0)))
        }
    }
}

fn accent_color_css_value(components: (f32, f32, f32)) -> String {
    let (red, green, blue) = components;
    format!("rgb({}, {}, {})", red * 255.0, green * 255.0, blue * 255.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AccentPalette {
    background: (f32, f32, f32),
    foreground: (f32, f32, f32),
    standalone: (f32, f32, f32),
}

fn srgb_to_linear(value: f32) -> f32 {
    if value >= 0.04045 {
        ((f64::from(value) + 0.055) / 1.055).powf(2.4) as f32
    } else {
        value / 12.92
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value > 0.0031308 {
        (1.055 * f64::from(value).powf(1.0 / 2.4) - 0.055) as f32
    } else {
        value * 12.92
    }
}

fn color_contrast_ratio(foreground: (f32, f32, f32), background: (f32, f32, f32)) -> f32 {
    let luminance = |(red, green, blue): (f32, f32, f32)| {
        0.2126 * srgb_to_linear(red)
            + 0.7152 * srgb_to_linear(green)
            + 0.0722 * srgb_to_linear(blue)
    };
    let foreground = luminance(foreground);
    let background = luminance(background);
    let (lighter, darker) = if foreground >= background {
        (foreground, background)
    } else {
        (background, foreground)
    };
    (lighter + 0.05) / (darker + 0.05)
}

fn clamp_rgb(components: (f32, f32, f32)) -> (f32, f32, f32) {
    (
        components.0.clamp(0.0, 1.0),
        components.1.clamp(0.0, 1.0),
        components.2.clamp(0.0, 1.0),
    )
}

fn rgb_to_oklab(components: (f32, f32, f32)) -> (f32, f32, f32) {
    let red = srgb_to_linear(components.0);
    let green = srgb_to_linear(components.1);
    let blue = srgb_to_linear(components.2);

    let l = 0.412_221_46 * red + 0.536_332_55 * green + 0.051_445_995 * blue;
    let m = 0.211_903_5 * red + 0.680_699_5 * green + 0.107_396_96 * blue;
    let s = 0.088_302_46 * red + 0.281_718_85 * green + 0.629_978_7 * blue;
    let l = l.cbrt();
    let m = m.cbrt();
    let s = s.cbrt();

    (
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    )
}

fn oklab_to_rgb(lightness: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let l = lightness + 0.396_337_78 * a + 0.215_803_76 * b;
    let m = lightness - 0.105_561_346 * a - 0.063_854_17 * b;
    let s = lightness - 0.089_484_18 * a - 1.291_485_5 * b;
    let l = l.powf(3.0);
    let m = m.powf(3.0);
    let s = s.powf(3.0);

    let red = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s;
    let green = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s;
    let blue = -0.0041960863 * l - 0.703_418_6 * m + 1.707_614_7 * s;

    (
        linear_to_srgb(red),
        linear_to_srgb(green),
        linear_to_srgb(blue),
    )
}

fn accent_palette(background: (f32, f32, f32), is_dark: bool) -> AccentPalette {
    let white = (1.0, 1.0, 1.0);
    let black = (0.0, 0.0, 0.0);
    let foreground = if color_contrast_ratio(white, background) >= 3.0 {
        white
    } else {
        black
    };
    let (lightness, a, b) = rgb_to_oklab(background);
    let standalone_lightness = if is_dark {
        lightness.max(0.85)
    } else {
        lightness.min(0.5)
    };
    let standalone = clamp_rgb(oklab_to_rgb(standalone_lightness, a, b));

    AccentPalette {
        background,
        foreground,
        standalone,
    }
}

fn accent_theme_css(background: &str, foreground: &str, standalone: &str) -> String {
    format!(
        ".accent, .now-playing-link-hover, link, link:link, link:visited {{ color: {standalone}; }}\n\
         .suggested-action, button.suggested-action {{ background-color: {background}; border-color: {background}; color: {foreground}; }}\n\
         .suggested-action label, .suggested-action image {{ color: {foreground}; }}\n\
         label.now-playing-link-enabled:focus-visible link.now-playing-link {{ background-color: alpha({background}, 0.16); border-radius: 2px; }}\n\
         label.now-playing-artist-link link.now-playing-link, label.now-playing-album-link link.now-playing-link {{ text-decoration-line: none; }}\n\
         check:checked, radio:checked, switch:checked, button.toggle:checked, \
         scale > trough > highlight, \
         progressbar:not(.osd) > trough > progress, \
         levelbar > trough > block.high:not(.full), \
         levelbar > trough > block:not(.empty):not(.low):not(.full) \
         {{ background-color: {background}; color: {foreground}; }}\n\
         textview text selection, entry text selection \
         {{ background-color: {background}; color: {foreground}; }}\n\
         button:focus, checkbutton:focus, radiobutton:focus, switch:focus, \
         entry:focus, textview:focus, spinbutton:focus, dropdown:focus, \
         combobox:focus, scale:focus \
         {{ outline-color: {standalone}; }}\n\
         listview > row:selected, list:not(.navigation-sidebar) > row:selected, gridview > child:selected \
         {{ background-color: alpha({background}, 0.25); }}\n\
         listview > row:selected:hover, list:not(.navigation-sidebar) > row:selected:hover, gridview > child:selected:hover \
         {{ background-color: alpha({background}, 0.32); }}\n\
         listview > row:selected:active, list:not(.navigation-sidebar) > row:selected:active, gridview > child:selected:active \
         {{ background-color: alpha({background}, 0.39); }}\n\
         .track-equalizer-bar {{ background-color: {standalone}; }}\n\
         .now-playing-lyrics-panel label.lyrics-active-accent {{ color: {standalone}; }}\n\
         button.accent-swatch:checked {{ outline-color: {standalone}; }}\n\
         button.playback-primary-control image {{ color: #ffffff; }}\n\
         .playback-active-track, .files-browser-list > row:not(:selected) > \
         .files-browser-row.playback-active-track {{ background-color: alpha({background}, 0.10); }}\n\
         listview > row:selected > .track-row.playback-active-track {{ background-color: transparent; }}"
    )
}

fn accent_widget_css() -> String {
    r#"
.now-playing-link-hover, .now-playing-lyrics-panel label.lyrics-active-accent {
    color: var(--accent-color);
}
label.now-playing-link-hover link.now-playing-link {
    color: var(--accent-color);
}
label.now-playing-link-enabled:focus-visible link.now-playing-link {
    color: var(--accent-color);
    background-color: color-mix(in srgb, var(--accent-bg-color) 16%, transparent);
    border-radius: 2px;
}
label.now-playing-artist-link link.now-playing-link,
label.now-playing-album-link link.now-playing-link {
    text-decoration-line: none;
}
textview text selection, entry text selection {
    background-color: var(--accent-bg-color);
    color: var(--accent-fg-color);
}
button.accent-swatch:checked {
    outline-color: var(--accent-color);
}
.track-equalizer-bar {
    background-color: var(--accent-color);
}
button.playback-primary-control image {
    color: #ffffff;
}
.playback-active-track, .files-browser-list > row:not(:selected) >
.files-browser-row.playback-active-track {
    background-color: color-mix(in srgb, var(--accent-bg-color) 10%, transparent);
}
listview > row:selected > .track-row.playback-active-track {
    background-color: transparent;
}
"#
    .to_string()
}

fn accent_css_uses_custom_properties() -> bool {
    gtk::check_version(4, 16, 0).is_none()
        && (adw::major_version() > 1 || (adw::major_version() == 1 && adw::minor_version() >= 6))
}

fn system_accent_preference_css_for_custom_properties(use_custom_properties: bool) -> String {
    if use_custom_properties {
        accent_widget_css()
    } else {
        accent_theme_css("@accent_bg_color", "#ffffff", "@accent_color")
    }
}

fn accent_preference_css_for_custom_properties(
    palette: AccentPalette,
    use_custom_properties: bool,
) -> String {
    if use_custom_properties {
        let background = accent_color_css_value(palette.background);
        let foreground = accent_color_css_value(palette.foreground);
        format!(
            ":root {{ --accent-bg-color: {background}; --accent-fg-color: {foreground}; }}\n{}",
            accent_widget_css()
        )
    } else {
        let background = accent_color_css_value(palette.background);
        let foreground = accent_color_css_value(palette.foreground);
        let standalone = accent_color_css_value(palette.standalone);
        accent_theme_css(&background, &foreground, &standalone)
    }
}

fn system_accent_preference_css() -> String {
    system_accent_preference_css_for_custom_properties(accent_css_uses_custom_properties())
}

fn accent_preference_css(palette: AccentPalette) -> String {
    accent_preference_css_for_custom_properties(palette, accent_css_uses_custom_properties())
}

fn accent_swatch_css() -> &'static str {
    r#"
button.accent-swatch {
    min-width: 30px;
    min-height: 30px;
    padding: 0;
    border-radius: 50%;
}
button.accent-swatch-system {
    background: @accent_bg_color;
}
button.accent-swatch-blue { background: #3584e4; }
button.accent-swatch-teal { background: #2190a4; }
button.accent-swatch-green { background: #3a944a; }
button.accent-swatch-yellow { background: #c88800; }
button.accent-swatch-orange { background: #ed5b00; }
button.accent-swatch-red { background: #e62d42; }
button.accent-swatch-pink { background: #d56199; }
button.accent-swatch-purple { background: #9141ac; }
button.accent-swatch-slate { background: #6f8396; }
button.accent-swatch:checked {
    outline: 2px solid @accent_color;
    outline-offset: 2px;
}
"#
}

fn system_accent_color_rgba() -> gtk::gdk::RGBA {
    let style_manager = adw::StyleManager::default();
    if style_manager.find_property("accent-color-rgba").is_some() {
        return style_manager.property::<gtk::gdk::RGBA>("accent-color-rgba");
    }

    gtk::gdk::RGBA::new(53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0, 1.0)
}

fn source_quality_capsule_theme_css(is_dark: bool) -> &'static str {
    if is_dark {
        r#"
.feedback-pill-source-success { color: #8bd99a; }
.feedback-pill-source-standard { color: #80bfff; }
.feedback-pill-source-caution { color: #f5d76e; }
.feedback-pill-source-warning { color: #ffad70; }
"#
    } else {
        r#"
.feedback-pill-source-success { color: #267a3e; }
.feedback-pill-source-standard { color: #1769aa; }
.feedback-pill-source-caution { color: #805c00; }
.feedback-pill-source-warning { color: #ad4b10; }
"#
    }
}

fn now_playing_theme_css(is_dark: bool) -> String {
    let (shade_color, glass_background) = if is_dark {
        ("rgba(12, 15, 21, 0.20)", "rgba(48, 52, 60, 0.34)")
    } else {
        ("rgba(255, 255, 255, 0.10)", "rgba(255, 255, 255, 0.34)")
    };

    let mut css = format!(
        r#"
.now-playing-background {{
    filter: blur(5px);
    opacity: 0.32;
}}
.now-playing-background-shade {{
    background-color: {shade_color};
}}
.now-playing-glass-card {{
    background-color: {glass_background};
}}
"#
    );
    css.push_str(source_quality_capsule_theme_css(is_dark));
    css
}

fn apply_now_playing_theme_styles() {
    let style_manager = adw::StyleManager::default();
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };

    let provider = NOW_PLAYING_THEME_STYLE_PROVIDER.with(|stored| {
        let mut stored = stored.borrow_mut();
        if let Some(provider) = stored.as_ref() {
            provider.clone()
        } else {
            let provider = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            *stored = Some(provider.clone());
            provider
        }
    });
    provider.load_from_string(&now_playing_theme_css(style_manager.is_dark()));

    let connect_dark_notify =
        NOW_PLAYING_THEME_DARK_NOTIFY_CONNECTED.with(|stored| !stored.replace(true));
    if connect_dark_notify {
        style_manager.connect_dark_notify(|style_manager| {
            NOW_PLAYING_THEME_STYLE_PROVIDER.with(|stored| {
                if let Some(provider) = stored.borrow().as_ref() {
                    provider.load_from_string(&now_playing_theme_css(style_manager.is_dark()));
                }
            });
        });
    }
}

fn apply_accent_color(preference: AccentColorPreference) {
    ACCENT_COLOR_PREFERENCE.with(|stored| stored.set(preference));

    let style_manager = adw::StyleManager::default();
    let connect_dark_notify = ACCENT_DARK_NOTIFY_CONNECTED.with(|stored| !stored.replace(true));
    if connect_dark_notify {
        style_manager.connect_dark_notify(|_| {
            let preference = ACCENT_COLOR_PREFERENCE.with(Cell::get);
            apply_accent_color(preference);
        });
    }

    let display = gtk::gdk::Display::default();
    ACCENT_STYLE_PROVIDER.with(|stored| {
        if let Some(provider) = stored.borrow_mut().take()
            && let Some(display) = display.as_ref()
        {
            gtk::style_context_remove_provider_for_display(display, &provider);
        }
    });

    let selected_accent = accent_color_data(preference);
    let is_dark = style_manager.is_dark();
    let palette = selected_accent.map(|(_, components)| accent_palette(components, is_dark));
    ACCENT_GRAPHIC_COLOR_OVERRIDE.with(|stored| {
        stored.set(palette.map(|palette| palette.standalone));
    });

    let Some(display) = display else {
        return;
    };

    let provider = gtk::CssProvider::new();
    if let Some(palette) = palette {
        provider.load_from_string(&accent_preference_css(palette));
    } else {
        provider.load_from_string(&system_accent_preference_css());
    }
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    ACCENT_STYLE_PROVIDER.with(|stored| *stored.borrow_mut() = Some(provider));
}

fn current_accent_color_rgba() -> gtk::gdk::RGBA {
    let is_dark = adw::StyleManager::default().is_dark();
    let standalone = ACCENT_GRAPHIC_COLOR_OVERRIDE
        .with(Cell::get)
        .unwrap_or_else(|| {
            let accent = system_accent_color_rgba();
            accent_palette((accent.red(), accent.green(), accent.blue()), is_dark).standalone
        });
    gtk::gdk::RGBA::new(standalone.0, standalone.1, standalone.2, 1.0)
}

fn format_cache_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn configure_destructive_settings_button(button: &gtk::Button) {
    button.add_css_class("destructive-action");
    button.set_size_request(132, 36);
    button.set_halign(gtk::Align::End);
    button.set_valign(gtk::Align::Center);
    button.set_hexpand(false);
    button.set_vexpand(false);
}

fn set_play_button_state(button: &gtk::Button, playing: bool) {
    let (label, icon) = if playing {
        ("Pause", "media-playback-pause-symbolic")
    } else {
        ("Play", "media-playback-start-symbolic")
    };
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(label));
}

fn volume_icon_name(volume: f64) -> &'static str {
    if volume <= 0.01 {
        "audio-volume-muted-symbolic"
    } else if volume < 0.34 {
        "audio-volume-low-symbolic"
    } else if volume < 0.67 {
        "audio-volume-medium-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}

fn icon_toggle_button(icon_name: &str, tooltip: &str) -> gtk::ToggleButton {
    let button = gtk::ToggleButton::new();
    let image = gtk::Image::from_icon_name(icon_name);
    image.set_pixel_size(16);
    button.set_child(Some(&image));
    button.add_css_class("flat");
    button.add_css_class("circular");
    button.set_tooltip_text(Some(tooltip));
    button
}

fn set_repeat_button_mode(button: &gtk::ToggleButton, mode: RepeatMode) {
    let (icon_name, tooltip) = match mode {
        RepeatMode::Off => ("media-playlist-repeat-symbolic", "Repeat off"),
        RepeatMode::All => ("media-playlist-repeat-symbolic", "Repeat all"),
        RepeatMode::Track => ("media-playlist-repeat-song-symbolic", "Repeat track"),
    };
    button.set_active(mode != RepeatMode::Off);
    if let Some(image) = button.child().and_downcast::<gtk::Image>() {
        image.set_icon_name(Some(icon_name));
    }
    button.set_tooltip_text(Some(tooltip));
}

fn track_leading_icon_name(icon_name: &str, hovered: bool) -> &str {
    if hovered {
        "media-playback-start-symbolic"
    } else {
        icon_name
    }
}

fn make_track_leading_icon(
    row: &gtk::Box,
    icon_name: &str,
    action_label: &str,
) -> (gtk::Stack, gtk::Button) {
    let stack = gtk::Stack::new();
    stack.add_css_class("track-leading-stack");
    stack.set_size_request(20, 20);

    let play_button = gtk::Button::new();
    play_button.set_has_frame(false);
    play_button.add_css_class("flat");
    play_button.add_css_class("circular");
    play_button.add_css_class("track-leading-play-button");
    play_button.set_size_request(20, 20);
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(18);
    play_button.set_child(Some(&icon));
    play_button.set_tooltip_text(Some(action_label));
    play_button.update_property(&[gtk::accessible::Property::Label(action_label)]);

    let icon_for_enter = icon.clone();
    let hover_icon_name = track_leading_icon_name(icon_name, true).to_owned();
    let motion = gtk::EventControllerMotion::new();
    motion.connect_enter(move |_, _, _| {
        icon_for_enter.set_icon_name(Some(hover_icon_name.as_str()));
    });
    let icon_for_leave = icon.clone();
    let idle_icon_name = track_leading_icon_name(icon_name, false).to_owned();
    motion.connect_leave(move |_| {
        icon_for_leave.set_icon_name(Some(idle_icon_name.as_str()));
    });
    row.add_controller(motion);

    stack.add_named(&play_button, Some("icon"));

    let equalizer = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    equalizer.set_halign(gtk::Align::Center);
    equalizer.set_valign(gtk::Align::Center);
    equalizer.set_size_request(20, 20);
    for class in [
        "track-equalizer-bar-one",
        "track-equalizer-bar-two",
        "track-equalizer-bar-three",
    ] {
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bar.add_css_class("track-equalizer-bar");
        bar.add_css_class(class);
        bar.set_size_request(3, 4);
        bar.set_valign(gtk::Align::End);
        equalizer.append(&bar);
    }
    stack.add_named(&equalizer, Some("equalizer"));
    stack.set_visible_child_name("icon");
    (stack, play_button)
}

fn configure_track_label(label: &gtk::Label) {
    configure_label_overflow_tooltip(label);
}

fn playlist_button_icon_name(active: bool) -> &'static str {
    if active {
        "user-bookmarks-symbolic"
    } else {
        "bookmark-new-symbolic"
    }
}

fn track_action_icon_opacity(active: bool) -> f64 {
    if active { 1.0 } else { 0.35 }
}

fn update_queue_button_icon(button: &gtk::ToggleButton) {
    if let Some(image) = button.child().and_downcast::<gtk::Image>() {
        image.set_opacity(track_action_icon_opacity(button.is_active()));
    }
}

fn update_playlist_button_icon(button: &gtk::ToggleButton) {
    let active = button.is_active();
    if let Some(image) = button.child().and_downcast::<gtk::Image>() {
        image.set_icon_name(Some(playlist_button_icon_name(active)));
        image.set_opacity(track_action_icon_opacity(active));
    }
}

fn track_action_controls() -> (
    gtk::Box,
    gtk::ToggleButton,
    gtk::ToggleButton,
    gtk::ToggleButton,
    gtk::Label,
) {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    actions.set_halign(gtk::Align::End);
    actions.set_valign(gtk::Align::Center);
    actions.set_hexpand(false);

    let queue = icon_toggle_button("view-list-symbolic", "Add to Queue");
    queue.set_size_request(32, 32);
    queue.set_focus_on_click(false);
    queue.connect_toggled(update_queue_button_icon);
    update_queue_button_icon(&queue);

    let playlist = icon_toggle_button("bookmark-new-symbolic", "Add to Playlist");
    playlist.set_size_request(32, 32);
    playlist.set_focus_on_click(false);
    playlist.connect_toggled(update_playlist_button_icon);
    update_playlist_button_icon(&playlist);

    let favorite = icon_toggle_button("non-starred-symbolic", "Add to Favorites");
    favorite.set_size_request(32, 32);
    favorite.set_focus_on_click(false);
    favorite.connect_toggled(|button| {
        let icon_name = if button.is_active() {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        };
        if let Some(image) = button.child().and_downcast::<gtk::Image>() {
            image.set_icon_name(Some(icon_name));
        }
    });

    let duration = gtk::Label::new(Some("--:--"));
    duration.set_xalign(1.0);
    duration.set_single_line_mode(true);
    duration.set_width_chars(8);
    duration.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(&duration);
    duration.set_hexpand(false);
    duration.add_css_class("dimmed");

    actions.append(&queue);
    actions.append(&playlist);
    actions.append(&favorite);
    actions.append(&duration);

    (actions, queue, playlist, favorite, duration)
}

fn files_list_item_matches_path(item: &gtk::ListItem, expected_path: &str) -> bool {
    item.item()
        .and_downcast::<gtk::glib::BoxedAnyObject>()
        .is_some_and(|value| path_to_database_key(&value.borrow::<FilesEntry>().0) == expected_path)
}

fn connect_file_track_row_actions(
    queue_button: &gtk::ToggleButton,
    playlist_button: &gtk::ToggleButton,
    favorite_button: &gtk::ToggleButton,
    row: &gtk::Box,
    list_item: &gtk::ListItem,
    path: PathBuf,
    row_services: &std::rc::Weak<RefCell<Option<ContextMenuServices>>>,
) {
    let list_item = list_item.downgrade();
    let queue_path = path.clone();
    let queue_services = row_services.clone();
    queue_button.connect_clicked(move |button| {
        if let Some(services) = queue_services
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            services.toggle_queue(queue_path.clone(), button.is_active(), Some(button.clone()));
        }
    });

    let playlist_services = row_services.clone();
    let playlist_path = path.clone();
    let playlist_row = row.downgrade();
    let playlist_list_item = list_item.clone();
    playlist_button.connect_clicked(move |button| {
        button.set_active(!button.is_active());
        if let Some(services) = playlist_services
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            let row = playlist_row.clone();
            let item = playlist_list_item.clone();
            let update_services = services.clone();
            let update_path = playlist_path.clone();
            let expected_value = path_to_database_key(&update_path);
            let on_updated: Rc<dyn Fn()> = Rc::new(move || {
                let (Some(row), Some(item)) = (row.upgrade(), item.upgrade()) else {
                    return;
                };
                if !files_list_item_matches_path(&item, &expected_value) {
                    return;
                }
                load_track_row_membership(
                    &update_services,
                    &row,
                    Some(&item),
                    expected_value.clone(),
                    update_path.clone(),
                    ContextListKind::Track,
                    true,
                );
            });
            services.open_playlist_picker(playlist_path.clone(), Some(on_updated));
        }
    });

    let favorite_services = row_services.clone();
    let favorite_row = row.downgrade();
    let favorite_path = path.clone();
    favorite_button.connect_clicked(move |button| {
        if let Some(services) = favorite_services
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            let row = favorite_row.clone();
            let item = list_item.clone();
            let update_services = services.clone();
            let update_path = favorite_path.clone();
            let expected_value = path_to_database_key(&update_path);
            let on_updated: Rc<dyn Fn()> = Rc::new(move || {
                let (Some(row), Some(item)) = (row.upgrade(), item.upgrade()) else {
                    return;
                };
                if !files_list_item_matches_path(&item, &expected_value) {
                    return;
                }
                load_track_row_membership(
                    &update_services,
                    &row,
                    Some(&item),
                    expected_value.clone(),
                    update_path.clone(),
                    ContextListKind::Track,
                    true,
                );
            });
            let item = list_item.clone();
            let expected_value = favorite_path.display().to_string();
            let button_guard: Rc<dyn Fn() -> bool> = Rc::new(move || {
                item.upgrade()
                    .is_some_and(|item| files_list_item_matches_path(&item, &expected_value))
            });
            services.toggle_favorite(
                favorite_path.clone(),
                button.is_active(),
                Some(button.clone()),
                Some(button_guard),
                Some(on_updated),
            );
        }
    });
}

fn track_row_play_action_label(kind: ContextListKind) -> &'static str {
    match kind {
        ContextListKind::Track
        | ContextListKind::AllTracks
        | ContextListKind::AlbumTrack
        | ContextListKind::ArtistTrack
        | ContextListKind::GenreTrack
        | ContextListKind::Favorites
        | ContextListKind::PlaylistTrack => "Play",
        ContextListKind::Queue => "Play This Entry",
    }
}

fn files_track_play_action_label(selected_count: u64, row_selected: bool) -> &'static str {
    if selected_count > 1 && row_selected {
        "Play Selected Tracks"
    } else {
        "Play"
    }
}

fn refresh_files_track_play_tooltips(
    selection: &gtk::MultiSelection,
    entries: &[FilesEntry],
    visible_rows: &FilesVisibleRows,
) {
    let selected_count = selection.selection().size();
    for visible in visible_rows.borrow().values() {
        let Some(item) = visible.item.upgrade() else {
            continue;
        };
        let position = item.position();
        let row_selected = entries
            .get(position as usize)
            .is_some_and(|(_, is_directory)| !*is_directory && selection.is_selected(position));
        let label = files_track_play_action_label(selected_count, row_selected);
        let Some(row) = visible.row.upgrade() else {
            continue;
        };
        let Some(leading) = row.first_child().and_downcast::<gtk::Stack>() else {
            continue;
        };
        let Some(button) = leading.first_child().and_downcast::<gtk::Button>() else {
            continue;
        };
        button.set_tooltip_text(Some(label));
        button.update_property(&[gtk::accessible::Property::Label(label)]);
    }
}

fn track_path_from_row(value: &str, kind: ContextListKind) -> Option<PathBuf> {
    let fields = value.split('\t').collect::<Vec<_>>();
    let path = match kind {
        ContextListKind::Queue
        | ContextListKind::Track
        | ContextListKind::AllTracks
        | ContextListKind::AlbumTrack
        | ContextListKind::ArtistTrack
        | ContextListKind::GenreTrack
        | ContextListKind::Favorites
        | ContextListKind::PlaylistTrack => fields.get(4).copied(),
    }?;
    (!path.is_empty()).then(|| path_from_database_key(path))
}

fn refresh_queue_action_states(widget: &gtk::Widget, queue_tracks: &[PathBuf]) {
    if widget.has_css_class("track-row")
        && let Some(row) = widget.downcast_ref::<gtk::Box>()
        && let Some(leading) = row.first_child().and_downcast::<gtk::Stack>()
        && let Some(text) = leading.next_sibling().and_downcast::<gtk::Box>()
        && let Some(path) = text.tooltip_text()
    {
        set_track_row_queue_state(
            row,
            queue_tracks.contains(&path_from_database_key(path.as_str())),
        );
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        refresh_queue_action_states(&current, queue_tracks);
        child = current.next_sibling();
    }
}

fn set_track_row_queue_state(row: &gtk::Box, active: bool) {
    let Some(leading) = row.first_child().and_downcast::<gtk::Stack>() else {
        return;
    };
    let Some(text) = leading.next_sibling().and_downcast::<gtk::Box>() else {
        return;
    };
    let Some(actions) = text.next_sibling().and_downcast::<gtk::Box>() else {
        return;
    };
    if let Some(queue) = actions.first_child().and_downcast::<gtk::ToggleButton>() {
        queue.set_active(active);
        update_queue_button_icon(&queue);
        queue.set_tooltip_text(Some(if active {
            "Remove from Queue"
        } else {
            "Add to Queue"
        }));
    }
}

#[derive(Clone)]
struct VisibleTrackRowMembership {
    track_id: i64,
    favorite: bool,
    playlists: Vec<(i64, String)>,
}

fn track_row_playlist_context_key(
    is_playlist_track: bool,
    active_playlist_id: Option<i64>,
    track_id: i64,
    playlists: &[(i64, String)],
) -> Option<String> {
    if !is_playlist_track {
        return None;
    }

    let playlist_id = active_playlist_id?;
    playlists
        .iter()
        .any(|(id, _)| *id == playlist_id)
        .then(|| format!("{playlist_id}:{track_id}"))
}

fn track_row_playlist_tooltip(
    kind: ContextListKind,
    key: &str,
    playlists: &[(i64, String)],
) -> String {
    if matches!(kind, ContextListKind::PlaylistTrack) {
        let current_playlist_id = key
            .split_once(':')
            .and_then(|(playlist_id, _)| playlist_id.parse::<i64>().ok());
        return if current_playlist_id
            .is_some_and(|id| playlists.iter().any(|(playlist_id, _)| *playlist_id == id))
        {
            "Remove from Playlist".to_owned()
        } else {
            "Add to Playlist".to_owned()
        };
    }

    if playlists.is_empty() {
        "Add to Playlist".to_owned()
    } else if playlists.len() == 1 {
        format!("Playlist: {}", playlists[0].1)
    } else {
        format!(
            "Manage Playlists: {}",
            playlists
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn queue_add_toast_message(added: usize, requested: usize, all_added_message: &str) -> String {
    if requested == 0 {
        "No tracks to add".to_owned()
    } else if added == 0 {
        "Already in queue".to_owned()
    } else if added == requested {
        all_added_message.to_owned()
    } else {
        format!("Added {added} of {requested} tracks to queue")
    }
}

fn should_show_playlist_playback_success_toast(start_track_id: Option<i64>) -> bool {
    start_track_id.is_none()
}

fn queue_context_action_label(queue_tracks: &[PathBuf], paths: &[PathBuf]) -> &'static str {
    if !paths.is_empty() && paths.iter().all(|path| queue_tracks.contains(path)) {
        "Remove from Queue"
    } else {
        "Add to Queue"
    }
}

fn refresh_visible_track_row_memberships(
    widget: &gtk::Widget,
    memberships: &HashMap<String, VisibleTrackRowMembership>,
    active_playlist_id: Option<i64>,
) {
    if widget.has_css_class("track-row")
        && let Some(row) = widget.downcast_ref::<gtk::Box>()
        && let Some(leading) = row.first_child().and_downcast::<gtk::Stack>()
        && let Some(text) = leading.next_sibling().and_downcast::<gtk::Box>()
        && let Some(path_key) = text.tooltip_text()
        && let Some(membership) = memberships.get(path_key.as_str())
    {
        let current_playlist_key = track_row_playlist_context_key(
            row.has_css_class("playlist-track-row"),
            active_playlist_id,
            membership.track_id,
            &membership.playlists,
        );
        let (kind, key) = current_playlist_key
            .as_deref()
            .map(|key| (ContextListKind::PlaylistTrack, key))
            .unwrap_or((ContextListKind::Track, ""));
        update_track_row_membership(
            row,
            membership.favorite,
            &membership.playlists,
            None,
            kind,
            key,
        );
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        refresh_visible_track_row_memberships(&current, memberships, active_playlist_id);
        child = current.next_sibling();
    }
}

fn update_track_row_membership(
    row: &gtk::Box,
    favorite_active: bool,
    playlists: &[(i64, String)],
    duration_ms: Option<i64>,
    kind: ContextListKind,
    key: &str,
) {
    let Some(leading) = row.first_child().and_downcast::<gtk::Stack>() else {
        return;
    };
    let Some(text) = leading.next_sibling().and_downcast::<gtk::Box>() else {
        return;
    };
    let Some(actions) = text.next_sibling().and_downcast::<gtk::Box>() else {
        return;
    };
    let Some(queue) = actions.first_child().and_downcast::<gtk::ToggleButton>() else {
        return;
    };
    let Some(playlist) = queue.next_sibling().and_downcast::<gtk::ToggleButton>() else {
        return;
    };
    let Some(favorite) = playlist.next_sibling().and_downcast::<gtk::ToggleButton>() else {
        return;
    };
    let Some(duration) = favorite.next_sibling().and_downcast::<gtk::Label>() else {
        return;
    };

    favorite.set_active(favorite_active);
    if let Some(image) = favorite.child().and_downcast::<gtk::Image>() {
        image.set_icon_name(Some(if favorite_active {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        }));
    }
    playlist.set_active(!playlists.is_empty());
    update_playlist_button_icon(&playlist);
    favorite.set_tooltip_text(Some(if favorite_active {
        "Remove from Favorites"
    } else {
        "Add to Favorites"
    }));

    let playlist_tooltip = track_row_playlist_tooltip(kind, key, playlists);
    playlist.set_tooltip_text(Some(&playlist_tooltip));

    if let Some(milliseconds) = duration_ms {
        duration.set_text(&format_duration(Duration::from_millis(
            milliseconds.max(0) as u64
        )));
        duration.set_visible(true);
    }
}

fn load_track_row_membership(
    services: &ContextMenuServices,
    row: &gtk::Box,
    item: Option<&gtk::ListItem>,
    expected_value: String,
    path: PathBuf,
    kind: ContextListKind,
    include_duration: bool,
) {
    let worker = Rc::clone(&services.worker);
    let path_for_log = path.clone();
    let queue_duration_request = Rc::clone(&services.queue_duration_request);
    let queue_index = expected_value
        .split('\t')
        .next()
        .and_then(|value| value.parse::<usize>().ok());
    let receiver = match worker.submit(move |database| {
        let lookup_path = path.canonicalize().unwrap_or(path);
        let track_id = database.track_id_for_path(&lookup_path)?;
        let mut favorite = false;
        let mut playlists = Vec::new();
        let mut duration_ms = None;
        if include_duration && let Some(track_id) = track_id {
            duration_ms = database
                .track_by_id(track_id)?
                .and_then(|track| track.duration_ms);
        }
        if let Some(track_id) = track_id {
            for (playlist_id, name) in database.playlists_for_track(track_id)? {
                if name.eq_ignore_ascii_case(FAVORITES_PLAYLIST) {
                    favorite = true;
                } else {
                    playlists.push((playlist_id, name));
                }
            }
        }
        Ok((favorite, playlists, duration_ms))
    }) {
        Ok(receiver) => receiver,
        Err(error) => {
            if include_duration
                && matches!(kind, ContextListKind::Queue)
                && let Some(queue_index) = queue_index
            {
                queue_duration_request(queue_index);
            }
            tracing::warn!(%error, path = %path_for_log.display(), "Could not schedule track row state lookup");
            return;
        }
    };

    let row = row.downgrade();
    let item = item.map(|item| item.downgrade());
    receive_result(receiver, move |result| {
        let Some(row) = row.upgrade() else {
            return;
        };
        if let Some(item) = item.as_ref() {
            let matches = item
                .upgrade()
                .and_then(|item| item.item())
                .is_some_and(|value| match value.downcast::<gtk::StringObject>() {
                    Ok(value) => value.string() == expected_value,
                    Err(value) => {
                        value
                            .downcast::<gtk::glib::BoxedAnyObject>()
                            .is_ok_and(|value| {
                                path_to_database_key(&value.borrow::<FilesEntry>().0)
                                    == expected_value
                            })
                    }
                });
            if !matches {
                return;
            }
        }
        match result {
            Ok((favorite, playlists, duration_ms)) => {
                update_track_row_membership(
                    &row,
                    favorite,
                    &playlists,
                    duration_ms,
                    kind,
                    expected_value.split('\t').next().unwrap_or_default(),
                );
                if include_duration
                    && duration_ms.is_none()
                    && matches!(kind, ContextListKind::Queue)
                    && let Some(queue_index) = queue_index
                {
                    queue_duration_request(queue_index);
                }
            }
            Err(error) => {
                if include_duration
                    && matches!(kind, ContextListKind::Queue)
                    && let Some(queue_index) = queue_index
                {
                    queue_duration_request(queue_index);
                }
                tracing::warn!(%error, "Could not load track row state");
            }
        }
    });
}

const WAVEFORM_BAR_SPACING: f64 = 1.5;

#[derive(Clone, Copy, Debug, Default)]
struct WaveformPoint {
    amplitude: f64,
    tangent: f64,
}

#[derive(Default)]
struct WaveformDisplay {
    peaks: Vec<f32>,
    waveform_path: Option<gtk::cairo::Path>,
    path_width: i32,
    path_height: i32,
    position: f64,
    duration: Option<Duration>,
    last_drawn_x: i32,
}

fn waveform_bar_count(width: f64, sample_count: usize) -> usize {
    if !width.is_finite() || width <= 0.0 || sample_count == 0 {
        return 0;
    }

    (width / WAVEFORM_BAR_SPACING)
        .floor()
        .max(1.0)
        .min(sample_count as f64) as usize
}

fn prepare_waveform_points(peaks: &[f32], width: f64) -> Vec<WaveformPoint> {
    let point_count = waveform_bar_count(width, peaks.len());
    if point_count == 0 {
        return Vec::new();
    }

    let mut points = Vec::with_capacity(point_count);
    for index in 0..point_count {
        let start = index * peaks.len() / point_count;
        let end = ((index + 1) * peaks.len() / point_count).max(start + 1);
        let energy = peaks[start..end]
            .iter()
            .map(|peak| {
                let peak = if peak.is_finite() {
                    peak.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                f64::from(peak).powi(2)
            })
            .sum::<f64>()
            / (end - start) as f64;

        points.push(WaveformPoint {
            amplitude: energy.sqrt().max(0.025),
            tangent: 0.0,
        });
    }

    for index in 0..points.len() {
        let tangent = if points.len() == 1 {
            0.0
        } else if index == 0 {
            points[1].amplitude - points[0].amplitude
        } else if index + 1 == points.len() {
            points[index].amplitude - points[index - 1].amplitude
        } else {
            let previous_slope = points[index].amplitude - points[index - 1].amplitude;
            let next_slope = points[index + 1].amplitude - points[index].amplitude;
            if previous_slope * next_slope <= 0.0 {
                0.0
            } else {
                2.0 * previous_slope * next_slope / (previous_slope + next_slope)
            }
        };
        points[index].tangent = tangent;
    }

    points
}

fn append_waveform_path(
    context: &gtk::cairo::Context,
    points: &[WaveformPoint],
    width: f64,
    height: f64,
) {
    if points.is_empty() {
        return;
    }

    let center = height * 0.5;
    let amplitude_scale = height * 0.43;
    let first_amplitude = points[0].amplitude * amplitude_scale;

    context.new_path();
    context.move_to(0.0, center - first_amplitude);

    if points.len() == 1 {
        context.line_to(width, center - first_amplitude);
        context.line_to(width, center + first_amplitude);
        context.line_to(0.0, center + first_amplitude);
    } else {
        let segment_count = (points.len() - 1) as f64;

        for index in 0..points.len() - 1 {
            let current = points[index];
            let next = points[index + 1];
            let x0 = width * index as f64 / segment_count;
            let x1 = width * (index + 1) as f64 / segment_count;
            let segment_width = x1 - x0;
            let current_amplitude = current.amplitude * amplitude_scale;
            let next_amplitude = next.amplitude * amplitude_scale;
            let current_tangent = current.tangent * amplitude_scale;
            let next_tangent = next.tangent * amplitude_scale;

            context.curve_to(
                x0 + segment_width / 3.0,
                center - current_amplitude - current_tangent / 3.0,
                x1 - segment_width / 3.0,
                center - next_amplitude + next_tangent / 3.0,
                x1,
                center - next_amplitude,
            );
        }

        let last = points[points.len() - 1];
        context.line_to(width, center + last.amplitude * amplitude_scale);

        for index in (0..points.len() - 1).rev() {
            let current = points[index];
            let next = points[index + 1];
            let x0 = width * index as f64 / segment_count;
            let x1 = width * (index + 1) as f64 / segment_count;
            let segment_width = x1 - x0;
            let current_amplitude = current.amplitude * amplitude_scale;
            let next_amplitude = next.amplitude * amplitude_scale;
            let current_tangent = current.tangent * amplitude_scale;
            let next_tangent = next.tangent * amplitude_scale;

            context.curve_to(
                x1 - segment_width / 3.0,
                center + next_amplitude - next_tangent / 3.0,
                x0 + segment_width / 3.0,
                center + current_amplitude + current_tangent / 3.0,
                x0,
                center + current_amplitude,
            );
        }
    }

    context.close_path();
}

fn waveform_tooltip_position(x: f64, width: f64, duration: Duration) -> Option<Duration> {
    if !x.is_finite() || !width.is_finite() || width <= 0.0 || duration.is_zero() {
        return None;
    }

    let ratio = (x / width).clamp(0.0, 1.0);
    Some(Duration::from_secs_f64(duration.as_secs_f64() * ratio).min(duration))
}

fn create_waveform_seekbar() -> (gtk::DrawingArea, Rc<RefCell<WaveformDisplay>>) {
    let waveform = gtk::DrawingArea::new();
    waveform.set_content_width(320);
    waveform.set_content_height(32);
    waveform.set_size_request(120, 32);
    waveform.set_hexpand(true);
    waveform.set_valign(gtk::Align::Center);
    waveform.set_has_tooltip(true);
    waveform.add_css_class("waveform-scale");

    let display = Rc::new(RefCell::new(WaveformDisplay::default()));
    let tooltip_display = Rc::clone(&display);
    waveform.connect_query_tooltip(move |widget, x, _, keyboard_mode, tooltip| {
        if keyboard_mode {
            return false;
        }
        let Some(duration) = tooltip_display.borrow().duration else {
            return false;
        };
        let Some(position) =
            waveform_tooltip_position(f64::from(x), f64::from(widget.width()), duration)
        else {
            return false;
        };

        tooltip.set_text(Some(&format_playback_duration(position, duration)));
        true
    });

    let draw_display = Rc::clone(&display);
    waveform.set_draw_func(move |_, context, width, height| {
        if width <= 0 || height <= 0 {
            return;
        }

        let mut display = draw_display.borrow_mut();
        let accent = current_accent_color_rgba();
        let red = f64::from(accent.red());
        let green = f64::from(accent.green());
        let blue = f64::from(accent.blue());
        let draw_width = width;
        let draw_height = height;
        let width = f64::from(width);
        let height = f64::from(height);
        let center = height * 0.5;
        let progress_x = (display.position.clamp(0.0, 1.0) * width)
            .round()
            .clamp(0.0, width);

        if display.path_width != draw_width || display.path_height != draw_height {
            display.waveform_path = None;
            if !display.peaks.is_empty() {
                let points = prepare_waveform_points(&display.peaks, width);
                if !points.is_empty() {
                    append_waveform_path(context, &points, width, height);
                    display.waveform_path = context.copy_path().ok();
                    context.new_path();
                }
            }
            display.path_width = draw_width;
            display.path_height = draw_height;
        }

        if let Some(path) = display.waveform_path.as_ref() {
            context.new_path();
            context.append_path(path);
            context.set_source_rgba(red, green, blue, 0.30);
            let _ = context.fill();

            if progress_x > 0.0 {
                let _ = context.save();
                context.rectangle(0.0, 0.0, progress_x, height);
                context.clip();
                context.append_path(path);
                context.set_source_rgba(red, green, blue, 0.96);
                let _ = context.fill();
                let _ = context.restore();
            }
        } else {
            context.set_line_cap(gtk::cairo::LineCap::Round);
            context.set_line_width(1.0);
            context.set_source_rgba(red, green, blue, 0.16);
            context.move_to(0.0, center);
            context.line_to(width, center);
            let _ = context.stroke();
        }

        context.set_line_cap(gtk::cairo::LineCap::Round);
        context.set_line_width(1.5);
        context.set_source_rgba(red, green, blue, 0.98);
        context.move_to(progress_x, 2.0);
        context.line_to(progress_x, height - 2.0);
        let _ = context.stroke();

        display.last_drawn_x = progress_x as i32;
    });

    (waveform, display)
}

fn create_visualizer() -> (gtk::DrawingArea, Rc<RefCell<[f32; VISUALIZER_BANDS]>>) {
    let visualizer = gtk::DrawingArea::new();
    visualizer.set_content_width(480);
    visualizer.set_content_height(88);
    visualizer.set_size_request(180, 84);
    visualizer.set_hexpand(true);

    let levels = Rc::new(RefCell::new([0.0_f32; VISUALIZER_BANDS]));
    let draw_levels = Rc::clone(&levels);
    visualizer.set_draw_func(move |_, context, width, height| {
        if width <= 0 || height <= 0 {
            return;
        }

        let accent = current_accent_color_rgba();
        let red = f64::from(accent.red());
        let green = f64::from(accent.green());
        let blue = f64::from(accent.blue());
        let width = f64::from(width);
        let height = f64::from(height);
        let center = height * 0.5;
        let slot = width / VISUALIZER_BANDS as f64;
        let bar_width = (slot * 0.42).clamp(2.0, 5.0);
        let max_amplitude = height * 0.40;
        let levels = draw_levels.borrow();

        context.set_source_rgba(red, green, blue, 0.10);
        for index in 0..VISUALIZER_BANDS {
            let x = (index as f64 + 0.5) * slot - bar_width * 0.5;
            context.rectangle(x, center - max_amplitude, bar_width, max_amplitude * 2.0);
        }
        let _ = context.fill();

        for opacity_bucket in 0..4 {
            context.set_source_rgba(red, green, blue, 0.52 + opacity_bucket as f64 / 3.0 * 0.48);
            for (index, level) in levels.iter().enumerate() {
                let level = f64::from(level.clamp(0.0, 1.0));
                if level <= 0.01 {
                    continue;
                }
                let bucket = (level * 3.0).round() as usize;
                if bucket != opacity_bucket {
                    continue;
                }
                let x = (index as f64 + 0.5) * slot - bar_width * 0.5;
                let amplitude = (height * 0.075 + level * max_amplitude).max(3.0);
                context.rectangle(x, center - amplitude, bar_width, amplitude * 2.0);
            }
            let _ = context.fill();
        }
    });

    (visualizer, levels)
}

fn generate_waveform(
    path: &Path,
    generation: u64,
    active_generation: &AtomicU64,
) -> Option<Vec<f32>> {
    if active_generation.load(Ordering::Relaxed) != generation {
        return None;
    }

    let fingerprint = TrackFingerprint::read(path).ok();
    if let Some(fingerprint) = fingerprint.as_ref() {
        match WaveformCache::open_default().and_then(|cache| cache.load(fingerprint)) {
            Ok(Some(peaks)) => return Some(peaks),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not load the waveform cache"),
        }
    }

    let mut decoder = TrackDecoder::open(path).ok()?;
    let duration = decoder.duration()?;
    let mut energy = vec![0.0_f64; WAVEFORM_SAMPLE_COUNT];
    let mut frame_counts = vec![0_u64; WAVEFORM_SAMPLE_COUNT];
    let mut frame_offset = 0_u64;

    loop {
        if active_generation.load(Ordering::Relaxed) != generation {
            return None;
        }

        let Some(block) = decoder.next_block().ok()? else {
            break;
        };
        let spec = block.spec();
        if spec.channels == 0 || spec.sample_rate == 0 {
            return None;
        }

        let total_frames = (duration.as_secs_f64() * f64::from(spec.sample_rate))
            .round()
            .max(1.0) as u64;
        for (local_index, frame) in block.samples().chunks_exact(spec.channels).enumerate() {
            let frame_energy = frame
                .iter()
                .map(|sample| f64::from(*sample).powi(2))
                .sum::<f64>()
                / spec.channels as f64;
            let frame_index = frame_offset.saturating_add(local_index as u64);
            let bucket = (frame_index.saturating_mul(WAVEFORM_SAMPLE_COUNT as u64) / total_frames)
                .min((WAVEFORM_SAMPLE_COUNT - 1) as u64) as usize;
            energy[bucket] += frame_energy;
            frame_counts[bucket] += 1;
        }
        frame_offset = frame_offset.saturating_add(block.frames() as u64);
        std::thread::yield_now();
    }

    if active_generation.load(Ordering::Relaxed) != generation {
        return None;
    }

    let peaks = normalize_waveform_energy(&energy, &frame_counts);
    if let Some(fingerprint) = fingerprint
        && TrackFingerprint::read(path).is_ok_and(|current| current == fingerprint)
    {
        match WaveformCache::open_default().and_then(|cache| cache.store(&fingerprint, &peaks)) {
            Ok(()) => {}
            Err(error) => tracing::warn!(%error, "Could not save the waveform cache"),
        }
    }

    Some(peaks)
}

fn normalize_waveform_energy(energy: &[f64], frame_counts: &[u64]) -> Vec<f32> {
    let mut levels: Vec<f32> = energy
        .iter()
        .zip(frame_counts)
        .map(|(sum, count)| {
            if *count == 0 {
                0.0
            } else {
                (sum / *count as f64).sqrt() as f32
            }
        })
        .collect();
    let maximum = levels.iter().copied().fold(0.0_f32, f32::max);

    if maximum > f32::EPSILON {
        for level in &mut levels {
            *level = (*level / maximum).powf(1.25);
        }
    }

    levels
}

fn clear_model(model: &gtk::StringList) {
    let count = model.n_items();
    if count > 0 {
        model.splice(0, count, &[]);
    }
}

fn remove_model_entry_by_key(model: &gtk::StringList, key: &str) -> bool {
    let prefix = format!("{key}\t");
    for position in 0..model.n_items() {
        if model
            .string(position)
            .is_some_and(|value| value.starts_with(&prefix))
        {
            model.remove(position);
            return true;
        }
    }
    false
}

fn update_playlist_model_summary(
    model: &gtk::StringList,
    playlist: &crate::database::PlaylistSummary,
) {
    for position in 0..model.n_items() {
        let Some(value) = model.string(position) else {
            continue;
        };
        let fields = value.splitn(2, '\t').collect::<Vec<_>>();
        if fields.first().and_then(|value| value.parse::<i64>().ok()) != Some(playlist.id) {
            continue;
        }
        let updated = format!(
            "{}\t{}\t{}",
            playlist.id,
            clean_field(&playlist.name),
            format_track_count(playlist.track_count)
        );
        model.splice(position, 1, &[&updated]);
        return;
    }
}

fn refresh_playlist_summary(
    worker: &DatabaseWorker,
    model: &gtk::StringList,
    playlist_id: i64,
) -> anyhow::Result<()> {
    let receiver = worker.submit(move |database| database.playlist_summary_by_id(playlist_id))?;
    let model = model.clone();
    receive_result(receiver, move |result| match result {
        Ok(Some(playlist)) => update_playlist_model_summary(&model, &playlist),
        Ok(None) => {
            remove_model_entry_by_key(&model, &playlist_id.to_string());
        }
        Err(error) => {
            tracing::warn!(%error, playlist_id, "Could not refresh playlist summary");
        }
    });
    Ok(())
}

fn update_playlist_model_entry(model: &gtk::StringList, playlist_id: i64, name: &str) {
    let mut track_count = None;
    let mut old_position = None;
    for position in 0..model.n_items() {
        let Some(value) = model.string(position) else {
            continue;
        };
        let value = value.to_string();
        let mut fields = value.splitn(3, '\t');
        let Some(id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        if id == playlist_id {
            let _name = fields.next();
            track_count = fields.next().map(str::to_owned);
            old_position = Some(position);
            break;
        }
    }

    let Some(old_position) = old_position else {
        return;
    };
    let track_count = track_count.unwrap_or_default();
    let renamed = format!("{playlist_id}\t{}\t{track_count}", clean_field(name));
    model.remove(old_position);

    let sort_key = clean_field(name).to_ascii_lowercase();
    let insert_position = (0..model.n_items())
        .find(|position| {
            model
                .string(*position)
                .and_then(|value| {
                    value
                        .split('\t')
                        .nth(1)
                        .map(|name| name.to_ascii_lowercase())
                })
                .is_some_and(|existing| existing > sort_key)
        })
        .unwrap_or(model.n_items());
    model.splice(insert_position, 0, &[&renamed]);
}

fn attach_context_menu_keyboard(
    widget: &impl IsA<gtk::Widget>,
    slot: &WeakContextMenuSlot,
    resolve_target: impl Fn() -> Option<ContextMenuTarget> + 'static,
) {
    attach_context_menu_keyboard_with_phase(
        widget,
        slot,
        gtk::PropagationPhase::Capture,
        resolve_target,
    );
}

fn attach_context_menu_keyboard_bubble(
    widget: &impl IsA<gtk::Widget>,
    slot: &WeakContextMenuSlot,
    resolve_target: impl Fn() -> Option<ContextMenuTarget> + 'static,
) {
    attach_context_menu_keyboard_with_phase(
        widget,
        slot,
        gtk::PropagationPhase::Bubble,
        resolve_target,
    );
}

fn attach_context_menu_keyboard_with_phase(
    widget: &impl IsA<gtk::Widget>,
    slot: &WeakContextMenuSlot,
    phase: gtk::PropagationPhase,
    resolve_target: impl Fn() -> Option<ContextMenuTarget> + 'static,
) {
    widget.upcast_ref::<gtk::Widget>().set_focusable(true);
    let slot = slot.clone();
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(phase);
    controller.connect_key_pressed(move |controller, key, _, state| {
        let opens_context_menu = key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10 && state.contains(gtk::gdk::ModifierType::SHIFT_MASK));
        if !opens_context_menu {
            return gtk::glib::Propagation::Proceed;
        }

        let Some(target) = resolve_target() else {
            return gtk::glib::Propagation::Proceed;
        };
        let Some(anchor) = controller.widget() else {
            return gtk::glib::Propagation::Proceed;
        };
        let Some(handler) = slot
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        else {
            return gtk::glib::Propagation::Proceed;
        };

        let x = f64::from(anchor.width().max(1)) / 2.0;
        let y = f64::from(anchor.height().max(1)) / 2.0;
        handler(target, anchor, x, y);
        gtk::glib::Propagation::Stop
    });
    widget.add_controller(controller);
}

fn context_target_from_row_key(key: &str, kind: ContextListKind) -> Option<ContextMenuTarget> {
    let key = key.split('\t').next().unwrap_or_default();
    match kind {
        ContextListKind::Track | ContextListKind::Favorites => {
            key.parse::<i64>().ok().map(ContextMenuTarget::TrackId)
        }
        ContextListKind::AllTracks
        | ContextListKind::AlbumTrack
        | ContextListKind::ArtistTrack
        | ContextListKind::GenreTrack => {
            let kind = match kind {
                ContextListKind::AllTracks => TrackPageKind::AllTracks,
                ContextListKind::AlbumTrack => TrackPageKind::Album,
                ContextListKind::ArtistTrack => TrackPageKind::Artist,
                ContextListKind::GenreTrack => TrackPageKind::Genre,
                _ => unreachable!(),
            };
            key.parse::<i64>()
                .ok()
                .map(|track_id| ContextMenuTarget::TrackPage { kind, track_id })
        }
        ContextListKind::Queue => key.parse::<usize>().ok().map(ContextMenuTarget::QueueIndex),
        ContextListKind::PlaylistTrack => key.split_once(':').and_then(|(playlist, track)| {
            Some(ContextMenuTarget::PlaylistTrack {
                playlist_id: playlist.parse().ok()?,
                track_id: track.parse().ok()?,
            })
        }),
    }
}

fn attach_context_menu_gesture(
    widget: &impl IsA<gtk::Widget>,
    slot: &WeakContextMenuSlot,
    target: ContextMenuTarget,
) {
    let keyboard_target = target.clone();
    attach_context_menu_keyboard(widget, slot, move || Some(keyboard_target.clone()));

    let slot = slot.clone();
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(anchor) = gesture.widget() else {
            return;
        };
        if let Some(handler) = slot
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            handler(target.clone(), anchor, x, y);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    widget.add_controller(gesture);
}

fn attach_context_menu_to_item(
    widget: &impl IsA<gtk::Widget>,
    item: &gtk::ListItem,
    slot: &ContextMenuSlot,
    make_target: impl Fn(i64) -> ContextMenuTarget + 'static,
) {
    let make_target: Rc<dyn Fn(i64) -> ContextMenuTarget> = Rc::new(make_target);
    let item_for_keyboard = item.downgrade();
    let target_for_keyboard = Rc::clone(&make_target);
    let keyboard_slot = Rc::downgrade(slot);
    attach_context_menu_keyboard(widget, &keyboard_slot, move || {
        let item = item_for_keyboard.upgrade()?;
        let value = item.item().and_downcast::<gtk::StringObject>()?;
        let key = value.string();
        let id = key
            .split('\t')
            .next()
            .and_then(|value| value.parse::<i64>().ok())?;
        Some(target_for_keyboard(id))
    });

    let slot = Rc::clone(slot);
    let item = item.downgrade();
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(item) = item.upgrade() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
            return;
        };
        let key = value.string();
        let Some(id) = key
            .split('\t')
            .next()
            .and_then(|value| value.parse::<i64>().ok())
        else {
            return;
        };
        let Some(anchor) = gesture.widget() else {
            return;
        };
        let handler = slot.borrow().as_ref().cloned();
        if let Some(handler) = handler {
            handler(make_target(id), anchor, x, y);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    widget.add_controller(gesture);
}

fn playback_row_matches(
    value: &str,
    kind: ContextListKind,
    track_id: Option<i64>,
    queue_index: Option<usize>,
) -> bool {
    let key = value.split('\t').next().unwrap_or_default();
    match kind {
        ContextListKind::Track
        | ContextListKind::AllTracks
        | ContextListKind::AlbumTrack
        | ContextListKind::ArtistTrack
        | ContextListKind::GenreTrack
        | ContextListKind::Favorites => key
            .parse::<i64>()
            .ok()
            .is_some_and(|id| Some(id) == track_id),
        ContextListKind::Queue => key
            .parse::<usize>()
            .ok()
            .is_some_and(|index| Some(index) == queue_index),
        ContextListKind::PlaylistTrack => key
            .split_once(':')
            .and_then(|(_, id)| id.parse::<i64>().ok())
            .is_some_and(|id| Some(id) == track_id),
    }
}

fn refresh_playback_highlight_widget(
    widget: &gtk::Widget,
    kind: ContextListKind,
    track_id: Option<i64>,
    queue_index: Option<usize>,
    is_playing: bool,
    is_paused: bool,
) {
    for class in widget.css_classes() {
        let Some(key) = class.strip_prefix("neyva-playback-key-") else {
            continue;
        };
        let key = key.replace('_', ":");
        let active = playback_row_matches(&key, kind, track_id, queue_index);
        if active {
            widget.add_css_class("playback-active-track");
        } else {
            widget.remove_css_class("playback-active-track");
        }
        if active && is_playing {
            widget.add_css_class("track-playing");
        } else {
            widget.remove_css_class("track-playing");
        }
        if widget.has_css_class("track-row")
            && let Some(leading) = widget.first_child().and_downcast::<gtk::Stack>()
        {
            leading.set_visible_child_name(if active && (is_playing || is_paused) {
                "equalizer"
            } else {
                "icon"
            });
        }
        break;
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        refresh_playback_highlight_widget(
            &current,
            kind,
            track_id,
            queue_index,
            is_playing,
            is_paused,
        );
        child = current.next_sibling();
    }
}

fn refresh_playback_highlight_views(
    views: &[(gtk::ListView, ContextListKind)],
    track_id: Option<i64>,
    queue_index: Option<usize>,
    is_playing: bool,
    is_paused: bool,
) {
    for (view, kind) in views {
        refresh_playback_highlight_widget(
            view.upcast_ref(),
            *kind,
            track_id,
            queue_index,
            is_playing,
            is_paused,
        );
    }
}

fn refresh_playback_accent_widget(widget: &gtk::Widget) {
    for class in ["playback-active-track", "track-playing"] {
        if widget.has_css_class(class) {
            widget.remove_css_class(class);
            widget.add_css_class(class);
        }
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        refresh_playback_accent_widget(&current);
        child = current.next_sibling();
    }
}

fn refresh_playback_accent_styles(
    views: &[(gtk::ListView, ContextListKind)],
    files_visible_rows: &FilesVisibleRows,
) {
    for (view, _) in views {
        refresh_playback_accent_widget(view.upcast_ref());
    }

    let rows = files_visible_rows
        .borrow()
        .values()
        .filter_map(|visible| visible.row.upgrade())
        .collect::<Vec<_>>();
    for row in rows {
        refresh_playback_accent_widget(row.upcast_ref());
    }
}

fn find_scrolled_window(widget: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
    if let Some(scroll) = widget.downcast_ref::<gtk::ScrolledWindow>() {
        return Some(scroll.clone());
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(scroll) = find_scrolled_window(&current) {
            return Some(scroll);
        }
        child = current.next_sibling();
    }
    None
}

fn page_scroll_adjustment_target(
    current: f64,
    lower: f64,
    upper: f64,
    page_size: f64,
    delta: f64,
    unit: gtk::gdk::ScrollUnit,
) -> Option<f64> {
    if !current.is_finite()
        || !lower.is_finite()
        || !upper.is_finite()
        || !page_size.is_finite()
        || page_size <= 0.0
        || !delta.is_finite()
        || delta == 0.0
    {
        return None;
    }

    let scroll_step = match unit {
        gtk::gdk::ScrollUnit::Wheel => page_size.powf(2.0 / 3.0),
        gtk::gdk::ScrollUnit::Surface => 2.5,
        _ => return None,
    };
    let maximum = (upper - page_size).max(lower);
    let target = (current + delta * scroll_step).clamp(lower, maximum);
    ((target - current).abs() > f64::EPSILON).then_some(target)
}

fn attach_page_scroll_fallback(page: &impl IsA<gtk::Widget>, scroll_view: &gtk::ScrolledWindow) {
    let adjustment = scroll_view.vadjustment();
    let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    controller.set_propagation_phase(gtk::PropagationPhase::Bubble);
    controller.connect_scroll(move |controller, _, delta_y| {
        if controller
            .current_event_state()
            .contains(gtk::gdk::ModifierType::SHIFT_MASK)
        {
            return gtk::glib::Propagation::Proceed;
        }

        let Some(target) = page_scroll_adjustment_target(
            adjustment.value(),
            adjustment.lower(),
            adjustment.upper(),
            adjustment.page_size(),
            delta_y,
            controller.unit(),
        ) else {
            return gtk::glib::Propagation::Proceed;
        };

        adjustment.set_value(target);
        gtk::glib::Propagation::Stop
    });
    page.add_controller(controller);
}

fn queue_scroll_position(queue_index: usize, item_count: u32) -> Option<u32> {
    let position = u32::try_from(queue_index).ok()?;
    (position < item_count).then_some(position)
}

fn scroll_queue_to_active_row(view: &gtk::ListView, queue_index: usize) {
    let Some(model) = view.model() else {
        return;
    };
    let Some(position) = queue_scroll_position(queue_index, model.n_items()) else {
        return;
    };

    view.scroll_to(position, gtk::ListScrollFlags::NONE, None);
}

fn queue_scroll_index_for_visible_page(
    content_page: Option<&str>,
    library_page: Option<&str>,
    queue_index: Option<usize>,
    is_playing: bool,
    is_paused: bool,
) -> Option<usize> {
    if content_page == Some("library") && library_page == Some("queue") && (is_playing || is_paused)
    {
        queue_index
    } else {
        None
    }
}

fn scroll_queue_if_active(
    view: &gtk::ListView,
    library_stack: &gtk::Stack,
    content_stack: &gtk::Stack,
    playback: &PlaybackHighlightState,
) {
    let Some(queue_index) = queue_scroll_index_for_visible_page(
        content_stack.visible_child_name().as_deref(),
        library_stack.visible_child_name().as_deref(),
        playback.queue_index.get(),
        playback.playing.get(),
        playback.paused.get(),
    ) else {
        return;
    };

    scroll_queue_to_active_row(view, queue_index);
}

fn refresh_files_playback_highlight(
    visible_rows: &FilesVisibleRows,
    previous_path: Option<&PathBuf>,
    current_path: Option<&PathBuf>,
    is_playing: bool,
    is_paused: bool,
) {
    for path in [previous_path, current_path].into_iter().flatten() {
        let row = visible_rows
            .borrow()
            .get(path)
            .and_then(|visible| visible.row.upgrade());
        let Some(row) = row else {
            visible_rows.borrow_mut().remove(path);
            continue;
        };

        let active = Some(path) == current_path;
        if active {
            row.add_css_class("playback-active-track");
        } else {
            row.remove_css_class("playback-active-track");
        }
        if active && is_playing {
            row.add_css_class("track-playing");
        } else {
            row.remove_css_class("track-playing");
        }
        if let Some(leading) = row.first_child().and_downcast::<gtk::Stack>() {
            leading.set_visible_child_name(if active && (is_playing || is_paused) {
                "equalizer"
            } else {
                "icon"
            });
        }
    }
}

fn action_row_factory(
    context: Option<(ContextMenuSlot, ContextListKind)>,
    selection: &gtk::SingleSelection,
    list_model: &gtk::StringList,
    playback_highlight: &PlaybackHighlightState,
    row_services: &TrackRowServicesSlot,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let context = context.clone();
    let bind_kind = context.as_ref().map(|(_, kind)| *kind);
    let playing_track_id = Rc::clone(&playback_highlight.track_id);
    let playing_queue_index = Rc::clone(&playback_highlight.queue_index);
    let playing = Rc::clone(&playback_highlight.playing);
    let paused = Rc::clone(&playback_highlight.paused);
    let list_model_for_setup = list_model.clone();
    let row_services_for_setup = Rc::clone(row_services);
    let selection_for_setup = selection.clone();
    factory.connect_setup(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("track-row");
        if matches!(bind_kind, Some(ContextListKind::PlaylistTrack)) {
            row.add_css_class("playlist-track-row");
        }
        row.set_hexpand(true);
        row.set_margin_top(1);
        row.set_margin_bottom(1);

        let play_action_label = bind_kind.map(track_row_play_action_label).unwrap_or("Play");
        let (leading, play_button) =
            make_track_leading_icon(&row, "audio-x-generic-symbolic", play_action_label);
        let play_item = item.downgrade();
        let play_services = Rc::clone(&row_services_for_setup);
        play_button.connect_clicked(move |_| {
            let Some(kind) = bind_kind else {
                return;
            };
            let Some(item) = play_item.upgrade() else {
                return;
            };
            let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
                return;
            };
            let value = value.string();
            let Some(target) = context_target_from_row_key(value.as_str(), kind) else {
                return;
            };
            let path = track_path_from_row(value.as_str(), kind);
            if let Some(services) = play_services.borrow().as_ref().cloned() {
                services.play_context_target(target, path);
            }
        });
        row.append(&leading);

        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        text.set_halign(gtk::Align::Fill);
        text.set_valign(gtk::Align::Center);

        let title = gtk::Label::new(None);
        title.add_css_class("heading");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_halign(gtk::Align::Fill);
        title.set_width_chars(0);
        title.set_single_line_mode(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        configure_track_label(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dimmed");
        subtitle.set_xalign(0.0);
        subtitle.set_hexpand(true);
        subtitle.set_halign(gtk::Align::Fill);
        subtitle.set_width_chars(0);
        subtitle.set_single_line_mode(true);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
        configure_track_label(&subtitle);

        text.append(&title);
        text.append(&subtitle);
        row.append(&text);

        let (actions, queue_button, playlist_button, favorite_button, duration) =
            track_action_controls();
        row.append(&actions);
        item.set_child(Some(&row));

        let list_item = item.downgrade();
        let selection = selection_for_setup.clone();
        let select_gesture = gtk::GestureClick::new();
        select_gesture.set_button(1);
        select_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        select_gesture.connect_pressed(move |_, _, _, _| {
            let Some(item) = list_item.upgrade() else {
                return;
            };
            let position = item.position();
            if position != gtk::INVALID_LIST_POSITION {
                selection.set_selected(position);
            }
        });
        row.add_controller(select_gesture);

        let list_item = item.downgrade();
        let queue_services = Rc::clone(&row_services_for_setup);
        queue_button.connect_clicked(move |button| {
            let Some(kind) = bind_kind else {
                return;
            };
            let Some(path) = list_item
                .upgrade()
                .and_then(|item| item.item().and_downcast::<gtk::StringObject>())
                .and_then(|value| track_path_from_row(&value.string(), kind))
            else {
                return;
            };
            let services = queue_services.borrow().as_ref().cloned();
            if let Some(services) = services {
                services.toggle_queue(path, button.is_active(), Some(button.clone()));
            }
        });

        let list_item = item.downgrade();
        let playlist_model_for_setup = list_model_for_setup.clone();
        let playlist_services = Rc::clone(&row_services_for_setup);
        playlist_button.connect_clicked(move |button| {
            button.set_active(!button.is_active());
            let Some(item) = list_item.upgrade() else {
                return;
            };
            let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
                return;
            };
            let value = value.string();
            let Some(kind) = bind_kind else {
                return;
            };
            let Some(path) = track_path_from_row(&value, kind) else {
                return;
            };
            let Some(services) = playlist_services.borrow().as_ref().cloned() else {
                return;
            };
            if matches!(kind, ContextListKind::PlaylistTrack) {
                let key = value.split('\t').next().unwrap_or_default();
                if let Some((playlist_id, track_id)) = key.split_once(':')
                    && let (Ok(playlist_id), Ok(track_id)) =
                        (playlist_id.parse::<i64>(), track_id.parse::<i64>())
                {
                    let playlist_model = playlist_model_for_setup.clone();
                    let active_playlist_id = Rc::clone(&services.playlist_detail_id);
                    let on_removed: Rc<dyn Fn()> = Rc::new(move || {
                        if active_playlist_id.get() == Some(playlist_id) {
                            remove_model_entry_by_key(
                                &playlist_model,
                                &format!("{playlist_id}:{track_id}"),
                            );
                        }
                    });
                    services.remove_playlist_track(playlist_id, track_id, Some(on_removed));
                    return;
                }
            }
            let item_for_update = list_item.clone();
            let expected_value = value.to_string();
            let update_services = services.clone();
            let update_path = path.clone();
            let on_updated: Rc<dyn Fn()> = Rc::new(move || {
                let Some(item) = item_for_update.upgrade() else {
                    return;
                };
                if item
                    .item()
                    .and_downcast::<gtk::StringObject>()
                    .is_none_or(|value| value.string() != expected_value)
                {
                    return;
                }
                let Some(row) = item.child().and_downcast::<gtk::Box>() else {
                    return;
                };
                load_track_row_membership(
                    &update_services,
                    &row,
                    Some(&item),
                    expected_value.clone(),
                    update_path.clone(),
                    kind,
                    matches!(kind, ContextListKind::Queue),
                );
            });
            services.open_playlist_picker(path, Some(on_updated));
        });

        let list_item = item.downgrade();
        let favorite_services = Rc::clone(&row_services_for_setup);
        favorite_button.connect_clicked(move |button| {
            let Some(kind) = bind_kind else {
                return;
            };
            let Some(path) = list_item
                .upgrade()
                .and_then(|item| item.item().and_downcast::<gtk::StringObject>())
                .and_then(|value| track_path_from_row(&value.string(), kind))
            else {
                return;
            };
            let Some(services) = favorite_services.borrow().as_ref().cloned() else {
                return;
            };
            let item_for_update = list_item.clone();
            let expected_value = list_item
                .upgrade()
                .and_then(|item| item.item().and_downcast::<gtk::StringObject>())
                .map(|value| value.string().to_string())
                .unwrap_or_default();
            let expected_value_for_update = expected_value.clone();
            let update_services = services.clone();
            let update_path = path.clone();
            let add = button.is_active();
            let on_updated: Rc<dyn Fn()> = Rc::new(move || {
                if matches!(kind, ContextListKind::Favorites) && !add {
                    return;
                }
                let Some(item) = item_for_update.upgrade() else {
                    return;
                };
                if item
                    .item()
                    .and_downcast::<gtk::StringObject>()
                    .is_none_or(|value| value.string() != expected_value_for_update)
                {
                    return;
                }
                let Some(row) = item.child().and_downcast::<gtk::Box>() else {
                    return;
                };
                load_track_row_membership(
                    &update_services,
                    &row,
                    Some(&item),
                    expected_value_for_update.clone(),
                    update_path.clone(),
                    kind,
                    matches!(kind, ContextListKind::Queue),
                );
            });
            let item_for_button_guard = list_item.clone();
            let expected_value_for_button_guard = expected_value.clone();
            let button_guard: Rc<dyn Fn() -> bool> = Rc::new(move || {
                item_for_button_guard
                    .upgrade()
                    .and_then(|item| item.item().and_downcast::<gtk::StringObject>())
                    .is_some_and(|value| value.string() == expected_value_for_button_guard)
            });
            services.toggle_favorite(
                path,
                add,
                Some(button.clone()),
                Some(button_guard),
                Some(on_updated),
            );
        });

        if let Some((slot, kind)) = context.as_ref() {
            let slot = Rc::clone(slot);
            let keyboard_slot = Rc::downgrade(&slot);
            let keyboard_item = item.downgrade();
            let keyboard_kind = *kind;
            attach_context_menu_keyboard(&row, &keyboard_slot, move || {
                let item = keyboard_item.upgrade()?;
                let value = item.item().and_downcast::<gtk::StringObject>()?;
                let key = value.string();
                context_target_from_row_key(key.as_str(), keyboard_kind)
            });

            let kind = *kind;
            let list_item = item.downgrade();
            let gesture = gtk::GestureClick::new();
            gesture.set_button(3);
            gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            gesture.connect_pressed(move |gesture, _, x, y| {
                let Some(list_item) = list_item.upgrade() else {
                    return;
                };
                let Some(value) = list_item.item().and_downcast::<gtk::StringObject>() else {
                    return;
                };
                let key = value.string();
                let Some(target) = context_target_from_row_key(key.as_str(), kind) else {
                    return;
                };
                let Some(anchor) = gesture.widget() else {
                    return;
                };
                let handler = slot.borrow().as_ref().cloned();
                if let Some(handler) = handler {
                    handler(target, anchor, x, y);
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            row.add_controller(gesture);
        }

        let _ = (queue_button, playlist_button, favorite_button, duration);
    });

    let row_services_for_bind = Rc::clone(row_services);
    factory.connect_bind(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(leading) = row.first_child().and_downcast::<gtk::Stack>() else {
            return;
        };
        let Some(text) = leading.next_sibling().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(title) = text.first_child().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(subtitle) = title.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(actions) = text.next_sibling().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(duration) = actions.last_child().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
            return;
        };

        let value = value.string();
        for class in row.css_classes() {
            if class.starts_with("neyva-playback-key-") {
                row.remove_css_class(&class);
            }
        }
        let key = value.split('\t').next().unwrap_or_default();
        row.add_css_class(&format!("neyva-playback-key-{}", key.replace(':', "_")));

        let mut fields = value.splitn(5, '\t');
        let _id = fields.next();
        let title_text = fields.next().unwrap_or_default();
        let subtitle_text = fields.next().unwrap_or_default();
        let duration_text = fields.next().unwrap_or_default();
        title.set_text(title_text);
        subtitle.set_text(subtitle_text);
        duration.set_text(duration_text);
        duration.set_visible(!duration_text.is_empty());
        let active = bind_kind.is_some_and(|kind| {
            playback_row_matches(
                &value,
                kind,
                playing_track_id.get(),
                playing_queue_index.get(),
            )
        });
        if active {
            row.add_css_class("playback-active-track");
        } else {
            row.remove_css_class("playback-active-track");
        }
        if active && playing.get() {
            row.add_css_class("track-playing");
        } else {
            row.remove_css_class("track-playing");
        }
        leading.set_visible_child_name(if active && (playing.get() || paused.get()) {
            "equalizer"
        } else {
            "icon"
        });

        if let (Some(kind), Some(path)) = (
            bind_kind,
            bind_kind.and_then(|kind| track_path_from_row(&value, kind)),
        ) {
            text.set_tooltip_text(Some(&path_to_database_key(&path)));
            text.set_has_tooltip(false);
            if let Some(services) = row_services_for_bind.borrow().as_ref().cloned() {
                let queue_active = services
                    .engine
                    .snapshot()
                    .is_ok_and(|snapshot| snapshot.queue_tracks.contains(&path));
                set_track_row_queue_state(&row, queue_active);
                load_track_row_membership(
                    &services,
                    &row,
                    Some(item),
                    value.to_string(),
                    path,
                    kind,
                    matches!(kind, ContextListKind::Queue),
                );
            }
        }
    });
    factory
}

fn album_factory(
    artwork_loader: Rc<RefCell<ArtworkLoader>>,
    database_worker: Rc<DatabaseWorker>,
    context: ContextMenuSlot,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let context = context.clone();
    factory.connect_setup(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        configure_collection_card(&card);

        let artwork_frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
        artwork_frame.set_size_request(COLLECTION_CARD_ARTWORK_SIZE, COLLECTION_CARD_ARTWORK_SIZE);
        artwork_frame.set_halign(gtk::Align::Center);
        artwork_frame.set_margin_top(6);
        artwork_frame.set_overflow(gtk::Overflow::Hidden);

        let artwork_slot = gtk::Overlay::new();
        let placeholder = gtk::Image::from_icon_name("media-optical-symbolic");
        placeholder.set_pixel_size(COLLECTION_CARD_PLACEHOLDER_ICON_SIZE);
        placeholder.set_halign(gtk::Align::Center);
        placeholder.set_valign(gtk::Align::Center);
        artwork_slot.set_child(Some(&placeholder));

        let artwork = gtk::Picture::new();
        artwork.set_content_fit(gtk::ContentFit::Cover);
        artwork.set_can_shrink(true);
        artwork.set_hexpand(true);
        artwork.set_vexpand(true);
        artwork.set_visible(false);
        artwork.add_css_class("album-artwork-picture");
        artwork.set_overflow(gtk::Overflow::Hidden);
        configure_collection_card_artwork_slot(&artwork_slot, &artwork);
        artwork_frame.set_child(Some(&artwork_slot));

        let title = gtk::Label::new(None);
        title.add_css_class("heading");
        configure_collection_card_label(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dimmed");
        configure_collection_card_label(&subtitle);
        subtitle.set_margin_bottom(6);

        card.append(&artwork_frame);
        card.append(&title);
        card.append(&subtitle);
        item.set_child(Some(&card));
        attach_context_menu_to_item(&card, item, &context, ContextMenuTarget::Album);
    });
    let artwork_loader = Rc::clone(&artwork_loader);
    let database_worker = Rc::clone(&database_worker);
    factory.connect_bind(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
            return;
        };
        let Some(card) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(artwork_frame) = card.first_child().and_downcast::<gtk::AspectFrame>() else {
            return;
        };
        let Some(artwork_slot) = artwork_frame.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(artwork) = artwork_slot.last_child().and_downcast::<gtk::Picture>() else {
            return;
        };
        let Some(title) = artwork_frame.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(subtitle) = title.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };

        let value = value.string();
        let mut fields = value.splitn(5, '\t');
        let Some(album_id) = fields.next().and_then(|id| id.parse::<i64>().ok()) else {
            return;
        };
        let name = fields.next().unwrap_or("Unknown album").to_owned();
        let artist = fields.next().unwrap_or("Unknown artist").to_owned();
        let _track_count = fields.next().unwrap_or_default();
        let first_track_path = path_from_database_key(fields.next().unwrap_or(""));

        title.set_text(&name);
        subtitle.set_text(&artist);
        artwork_loader.borrow_mut().clear(&artwork);

        let album_tag = format!("neyva-album-{album_id}");
        for class in artwork.css_classes() {
            if class.starts_with("neyva-album-") {
                artwork.remove_css_class(&class);
            }
        }
        artwork.add_css_class(&album_tag);

        let receiver =
            match database_worker.submit(move |database| database.album_artwork_paths(album_id)) {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(%error, album_id, "Could not schedule album artwork lookup");
                    if !first_track_path.as_os_str().is_empty() {
                        artwork_loader.borrow_mut().bind_remote_album(
                            &artwork,
                            &first_track_path,
                            &name,
                            &artist,
                        );
                    }
                    return;
                }
            };

        let weak_artwork = artwork.downgrade();
        let artwork_loader = Rc::clone(&artwork_loader);
        receive_result(receiver, move |result| {
            let Some(artwork) = weak_artwork.upgrade() else {
                return;
            };
            if !artwork.has_css_class(&album_tag) {
                return;
            }

            match result {
                Ok(paths) if !paths.is_empty() => {
                    artwork_loader
                        .borrow_mut()
                        .bind_album(&artwork, album_id, &paths);
                }
                Ok(_) => {
                    if first_track_path.as_os_str().is_empty() {
                        artwork_loader.borrow_mut().clear(&artwork);
                    } else {
                        artwork_loader.borrow_mut().bind_remote_album(
                            &artwork,
                            &first_track_path,
                            &name,
                            &artist,
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, album_id, "Could not load album artwork paths");
                    if first_track_path.as_os_str().is_empty() {
                        artwork_loader.borrow_mut().clear(&artwork);
                    } else {
                        artwork_loader.borrow_mut().bind_remote_album(
                            &artwork,
                            &first_track_path,
                            &name,
                            &artist,
                        );
                    }
                }
            }
        });
    });
    factory
}

fn artist_factory(
    artwork_loader: Rc<RefCell<ArtistArtworkLoader>>,
    context: ContextMenuSlot,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let context = context.clone();
    factory.connect_setup(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        configure_collection_card(&card);

        let avatar_frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
        avatar_frame.set_size_request(COLLECTION_CARD_ARTWORK_SIZE, COLLECTION_CARD_ARTWORK_SIZE);
        avatar_frame.set_halign(gtk::Align::Center);
        avatar_frame.set_margin_top(6);
        avatar_frame.add_css_class("artist-artwork-frame");
        avatar_frame.set_overflow(gtk::Overflow::Hidden);

        let avatar_slot = gtk::Overlay::new();
        let placeholder = gtk::Image::from_icon_name("avatar-default-symbolic");
        placeholder.set_pixel_size(COLLECTION_CARD_PLACEHOLDER_ICON_SIZE);
        placeholder.set_halign(gtk::Align::Center);
        placeholder.set_valign(gtk::Align::Center);
        avatar_slot.set_child(Some(&placeholder));

        let artwork = gtk::Picture::new();
        artwork.set_content_fit(gtk::ContentFit::Cover);
        artwork.set_can_shrink(true);
        artwork.set_hexpand(true);
        artwork.set_vexpand(true);
        artwork.set_visible(false);
        artwork.add_css_class("artist-artwork-picture");
        artwork.set_overflow(gtk::Overflow::Hidden);
        configure_collection_card_artwork_slot(&avatar_slot, &artwork);
        avatar_frame.set_child(Some(&avatar_slot));

        let title = gtk::Label::new(None);
        title.add_css_class("heading");
        configure_collection_card_label(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dimmed");
        configure_collection_card_label(&subtitle);
        subtitle.set_margin_bottom(6);

        card.append(&avatar_frame);
        card.append(&title);
        card.append(&subtitle);
        item.set_child(Some(&card));
        attach_context_menu_to_item(&card, item, &context, ContextMenuTarget::Artist);
    });

    let artwork_loader = Rc::clone(&artwork_loader);
    let artwork_loader_for_unbind = Rc::clone(&artwork_loader);
    factory.connect_bind(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
            return;
        };
        let Some(card) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(avatar_frame) = card.first_child().and_downcast::<gtk::AspectFrame>() else {
            return;
        };
        let Some(avatar_slot) = avatar_frame.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(artwork) = avatar_slot.last_child().and_downcast::<gtk::Picture>() else {
            return;
        };
        let Some(title) = avatar_frame.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(subtitle) = title.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };

        let value = value.string();
        let mut fields = value.splitn(3, '\t');
        let _id = fields.next();
        let name = fields.next().unwrap_or("Unknown artist");
        let details = fields.next().unwrap_or("Artist");

        title.set_text(name);
        subtitle.set_text(details);
        artwork_loader
            .borrow_mut()
            .bind(&artwork, name, item.position());
    });
    factory.connect_unbind(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(card) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(avatar_frame) = card.first_child().and_downcast::<gtk::AspectFrame>() else {
            return;
        };
        let Some(avatar_slot) = avatar_frame.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(artwork) = avatar_slot.last_child().and_downcast::<gtk::Picture>() else {
            return;
        };
        artwork_loader_for_unbind.borrow_mut().clear(&artwork);
    });

    factory
}

#[derive(Clone, Copy)]
enum CollectionGridKind {
    Genre,
    Playlist,
}

impl CollectionGridKind {
    fn label(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Playlist => "playlist",
        }
    }

    fn tag(self, collection_id: i64, binding_id: u64) -> String {
        format!(
            "neyva-collection-{}-{collection_id}-{binding_id}",
            self.label()
        )
    }
}

fn collection_grid_factory(
    artwork_loader: Rc<RefCell<ArtworkLoader>>,
    database_worker: Rc<DatabaseWorker>,
    kind: CollectionGridKind,
    context: Option<ContextMenuSlot>,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let context = context.clone();
    factory.connect_setup(move |_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        configure_collection_card(&card);

        let artwork_frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
        artwork_frame.set_size_request(COLLECTION_CARD_ARTWORK_SIZE, COLLECTION_CARD_ARTWORK_SIZE);
        artwork_frame.set_halign(gtk::Align::Center);
        artwork_frame.set_margin_top(6);
        artwork_frame.set_overflow(gtk::Overflow::Hidden);

        let collage = gtk::Grid::new();
        collage.add_css_class("collection-artwork-grid");
        collage.set_hexpand(true);
        collage.set_vexpand(true);
        collage.set_row_homogeneous(true);
        collage.set_column_homogeneous(true);
        collage.set_row_spacing(2);
        collage.set_column_spacing(2);
        collage.set_size_request(COLLECTION_CARD_ARTWORK_SIZE, COLLECTION_CARD_ARTWORK_SIZE);

        for row in 0..2 {
            for column in 0..2 {
                let tile = gtk::Overlay::new();
                tile.add_css_class("collection-artwork-tile");
                tile.set_hexpand(true);
                tile.set_vexpand(true);
                tile.set_overflow(gtk::Overflow::Hidden);
                let placeholder = gtk::Image::from_icon_name("media-optical-symbolic");
                placeholder.set_pixel_size(40);
                placeholder.set_halign(gtk::Align::Center);
                placeholder.set_valign(gtk::Align::Center);
                placeholder.set_opacity(0.28);
                tile.set_child(Some(&placeholder));

                let picture = gtk::Picture::new();
                picture.set_content_fit(gtk::ContentFit::Cover);
                picture.set_can_shrink(true);
                picture.set_hexpand(true);
                picture.set_vexpand(true);
                picture.set_visible(false);
                picture.set_overflow(gtk::Overflow::Hidden);
                tile.add_overlay(&picture);
                tile.set_measure_overlay(&picture, false);
                tile.set_clip_overlay(&picture, true);
                collage.attach(&tile, column, row, 1, 1);
            }
        }

        artwork_frame.set_child(Some(&collage));

        let title = gtk::Label::new(None);
        title.add_css_class("heading");
        configure_collection_card_label(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dimmed");
        configure_collection_card_label(&subtitle);
        subtitle.set_margin_bottom(6);

        card.append(&artwork_frame);
        card.append(&title);
        card.append(&subtitle);
        item.set_child(Some(&card));

        if let Some(slot) = context.as_ref() {
            attach_context_menu_to_item(&card, item, slot, move |id| match kind {
                CollectionGridKind::Genre => ContextMenuTarget::Genre(id),
                CollectionGridKind::Playlist => ContextMenuTarget::Playlist(id),
            });
        }
    });

    let artwork_loader = Rc::clone(&artwork_loader);
    let database_worker = Rc::clone(&database_worker);
    let binding_sequence = Rc::new(Cell::new(1_u64));
    let binding_sequence_for_bind = Rc::clone(&binding_sequence);
    factory.connect_bind(move |_, object| {
        let binding_id = binding_sequence_for_bind.get();
        binding_sequence_for_bind.set(binding_id.wrapping_add(1).max(1));
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(value) = item.item().and_downcast::<gtk::StringObject>() else {
            return;
        };
        let Some(card) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(artwork_frame) = card.first_child().and_downcast::<gtk::AspectFrame>() else {
            return;
        };
        let Some(collage) = artwork_frame.child().and_downcast::<gtk::Grid>() else {
            return;
        };
        let Some(title) = artwork_frame.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(subtitle) = title.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };

        let value = value.string();
        let mut fields = value.splitn(3, '\t');
        let Some(collection_id) = fields.next().and_then(|id| id.parse::<i64>().ok()) else {
            return;
        };
        let name = fields.next().unwrap_or("Unknown collection");
        let details = fields.next().unwrap_or_default();

        title.set_text(name);
        subtitle.set_text(details);

        let collection_tag = kind.tag(collection_id, binding_id);
        for class in collage.css_classes() {
            if class.starts_with("neyva-collection-") {
                collage.remove_css_class(&class);
            }
        }
        collage.add_css_class(&collection_tag);

        let mut pictures = Vec::with_capacity(4);
        let mut child = collage.first_child();
        while let Some(tile) = child {
            child = tile.next_sibling();
            if let Some(tile) = tile.downcast_ref::<gtk::Overlay>()
                && let Some(picture) = tile.last_child().and_downcast::<gtk::Picture>()
            {
                artwork_loader.borrow_mut().clear(&picture);
                pictures.push(picture);
            }
        }

        let receiver = match database_worker.submit(move |database| match kind {
            CollectionGridKind::Genre => database.genre_artwork_paths(collection_id),
            CollectionGridKind::Playlist => database.playlist_artwork_paths(collection_id),
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    collection_id,
                    collection_kind = kind.label(),
                    "Could not schedule collection artwork lookup"
                );
                return;
            }
        };

        let weak_collage = collage.downgrade();
        let artwork_loader = Rc::clone(&artwork_loader);
        receive_result(receiver, move |result| {
            let Some(collage) = weak_collage.upgrade() else {
                return;
            };
            if !collage.has_css_class(&collection_tag) {
                return;
            }

            match result {
                Ok(albums) => {
                    for (picture, (album_id, paths)) in pictures.iter().zip(albums) {
                        artwork_loader
                            .borrow_mut()
                            .bind_album(picture, album_id, &paths);
                    }
                }
                Err(error) => tracing::warn!(
                    %error,
                    collection_id,
                    collection_kind = kind.label(),
                    "Could not load collection artwork"
                ),
            }
        });
    });

    factory
}

fn create_context_list_view(
    model: &gtk::StringList,
    context: &ContextMenuSlot,
    selections: &TrackSelections,
    kind: ContextListKind,
    playback_highlight: &PlaybackHighlightState,
    row_services: &TrackRowServicesSlot,
) -> gtk::ListView {
    let selection = gtk::SingleSelection::new(Some(model.clone()));
    selection.set_autoselect(false);
    selection.set_can_unselect(true);
    selections.borrow_mut().push(selection.clone());
    let view = gtk::ListView::new(
        Some(selection.clone()),
        Some(action_row_factory(
            Some((Rc::clone(context), kind)),
            &selection,
            model,
            playback_highlight,
            row_services,
        )),
    );
    view.set_single_click_activate(false);
    view
}

fn attach_track_selection_clear(widget: &impl IsA<gtk::Widget>, selections: &TrackSelections) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(1);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let selections = Rc::clone(selections);
    gesture.connect_pressed(move |_, _, _, _| {
        for selection in selections.borrow().iter() {
            selection.set_selected(gtk::INVALID_LIST_POSITION);
        }
    });
    widget.add_controller(gesture);
}

fn show_context_menu(anchor: &impl IsA<gtk::Widget>, x: f64, y: f64, items: Vec<ContextMenuItem>) {
    show_context_menu_with_closed(anchor, x, y, items, None);
}

fn show_context_menu_with_closed(
    anchor: &impl IsA<gtk::Widget>,
    x: f64,
    y: f64,
    items: Vec<ContextMenuItem>,
    on_closed: Option<Rc<dyn Fn()>>,
) {
    if items.is_empty() {
        return;
    }

    let anchor = anchor.upcast_ref::<gtk::Widget>();
    let popover = gtk::Popover::new();
    popover.set_autohide(true);
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_size_request(CONTEXT_MENU_WIDTH, -1);
    popover.add_css_class("neyva-context-menu");

    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    menu_box.add_css_class("menu");
    let popover_weak = popover.downgrade();
    let mut active_section = None;

    for item in items {
        if active_section.is_some_and(|section| section != item.section) {
            let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
            separator.set_margin_top(4);
            separator.set_margin_bottom(4);
            menu_box.append(&separator);
        }
        active_section = Some(item.section);

        let button = gtk::Button::new();
        button.set_halign(gtk::Align::Fill);
        button.set_hexpand(true);
        button.set_sensitive(item.enabled);
        button.add_css_class("flat");
        button.add_css_class("menuitem");

        let label = gtk::Label::new(Some(&item.label));
        label.set_xalign(0.0);
        label.set_halign(gtk::Align::Fill);
        label.set_hexpand(true);
        label.set_margin_top(5);
        label.set_margin_bottom(5);
        label.set_margin_start(8);
        label.set_margin_end(8);
        button.set_child(Some(&label));

        let popover_weak = popover_weak.clone();
        let callback = item.action;
        button.connect_clicked(move |_| {
            if let Some(popover) = popover_weak.upgrade() {
                popover.popdown();
            }
            callback();
        });
        menu_box.append(&button);
    }

    popover.set_child(Some(&menu_box));

    let point = gtk::gdk::Rectangle::new(x.round() as i32, y.round() as i32, 1, 1);
    if let Some(popover_bin) = anchor.downcast_ref::<gtk::PopoverBin>() {
        let popover_bin = popover_bin.clone();
        popover_bin.set_popover(Some(&popover));
        popover.set_pointing_to(Some(&point));
        let popover_bin_for_closed = popover_bin.clone();
        popover.connect_closed(move |closed_popover| {
            if let Some(on_closed) = on_closed.as_ref() {
                on_closed();
            }
            if popover_bin_for_closed
                .popover()
                .is_some_and(|current| current == *closed_popover)
            {
                popover_bin_for_closed.set_popover(None::<&gtk::Popover>);
            }
        });
        popover.popup();
    } else {
        popover.set_parent(anchor);
        popover.set_pointing_to(Some(&point));
        popover.connect_closed(move |popover| {
            if let Some(on_closed) = on_closed.as_ref() {
                on_closed();
            }
            popover.unparent();
        });
        popover.popup();
    }
}

#[derive(Clone)]
struct ContextMenuServices {
    window: gtk::glib::WeakRef<adw::ApplicationWindow>,
    worker: Rc<DatabaseWorker>,
    engine: Rc<AudioEngine>,
    config_state: Rc<RefCell<AppConfig>>,
    config_path: PathBuf,
    library_monitor: Rc<LibraryMonitor>,
    page_count_subtitles: LibraryCountSubtitles,
    track_model: gtk::StringList,
    track_state: Rc<RefCell<TrackPageState>>,
    album_model: gtk::StringList,
    artist_model: gtk::StringList,
    genre_model: gtk::StringList,
    album_pager: CollectionPage,
    artist_pager: CollectionPage,
    genre_pager: CollectionPage,
    playlist_model: gtk::StringList,
    playlist_detail_model: gtk::StringList,
    playlist_detail_pager: PlaylistTrackPage,
    playlist_detail_id: Rc<Cell<Option<i64>>>,
    playlist_detail_title: gtk::glib::WeakRef<gtk::Label>,
    playlist_navigation_stack: gtk::glib::WeakRef<gtk::Stack>,
    album_navigation_stack: gtk::glib::WeakRef<gtk::Stack>,
    artist_navigation_stack: gtk::glib::WeakRef<gtk::Stack>,
    genre_navigation_stack: gtk::glib::WeakRef<gtk::Stack>,
    album_detail_title: gtk::glib::WeakRef<gtk::Label>,
    album_detail_subtitle: gtk::glib::WeakRef<gtk::Label>,
    artist_detail_title: gtk::glib::WeakRef<gtk::Label>,
    artist_detail_subtitle: gtk::glib::WeakRef<gtk::Label>,
    genre_detail_title: gtk::glib::WeakRef<gtk::Label>,
    genre_detail_subtitle: gtk::glib::WeakRef<gtk::Label>,
    album_detail_pager: EntityTrackPage,
    artist_detail_pager: EntityTrackPage,
    genre_detail_pager: EntityTrackPage,
    favorites_pager: PlaylistTrackPage,
    favorites_id: Rc<Cell<Option<i64>>>,
    files_refresh_slot: FilesRefreshSlot,
    files_current_location: Rc<RefCell<Option<PathBuf>>>,
    library_folders_row: gtk::glib::WeakRef<adw::ActionRow>,
    library_folders_list: gtk::glib::WeakRef<gtk::ListBox>,
    remove_music_folder_callback: WeakRemoveMusicFolderSlot,
    toast_manager: ToastManager,
    stack: gtk::glib::WeakRef<gtk::Stack>,
    content_stack: gtk::glib::WeakRef<gtk::Stack>,
    split: gtk::glib::WeakRef<adw::OverlaySplitView>,
    lyrics_scroll: gtk::glib::WeakRef<gtk::ScrolledWindow>,
    navigation_changed: Rc<dyn Fn()>,
    queue_duration_request: QueueDurationRequest,
}

impl ContextMenuServices {
    fn play_context_target(&self, target: ContextMenuTarget, expected_path: Option<PathBuf>) {
        match target {
            ContextMenuTarget::TrackId(track_id) => self.play_track_by_id(track_id),
            ContextMenuTarget::TrackPage { kind, track_id } => {
                self.play_track_page_target(kind, track_id);
            }
            ContextMenuTarget::QueueIndex(index) => {
                let path = expected_path.or_else(|| {
                    self.engine
                        .snapshot()
                        .ok()
                        .and_then(|snapshot| snapshot.queue_tracks.get(index).cloned())
                });
                if let Some(path) = path {
                    self.play_queue_entry(None, index, path, "Queue changed. Try again.");
                }
            }
            ContextMenuTarget::PlaylistTrack {
                playlist_id,
                track_id,
            } => self.run_playlist_queue_action(playlist_id, Some(track_id)),
            ContextMenuTarget::FilesSelection {
                selected,
                folder_tracks,
            } => self.play_files_selection(selected, folder_tracks),
            _ => {}
        }
    }

    fn play_track_page_target(&self, kind: TrackPageKind, track_id: i64) {
        match kind {
            TrackPageKind::AllTracks => {
                play_track_page_selection(&self.worker, &self.track_state, &self.engine, track_id);
            }
            TrackPageKind::Album => {
                self.play_entity_track_page_selection(&self.album_detail_pager, track_id);
            }
            TrackPageKind::Artist => {
                self.play_entity_track_page_selection(&self.artist_detail_pager, track_id);
            }
            TrackPageKind::Genre => {
                self.play_entity_track_page_selection(&self.genre_detail_pager, track_id);
            }
        }
    }

    fn play_entity_track_page_selection(&self, page: &EntityTrackPage, track_id: i64) {
        let (selected_path, entity_id) = {
            let state = page.state.borrow();
            let Some(selected) = state.tracks.iter().find(|track| track.id == track_id) else {
                return;
            };
            let Some(entity_id) = page.entity_id.get() else {
                return;
            };
            (selected.file_path.clone(), entity_id)
        };
        let load_tracks = page.load_tracks;
        let receiver = match self.worker.submit(move |database| {
            load_all_track_pages(|limit, cursor| {
                load_tracks(&mut *database, entity_id, limit, cursor)
            })
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, track_id, entity_id, "Could not schedule collection playback");
                return;
            }
        };
        let engine = Rc::clone(&self.engine);
        receive_result(receiver, move |result| match result {
            Ok(tracks) => start_track_queue(&engine, selected_path, tracks),
            Err(error) => {
                tracing::warn!(%error, track_id, entity_id, "Could not load collection playback tracks");
            }
        });
    }

    fn play_track_by_id(&self, track_id: i64) {
        let receiver = match self.worker.submit(move |database| {
            Ok(database
                .track_path_by_id(track_id)?
                .map(|path| path.canonicalize())
                .transpose()?)
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, track_id, "Could not schedule track playback");
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(Some(path)) => services.play_track_now(path, None, None),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, track_id, "Could not load track for playback");
            }
        });
    }

    fn play_track_now(
        &self,
        path: PathBuf,
        playback_queue_context: Option<(Arc<Vec<PathBuf>>, usize)>,
        resume_track_path: Option<PathBuf>,
    ) {
        let result = match self.engine.snapshot() {
            Ok(snapshot)
                if should_resume_play_now(
                    snapshot.current_track.as_deref(),
                    snapshot.status,
                    &path,
                    resume_track_path.as_deref(),
                ) =>
            {
                self.engine.play()
            }
            Ok(_) => match playback_queue_context.as_ref() {
                Some((queue, index)) => self
                    .engine
                    .set_queue_at(queue.as_ref().clone(), *index)
                    .and_then(|()| self.engine.play()),
                None => self.engine.play_track(path.clone()),
            },
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(%error, path = %path.display(), "Could not play track now");
        }
    }

    fn play_queue_entry(
        &self,
        expected_queue: Option<Arc<Vec<PathBuf>>>,
        index: usize,
        expected_path: PathBuf,
        changed_message: &'static str,
    ) {
        let snapshot = match self.engine.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "Could not read queue before playback");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't play queued track"));
                return;
            }
        };

        let queue_matches = expected_queue
            .as_ref()
            .is_none_or(|queue| Arc::ptr_eq(&snapshot.queue_tracks, queue));
        if !queue_matches || snapshot.queue_tracks.get(index) != Some(&expected_path) {
            self.toast_manager
                .add_toast(adw::Toast::new(changed_message));
            return;
        }

        let queue = snapshot.queue_tracks.as_ref().clone();
        if let Err(error) = self
            .engine
            .set_queue_at(queue, index)
            .and_then(|()| self.engine.play())
        {
            tracing::warn!(%error, queue_index = index, "Could not play queue entry");
            self.toast_manager
                .add_toast(adw::Toast::new("Couldn't play queued track"));
        }
    }

    fn play_files_selection(
        &self,
        entries: Vec<(PathBuf, bool)>,
        folder_tracks: Arc<Vec<PathBuf>>,
    ) {
        if entries.len() == 1 {
            if let Some((path, is_directory)) = entries.first().cloned()
                && !is_directory
            {
                let playback_queue_context =
                    files_folder_track_index(folder_tracks.as_ref(), &path)
                        .map(|index| (Arc::clone(&folder_tracks), index));
                self.play_track_now(path, playback_queue_context, None);
            }
            return;
        }

        let track_paths = entries
            .iter()
            .filter(|(path, is_directory)| {
                !*is_directory && crate::library::scanner::is_audio_candidate(path)
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        if track_paths.is_empty() {
            return;
        }

        if let Err(error) = self
            .engine
            .set_queue_at(track_paths, 0)
            .and_then(|()| self.engine.play())
        {
            tracing::warn!(%error, "Could not play selected files");
        }
    }

    fn handle_external_files(&self, paths: Vec<PathBuf>, from_drop: bool) {
        if paths.is_empty() {
            return;
        }

        let receiver = match self.worker.submit(move |database| {
            let mut seen = std::collections::HashSet::new();
            let mut in_library = std::collections::HashSet::new();
            let mut scanned = Vec::new();
            let mut rejected = 0_usize;

            for path in paths {
                let path = match path.canonicalize() {
                    Ok(path) => path,
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "Could not resolve an opened audio file");
                        rejected += 1;
                        continue;
                    }
                };
                if !crate::library::scanner::is_audio_candidate(&path) {
                    rejected += 1;
                    continue;
                }
                if !seen.insert(path.clone()) {
                    continue;
                }

                if database.track_id_for_path(&path)?.is_some() {
                    in_library.insert(path.clone());
                }

                match crate::library::metadata::extract(&path) {
                    Ok(track) => scanned.push(track),
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "Could not read audio metadata; preserving file selection order");
                        scanned.push(crate::file_open::fallback_track(path));
                    }
                }
            }

            let ordered = crate::file_open::order_tracks(scanned);
            let ordered_paths = ordered
                .into_iter()
                .map(|track| track.path)
                .collect::<Vec<_>>();
            let new_paths = ordered_paths
                .iter()
                .filter(|path| !in_library.contains(*path))
                .cloned()
                .collect::<Vec<_>>();
            let existing_count = ordered_paths.len().saturating_sub(new_paths.len());
            Ok((ordered_paths, new_paths, existing_count, rejected))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not prepare opened audio files");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't open selected audio files"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| {
            let (tracks, new_paths, existing_count, rejected) = match result {
                Ok(prepared) => prepared,
                Err(error) => {
                    tracing::warn!(%error, "Could not inspect opened audio files");
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new("Couldn't inspect selected audio files"));
                    return;
                }
            };

            if tracks.is_empty() {
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("No supported audio files selected"));
                return;
            }

            if from_drop && !new_paths.is_empty() {
                services.present_drop_import_prompt(tracks, new_paths, existing_count, rejected);
            } else {
                services.start_external_playback(tracks);
                if rejected > 0 {
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new("Some selected files couldn't be opened"));
                }
            }
        });
    }

    fn present_drop_import_prompt(
        &self,
        tracks: Vec<PathBuf>,
        new_paths: Vec<PathBuf>,
        existing_count: usize,
        rejected_count: usize,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let description = if existing_count == 0 {
            format!(
                "{} dropped track(s) are not in Neyva Library. Add them to Library or play them without importing.",
                new_paths.len()
            )
        } else {
            format!(
                "{} dropped track(s) are already in Library and will not be duplicated. {} new track(s) can be imported, or you can play everything without importing.",
                existing_count,
                new_paths.len()
            )
        };

        let dialog =
            adw::AlertDialog::new(Some("Add dropped tracks to Library?"), Some(&description));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("play", "Play Only");
        dialog.add_response("add", "Add to Library & Play");
        dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("play"));
        dialog.set_close_response("cancel");

        let services = self.clone();
        let tracks = Rc::new(tracks);
        let new_paths = Rc::new(new_paths);
        dialog.connect_response(None, move |_, response| match response {
            "play" => {
                services.start_external_playback(tracks.as_ref().clone());
                if rejected_count > 0 {
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new("Some dropped files couldn't be opened"));
                }
            }
            "add" => services.import_and_play_external_tracks(
                tracks.as_ref().clone(),
                new_paths.as_ref().clone(),
                rejected_count,
            ),
            _ => {}
        });
        dialog.present(Some(&window));
    }

    fn import_and_play_external_tracks(
        &self,
        tracks: Vec<PathBuf>,
        new_paths: Vec<PathBuf>,
        rejected_count: usize,
    ) {
        let receiver = match self.worker.submit({
            let requested_paths = tracks.clone();
            move |database| {
                let new_paths = new_paths.into_iter().collect::<HashSet<_>>();
                let mut added = 0_usize;
                let mut failed = 0_usize;
                for path in requested_paths {
                    match database.track_id_for_path(&path) {
                        Ok(Some(_)) => {
                            if let Err(error) =
                                crate::library::scanner::register_standalone_library_track(
                                    database, &path,
                                )
                            {
                                tracing::warn!(
                                    path = %path.display(),
                                    %error,
                                    "Could not register a dropped Library track"
                                );
                                failed += 1;
                            }
                            continue;
                        }
                        Ok(None) if new_paths.contains(&path) => {}
                        Ok(None) => continue,
                        Err(error) => {
                            tracing::warn!(
                                path = %path.display(),
                                %error,
                                "Could not check an imported track"
                            );
                            failed += 1;
                            continue;
                        }
                    }

                    match crate::library::scanner::add_track_to_library(database, &path) {
                        Ok(true) => added += 1,
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(
                                path = %path.display(),
                                %error,
                                "Could not add a dropped track to Library"
                            );
                            failed += 1;
                        }
                    }
                }
                Ok((added, failed))
            }
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule dropped track import");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't add tracks to Library"));
                self.start_external_playback(tracks);
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((added, failed)) => {
                tracing::info!(
                    added,
                    failed = failed.saturating_add(rejected_count),
                    "Dropped audio files processed"
                );
                services.refresh_library_views();
                services.refresh_files();
                if let Err(error) = services.library_monitor.refresh_standalone_files() {
                    tracing::warn!(
                        %error,
                        "Could not refresh standalone track monitoring after import"
                    );
                }
                services.start_external_playback(tracks);
                let message = if failed > 0 && rejected_count > 0 {
                    "Some files couldn't be imported"
                } else if rejected_count > 0 {
                    "Some dropped files couldn't be opened"
                } else if failed > 0 {
                    "Some tracks couldn't be added"
                } else if added > 0 {
                    "Added to Library"
                } else {
                    "No new tracks added"
                };
                services.toast_manager.add_toast(adw::Toast::new(message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not finish dropped track import");
                services.start_external_playback(tracks);
                let message = if rejected_count > 0 {
                    "Some files couldn't be imported"
                } else {
                    "Couldn't add tracks to Library"
                };
                services.toast_manager.add_toast(adw::Toast::new(message));
            }
        });
    }

    fn start_external_playback(&self, tracks: Vec<PathBuf>) {
        if let Err(error) = self
            .engine
            .set_queue(tracks)
            .and_then(|()| self.engine.play())
        {
            tracing::warn!(%error, "Could not start playback for opened files");
            self.toast_manager
                .add_toast(adw::Toast::new("Couldn't start playback"));
        }
    }

    fn refresh_library_views(&self) {
        self.refresh_library_views_with_options(true, true, true);
    }

    fn refresh_library_count_subtitles(&self) {
        let receiver = match self.worker.submit(|database| {
            let (tracks, artists, albums, genres) = database.library_counts()?;
            let favorites = database
                .list_playlists()?
                .into_iter()
                .find(|playlist| playlist.name.eq_ignore_ascii_case(FAVORITES_PLAYLIST))
                .map(|playlist| playlist.track_count)
                .unwrap_or_default();
            Ok((tracks, artists, albums, genres, favorites))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule library count refresh");
                return;
            }
        };

        let subtitles = self.page_count_subtitles.clone();
        receive_result(receiver, move |result| match result {
            Ok((tracks, artists, albums, genres, favorites)) => {
                set_track_count_subtitle(&subtitles.tracks, tracks);
                set_track_count_subtitle(&subtitles.favorites, favorites);
                set_item_count_subtitle(&subtitles.albums, albums, "album", "albums");
                set_item_count_subtitle(&subtitles.artists, artists, "artist", "artists");
                set_item_count_subtitle(&subtitles.genres, genres, "genre", "genres");
            }
            Err(error) => tracing::warn!(%error, "Could not refresh library counts"),
        });
    }

    fn refresh_library_views_with_options(
        &self,
        update_favorites_model: bool,
        update_playlist_detail: bool,
        update_playlist_model: bool,
    ) {
        refresh_all_library_views_with_options(
            &self.worker,
            LibraryViewModels {
                track_model: &self.track_model,
                track_state: &self.track_state,
                album_pager: &self.album_pager,
                artist_pager: &self.artist_pager,
                genre_pager: &self.genre_pager,
                playlist_model: &self.playlist_model,
                favorites_pager: &self.favorites_pager,
            },
            update_favorites_model,
            update_playlist_model,
        );
        self.refresh_library_count_subtitles();
        if update_playlist_detail {
            self.refresh_playlist_detail_view();
        }
        if let Err(error) = self.album_detail_pager.refresh() {
            tracing::warn!(%error, "Could not schedule album detail refresh");
        }
        if let Err(error) = self.artist_detail_pager.refresh() {
            tracing::warn!(%error, "Could not schedule artist detail refresh");
        }
        if let Err(error) = self.genre_detail_pager.refresh() {
            tracing::warn!(%error, "Could not schedule genre detail refresh");
        }
    }

    fn refresh_track_row_memberships(&self, track_ids: impl IntoIterator<Item = i64>) {
        let track_ids = track_ids.into_iter().collect::<HashSet<_>>();
        if track_ids.is_empty() {
            return;
        }

        let receiver = match self.worker.submit(move |database| {
            let mut memberships = HashMap::with_capacity(track_ids.len());
            for track_id in track_ids {
                let Some(track) = database.track_by_id(track_id)? else {
                    continue;
                };
                let mut favorite = false;
                let mut playlists = Vec::new();
                for (playlist_id, name) in database.playlists_for_track(track_id)? {
                    if name.eq_ignore_ascii_case(FAVORITES_PLAYLIST) {
                        favorite = true;
                    } else {
                        playlists.push((playlist_id, name));
                    }
                }
                memberships.insert(
                    track.file_path,
                    VisibleTrackRowMembership {
                        track_id,
                        favorite,
                        playlists,
                    },
                );
            }
            Ok(memberships)
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule visible track-row membership refresh");
                return;
            }
        };

        let window = self.window.clone();
        let playlist_detail_id = Rc::clone(&self.playlist_detail_id);
        receive_result(receiver, move |result| match result {
            Ok(memberships) => {
                if let Some(window) = window.upgrade() {
                    let root: gtk::Widget = window.upcast();
                    refresh_visible_track_row_memberships(
                        &root,
                        &memberships,
                        playlist_detail_id.get(),
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not refresh visible track-row memberships");
            }
        });
    }

    fn refresh_favorite_tracks(&self, playlist_id: i64, tracks: Vec<LibraryTrack>) {
        self.refresh_track_row_memberships(tracks.iter().map(|track| track.id));
        if self.favorites_id.get() == Some(playlist_id) {
            self.favorites_pager.update_memberships(playlist_id, tracks);
            self.refresh_library_count_subtitles();
        }
    }

    fn refresh_playlist_detail_tracks(&self, playlist_id: i64, tracks: Vec<LibraryTrack>) {
        self.refresh_track_row_memberships(tracks.iter().map(|track| track.id));
        if self.playlist_detail_id.get() == Some(playlist_id) {
            self.playlist_detail_pager
                .update_memberships(playlist_id, tracks);
        }
    }

    fn update_playlist_track_membership(
        &self,
        playlist_id: i64,
        track_id: i64,
        is_member: bool,
        track: Option<LibraryTrack>,
    ) {
        self.refresh_track_row_memberships([track_id]);
        if self.favorites_id.get() == Some(playlist_id) {
            self.favorites_pager
                .update_membership(playlist_id, track_id, is_member, track.clone());
            self.refresh_library_count_subtitles();
        }
        if self.playlist_detail_id.get() == Some(playlist_id) {
            self.playlist_detail_pager
                .update_membership(playlist_id, track_id, is_member, track);
        }
    }

    fn move_playlist_detail_track(&self, playlist_id: i64, track_id: i64, move_up: bool) {
        if self.playlist_detail_id.get() != Some(playlist_id) {
            return;
        }
        if !move_playlist_track_model_entry(
            &self.playlist_detail_model,
            playlist_id,
            track_id,
            move_up,
        ) {
            self.refresh_playlist_detail_view();
        }
    }

    fn refresh_playlist_membership(&self, playlist_id: i64) {
        if self.favorites_id.get() != Some(playlist_id)
            && let Err(error) =
                refresh_playlist_summary(&self.worker, &self.playlist_model, playlist_id)
        {
            tracing::warn!(%error, playlist_id, "Could not schedule playlist summary refresh");
        }
    }

    fn refresh_library(&self) {
        let receiver = match self.library_monitor.refresh() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule incremental library refresh");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't refresh Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(summary) => {
                if summary.indexed > 0 || summary.removed > 0 {
                    services.refresh_library_views();
                }
                services.refresh_files();

                let message = if summary.indexed == 0 && summary.removed == 0 && summary.failed == 0
                {
                    "Library is up to date".to_owned()
                } else {
                    format!(
                        "Library: {} added · {} removed · {} failed",
                        summary.indexed, summary.removed, summary.failed
                    )
                };
                services
                    .toast_manager
                    .add_toast(adw::Toast::new(message.as_str()));
            }
            Err(error) => {
                tracing::warn!(%error, "Incremental library refresh failed");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't refresh Library"));
            }
        });
    }

    fn open_collection_detail(&self, kind: ContextCollectionKind, collection_id: i64) {
        let model = match kind {
            ContextCollectionKind::Album => &self.album_model,
            ContextCollectionKind::Artist => &self.artist_model,
            ContextCollectionKind::Genre => &self.genre_model,
        };
        let (name, subtitle) = collection_metadata(model, collection_id, kind);
        let navigation_changed = self.navigation_changed.clone();
        let toasts = self.toast_manager.clone();

        match kind {
            ContextCollectionKind::Album => {
                self.album_detail_pager.entity_id.set(Some(collection_id));
                if let Some(title) = self.album_detail_title.upgrade() {
                    title.set_text(&name);
                }
                if let Some(subtitle_label) = self.album_detail_subtitle.upgrade() {
                    set_optional_subtitle(&subtitle_label, &subtitle);
                }
                let stack = self.album_navigation_stack.upgrade();
                if let Err(error) = self
                    .album_detail_pager
                    .refresh_with_completion(move |loaded| {
                        if loaded {
                            if let Some(stack) = stack {
                                stack.set_visible_child_name("detail");
                            }
                            navigation_changed();
                        } else {
                            toasts.add_toast(adw::Toast::new("Couldn't load album tracks"));
                        }
                    })
                {
                    tracing::warn!(%error, collection_id, "Could not schedule album detail query");
                }
            }
            ContextCollectionKind::Artist => {
                self.artist_detail_pager.entity_id.set(Some(collection_id));
                if let Some(title) = self.artist_detail_title.upgrade() {
                    title.set_text(&name);
                }
                if let Some(subtitle_label) = self.artist_detail_subtitle.upgrade() {
                    set_optional_subtitle(&subtitle_label, &subtitle);
                }
                let stack = self.artist_navigation_stack.upgrade();
                if let Err(error) =
                    self.artist_detail_pager
                        .refresh_with_completion(move |loaded| {
                            if loaded {
                                if let Some(stack) = stack {
                                    stack.set_visible_child_name("detail");
                                }
                                navigation_changed();
                            } else {
                                toasts.add_toast(adw::Toast::new("Couldn't load artist tracks"));
                            }
                        })
                {
                    tracing::warn!(%error, collection_id, "Could not schedule artist detail query");
                }
            }
            ContextCollectionKind::Genre => {
                self.genre_detail_pager.entity_id.set(Some(collection_id));
                if let Some(title) = self.genre_detail_title.upgrade() {
                    title.set_text(&name);
                }
                if let Some(subtitle_label) = self.genre_detail_subtitle.upgrade() {
                    set_optional_subtitle(&subtitle_label, &subtitle);
                }
                let stack = self.genre_navigation_stack.upgrade();
                if let Err(error) = self
                    .genre_detail_pager
                    .refresh_with_completion(move |loaded| {
                        if loaded {
                            if let Some(stack) = stack {
                                stack.set_visible_child_name("detail");
                            }
                            navigation_changed();
                        } else {
                            toasts.add_toast(adw::Toast::new("Couldn't load genre tracks"));
                        }
                    })
                {
                    tracing::warn!(%error, collection_id, "Could not schedule genre detail query");
                }
            }
        }
    }

    fn update_renamed_playlist(&self, playlist_id: i64, name: &str) {
        update_playlist_model_entry(&self.playlist_model, playlist_id, name);
        if self.playlist_detail_id.get() == Some(playlist_id)
            && let Some(title) = self.playlist_detail_title.upgrade()
        {
            title.set_text(name);
        }
    }

    fn refresh_playlist_detail_view(&self) {
        self.playlist_detail_pager.refresh();
    }

    fn refresh_files(&self) {
        let location = self.files_current_location.borrow().clone();
        let refresh = self.files_refresh_slot.borrow().as_ref().cloned();
        if let Some(refresh) = refresh {
            refresh(location);
        }
    }

    fn refresh_folder_preferences(&self, folders: &[PathBuf]) {
        if let Some(row) = self.library_folders_row.upgrade() {
            row.set_subtitle(&music_folder_summary(folders));
        }
        if let (Some(rows), Some(remove_slot)) = (
            self.library_folders_list.upgrade(),
            self.remove_music_folder_callback.upgrade(),
        ) {
            rebuild_music_folder_rows(&rows, folders, &remove_slot);
        }
    }

    fn show_path_in_files(&self, path: PathBuf) {
        let folder = if path.is_dir() {
            path
        } else {
            path.parent().map(Path::to_path_buf).unwrap_or(path)
        };
        if let Some(content_stack) = self.content_stack.upgrade() {
            content_stack.set_visible_child_name("library");
        }
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible_child_name("files");
        }
        if let Some(split) = self.split.upgrade()
            && split.is_collapsed()
        {
            split.set_show_sidebar(false);
        }
        if let Some(refresh) = self.files_refresh_slot.borrow().as_ref().cloned() {
            refresh(Some(folder));
        }
    }

    fn open_path_in_file_manager(&self, path: PathBuf) {
        let uri = gtk::gio::File::for_path(&path).uri();
        let toasts = self.toast_manager.clone();
        gtk::gio::AppInfo::launch_default_for_uri_async(
            uri.as_str(),
            None::<&gtk::gio::AppLaunchContext>,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                if let Err(error) = result {
                    tracing::warn!(%error, "Could not open path in the file manager");
                    toasts.add_toast(adw::Toast::new("Couldn't open File Manager"));
                }
            },
        );
    }

    fn open_file_in_file_manager(&self, path: PathBuf) {
        let file = gtk::gio::File::for_path(&path);
        let launcher = gtk::FileLauncher::new(Some(&file));
        let window = self.window.upgrade();
        let toasts = self.toast_manager.clone();
        launcher.open_containing_folder(
            window.as_ref(),
            None::<&gtk::gio::Cancellable>,
            move |result| {
                if let Err(error) = result {
                    tracing::warn!(%error, path = %path.display(), "Could not reveal track in the file manager");
                    toasts.add_toast(adw::Toast::new("Couldn't open File Manager"));
                }
            },
        );
    }

    fn copy_path(&self, path: PathBuf) {
        if let Some(display) = gtk::gdk::Display::default() {
            display
                .clipboard()
                .set_text(path.to_string_lossy().as_ref());
            self.toast_manager.add_toast(adw::Toast::new("Path copied"));
        }
    }

    fn show_track_target_menu(
        &self,
        track_id: i64,
        playback_page: Option<(TrackPageKind, i64)>,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
    ) {
        let receiver = match self
            .worker
            .submit(move |database| database.track_path_by_id(track_id))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, track_id, "Could not load track for context menu");
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(Some(path)) => services.show_track_menu(
                path,
                anchor,
                x,
                y,
                TrackMenuOptions {
                    playback_page,
                    ..Default::default()
                },
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not load track for context menu"),
        });
    }

    fn show_target(&self, target: ContextMenuTarget, anchor: gtk::Widget, x: f64, y: f64) {
        match target {
            ContextMenuTarget::TrackId(track_id) => {
                self.show_track_target_menu(track_id, None, anchor, x, y);
            }
            ContextMenuTarget::TrackPage { kind, track_id } => {
                self.show_track_target_menu(track_id, Some((kind, track_id)), anchor, x, y);
            }
            ContextMenuTarget::Album(album_id) => {
                self.show_collection_menu(ContextCollectionKind::Album, album_id, anchor, x, y);
            }
            ContextMenuTarget::Artist(artist_id) => {
                self.show_collection_menu(ContextCollectionKind::Artist, artist_id, anchor, x, y);
            }
            ContextMenuTarget::Genre(genre_id) => {
                self.show_collection_menu(ContextCollectionKind::Genre, genre_id, anchor, x, y);
            }
            ContextMenuTarget::Playlist(playlist_id) => {
                self.show_playlist_menu(playlist_id, anchor, x, y);
            }
            ContextMenuTarget::PlaylistTrack {
                playlist_id,
                track_id,
            } => {
                self.show_playlist_track_menu(playlist_id, track_id, anchor, x, y);
            }
            ContextMenuTarget::QueueIndex(index) => {
                let snapshot = match self.engine.snapshot() {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        tracing::warn!(%error, "Could not read queue for context menu");
                        return;
                    }
                };
                let queue = Arc::clone(&snapshot.queue_tracks);
                let Some(path) = queue.get(index).cloned() else {
                    return;
                };
                self.show_track_menu(
                    path,
                    anchor,
                    x,
                    y,
                    TrackMenuOptions {
                        queue_context: Some((queue, index)),
                        queue_entry: true,
                        ..Default::default()
                    },
                );
            }
            ContextMenuTarget::StorageDevice {
                volume,
                mount,
                path,
            } => {
                self.show_storage_device_menu(volume, mount, path, anchor, x, y);
            }
            ContextMenuTarget::FilesSelection {
                selected,
                folder_tracks,
            } => {
                self.show_files_selection_menu(selected, folder_tracks, anchor, x, y);
            }
            ContextMenuTarget::CurrentTrack => {
                let snapshot = match self.engine.snapshot() {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        tracing::warn!(%error, "Could not read current track for context menu");
                        self.show_background_menu(anchor, x, y);
                        return;
                    }
                };
                let Some(path) = snapshot.current_track else {
                    self.show_background_menu(anchor, x, y);
                    return;
                };
                let queue = Arc::clone(&snapshot.queue_tracks);
                let queue_context = match snapshot.queue_index {
                    Some(index) if queue.get(index) == Some(&path) => Some((queue, index)),
                    _ => None,
                };
                let resume_track_path = Some(path.clone());
                let restore_lyrics_on_close = anchor.has_css_class("now-playing-page");
                self.show_track_menu(
                    path,
                    anchor,
                    x,
                    y,
                    TrackMenuOptions {
                        queue_context: queue_context.clone(),
                        playback_queue_context: queue_context,
                        resume_track_path,
                        restore_lyrics_on_close,
                        ..Default::default()
                    },
                );
            }
            ContextMenuTarget::Background => self.show_background_menu(anchor, x, y),
        }
    }

    fn show_track_menu(
        &self,
        path: PathBuf,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
        options: TrackMenuOptions,
    ) {
        let TrackMenuOptions {
            queue_context,
            playback_queue_context,
            resume_track_path,
            restore_lyrics_on_close,
            queue_entry,
            playback_page,
        } = options;
        let state_path = path.clone();
        let receiver = match self.worker.submit(move |database| {
            let path = state_path.canonicalize()?;
            let track_id = database.track_id_for_path(&path)?;
            let is_favorite = match track_id {
                Some(track_id) => database.track_in_named_playlist(FAVORITES_PLAYLIST, track_id)?,
                None => false,
            };
            Ok((path, track_id, is_favorite))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not load track context state");
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| {
            let (path, track_id, in_favorites) = match result {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(%error, "Could not load track context state");
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new("Couldn't load track actions"));
                    return;
                }
            };
            let in_library = track_id.is_some();
            let queue_entry_path = queue_context
                .as_ref()
                .and_then(|(queue, index)| queue.get(*index))
                .cloned()
                .unwrap_or_else(|| path.clone());

            let mut items = Vec::new();
            if queue_entry {
                if let Some((queue_snapshot, index)) = queue_context.as_ref() {
                    let play_services = services.clone();
                    let play_path = queue_entry_path.clone();
                    let play_queue_snapshot = Arc::clone(queue_snapshot);
                    let play_index = *index;
                    items.push(
                        ContextMenuItem::new("Play This Entry", move || {
                            play_services.play_queue_entry(
                                Some(Arc::clone(&play_queue_snapshot)),
                                play_index,
                                play_path.clone(),
                                "Queue changed. Reopen the menu.",
                            );
                        })
                        .in_section(0),
                    );

                    let remove_engine = Rc::clone(&services.engine);
                    let remove_toasts = services.toast_manager.clone();
                    let remove_path = queue_entry_path.clone();
                    let remove_queue_snapshot = Arc::clone(queue_snapshot);
                    let remove_index = *index;
                    items.push(
                        ContextMenuItem::new("Remove from Queue", move || {
                            match remove_engine.snapshot() {
                                Ok(snapshot)
                                    if Arc::ptr_eq(
                                        &snapshot.queue_tracks,
                                        &remove_queue_snapshot,
                                    ) && snapshot.queue_tracks.get(remove_index)
                                        == Some(&remove_path) =>
                                {
                                    match remove_engine.remove_from_queue_at(remove_index) {
                                        Ok(()) => remove_toasts
                                            .add_toast(adw::Toast::new("Removed from queue")),
                                        Err(error) => {
                                            tracing::warn!(
                                                %error,
                                                queue_index = remove_index,
                                                "Could not remove queue entry"
                                            );
                                            remove_toasts.add_toast(adw::Toast::new(
                                                "Couldn't remove from queue",
                                            ));
                                        }
                                    }
                                }
                                Ok(_) => remove_toasts
                                    .add_toast(adw::Toast::new("Queue changed. Reopen the menu.")),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not read queue before removal");
                                    remove_toasts
                                        .add_toast(adw::Toast::new("Couldn't remove from queue"));
                                }
                            }
                        })
                        .in_section(1),
                    );
                }
            } else {
                let play_services = services.clone();
                let play_path = path.clone();
                let play_queue_context = playback_queue_context.clone();
                let play_resume_track_path = resume_track_path.clone();
                items.push(
                    ContextMenuItem::new("Play Now", move || {
                        if let Some((kind, track_id)) = playback_page {
                            play_services.play_track_page_target(kind, track_id);
                        } else {
                            play_services.play_track_now(
                                play_path.clone(),
                                play_queue_context.clone(),
                                play_resume_track_path.clone(),
                            );
                        }
                    })
                    .in_section(0),
                );

                if let Some(item) = services.queue_context_menu_item(
                    vec![path.clone()],
                    "Added to queue",
                    "Removed from queue",
                    1,
                ) {
                    items.push(item);
                }
            }

            let favorite_services = services.clone();
            let favorite_path = path.clone();
            items.push(
                ContextMenuItem::new(
                    if in_favorites {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    },
                    move || {
                        favorite_services.toggle_favorite(
                            favorite_path.clone(),
                            !in_favorites,
                            None,
                            None,
                            None,
                        )
                    },
                )
                .in_section(2),
            );

            let playlist_services = services.clone();
            let playlist_path = path.clone();
            items.push(
                ContextMenuItem::new("Manage Playlists…", move || {
                    playlist_services.manage_track_playlists(playlist_path.clone());
                })
                .in_section(3),
            );

            let library_services = services.clone();
            let library_path = path.clone();
            items.push(
                ContextMenuItem::new(
                    if in_library {
                        "Remove from Library"
                    } else {
                        "Add to Library"
                    },
                    move || {
                        library_services.set_track_library_state(library_path.clone(), !in_library)
                    },
                )
                .in_section(4),
            );

            let file_manager_services = services.clone();
            let file_manager_path = path.clone();
            items.push(
                ContextMenuItem::new("Open in File Manager", move || {
                    file_manager_services.open_file_in_file_manager(file_manager_path.clone());
                })
                .in_section(4),
            );

            let copy_services = services.clone();
            let copy_path = path.clone();
            items.push(
                ContextMenuItem::new("Copy File Path", move || {
                    copy_services.copy_path(copy_path.clone());
                })
                .in_section(5),
            );

            let on_closed = restore_lyrics_on_close.then(|| {
                let lyrics_scroll = services.lyrics_scroll.clone();
                Rc::new(move || {
                    let Some(scroll) = lyrics_scroll.upgrade() else {
                        return;
                    };
                    let position = scroll.vadjustment().value();
                    gtk::glib::idle_add_local_once(move || {
                        let adjustment = scroll.vadjustment();
                        let maximum =
                            (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
                        adjustment.set_value(position.clamp(adjustment.lower(), maximum));
                    });
                }) as Rc<dyn Fn()>
            });
            show_context_menu_with_closed(&anchor, x, y, items, on_closed);
        });
    }

    fn show_collection_menu(
        &self,
        kind: ContextCollectionKind,
        collection_id: i64,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
    ) {
        let load_failure_message = match kind {
            ContextCollectionKind::Album => "Couldn't load album",
            ContextCollectionKind::Artist => "Couldn't load artist",
            ContextCollectionKind::Genre => "Couldn't load genre",
        };
        let receiver = match self.worker.submit(move |database| match kind {
            ContextCollectionKind::Album => database.track_paths_by_album(collection_id),
            ContextCollectionKind::Artist => database.track_paths_by_artist(collection_id),
            ContextCollectionKind::Genre => database.track_paths_by_genre(collection_id),
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    collection_id,
                    "Could not schedule collection context menu"
                );
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| {
            let paths = match result {
                Ok(paths) => paths,
                Err(error) => {
                    tracing::warn!(%error, collection_id, "Could not load collection tracks");
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new(load_failure_message));
                    return;
                }
            };
            let mut items = Vec::new();

            let open_services = services.clone();
            items.push(
                ContextMenuItem::new("Open", move || {
                    open_services.open_collection_detail(kind, collection_id);
                })
                .in_section(0),
            );

            let play_services = services.clone();
            items.push(
                ContextMenuItem::new("Play", move || {
                    play_services.run_collection_queue_action(kind, collection_id);
                })
                .in_section(1),
            );

            let (added_message, removed_message) = match kind {
                ContextCollectionKind::Album => (
                    "Album tracks added to queue",
                    "Album tracks removed from queue",
                ),
                ContextCollectionKind::Artist => (
                    "Artist tracks added to queue",
                    "Artist tracks removed from queue",
                ),
                ContextCollectionKind::Genre => (
                    "Genre tracks added to queue",
                    "Genre tracks removed from queue",
                ),
            };
            if let Some(item) =
                services.queue_context_menu_item(paths, added_message, removed_message, 2)
            {
                items.push(item);
            }

            show_context_menu(&anchor, x, y, items);
        });
    }

    fn run_collection_queue_action(&self, kind: ContextCollectionKind, collection_id: i64) {
        let (empty_message, playing_message, failure_message, load_failure_message) = match kind {
            ContextCollectionKind::Album => (
                "Album is empty",
                "Playing album",
                "Couldn't play album",
                "Couldn't load album",
            ),
            ContextCollectionKind::Artist => (
                "Artist has no tracks",
                "Playing artist",
                "Couldn't play artist",
                "Couldn't load artist",
            ),
            ContextCollectionKind::Genre => (
                "Genre has no tracks",
                "Playing genre",
                "Couldn't play genre",
                "Couldn't load genre",
            ),
        };
        let receiver = match self.worker.submit(move |database| match kind {
            ContextCollectionKind::Album => database.track_paths_by_album(collection_id),
            ContextCollectionKind::Artist => database.track_paths_by_artist(collection_id),
            ContextCollectionKind::Genre => database.track_paths_by_genre(collection_id),
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    collection_id,
                    "Could not schedule collection playback"
                );
                self.toast_manager
                    .add_toast(adw::Toast::new(load_failure_message));
                return;
            }
        };
        let engine = Rc::clone(&self.engine);
        let toasts = self.toast_manager.clone();
        receive_result(receiver, move |result| match result {
            Ok(paths) if paths.is_empty() => {
                toasts.add_toast(adw::Toast::new(empty_message));
            }
            Ok(paths) => match engine.set_queue_at(paths, 0).and_then(|()| engine.play()) {
                Ok(()) => toasts.add_toast(adw::Toast::new(playing_message)),
                Err(error) => {
                    tracing::warn!(%error, collection_id, "Could not play collection");
                    toasts.add_toast(adw::Toast::new(failure_message));
                }
            },
            Err(error) => {
                tracing::warn!(%error, collection_id, "Could not load collection tracks");
                toasts.add_toast(adw::Toast::new(load_failure_message));
            }
        });
    }

    fn show_playlist_menu(&self, playlist_id: i64, anchor: gtk::Widget, x: f64, y: f64) {
        let receiver = match self.worker.submit(move |database| {
            let Some((name, has_tracks)) = database.playlist_menu_info(playlist_id)? else {
                return Ok(None);
            };
            let paths = if has_tracks {
                database.playlist_track_paths(playlist_id)?
            } else {
                Vec::new()
            };
            Ok(Some((name, paths)))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule playlist menu");
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| {
            let (playlist_name, track_paths) = match result {
                Ok(Some((name, paths))) if !name.eq_ignore_ascii_case(FAVORITES_PLAYLIST) => {
                    (name, paths)
                }
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(%error, playlist_id, "Could not load playlist menu");
                    return;
                }
            };

            let mut items = Vec::new();
            if !track_paths.is_empty() {
                let play_services = services.clone();
                items.push(
                    ContextMenuItem::new("Play Playlist", move || {
                        play_services.run_playlist_queue_action(playlist_id, None);
                    })
                    .in_section(0),
                );

                if let Some(item) = services.queue_context_menu_item(
                    track_paths,
                    "Playlist added to queue",
                    "Playlist removed from queue",
                    1,
                ) {
                    items.push(item);
                }
            }

            let rename_services = services.clone();
            let rename_name = playlist_name.clone();
            items.push(
                ContextMenuItem::new("Rename", move || {
                    rename_services.present_rename_playlist(playlist_id, rename_name.clone());
                })
                .in_section(2),
            );
            let delete_services = services.clone();
            let delete_name = playlist_name.clone();
            items.push(
                ContextMenuItem::new("Delete", move || {
                    delete_services.confirm_delete_playlist(playlist_id, delete_name.clone());
                })
                .in_section(3),
            );
            show_context_menu(&anchor, x, y, items);
        });
    }

    fn run_playlist_queue_action(&self, playlist_id: i64, start_track_id: Option<i64>) {
        let show_success_toast = should_show_playlist_playback_success_toast(start_track_id);
        let receiver = match self.worker.submit(move |database| {
            let paths = database.playlist_track_paths(playlist_id)?;
            let start_index = match start_track_id {
                Some(track_id) => database
                    .playlist_track_position(playlist_id, track_id)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("The selected track is no longer in the playlist")
                    })?,
                None => 0,
            };
            Ok((paths, start_index))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule playlist playback");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't load playlist"));
                return;
            }
        };
        let engine = Rc::clone(&self.engine);
        let toasts = self.toast_manager.clone();
        receive_result(receiver, move |result| match result {
            Ok((paths, _)) if paths.is_empty() => {
                toasts.add_toast(adw::Toast::new("Playlist is empty"));
            }
            Ok((paths, start_index)) => {
                let start_index = start_index.min(paths.len().saturating_sub(1));
                match engine
                    .set_playlist_queue_at(paths, start_index)
                    .and_then(|()| engine.play())
                {
                    Ok(()) if show_success_toast => {
                        toasts.add_toast(adw::Toast::new("Playing playlist"));
                    }
                    Ok(()) => {}
                    Err(error) => {
                        tracing::warn!(%error, playlist_id, "Could not play playlist");
                        toasts.add_toast(adw::Toast::new("Couldn't play playlist"));
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not load playlist tracks");
                toasts.add_toast(adw::Toast::new("Couldn't load playlist"));
            }
        });
    }

    fn present_rename_playlist(&self, playlist_id: i64, current_name: String) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Rename playlist");
        dialog.set_content_width(380);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        body.set_margin_top(24);
        body.set_margin_bottom(24);
        body.set_margin_start(24);
        body.set_margin_end(24);

        let entry = gtk::Entry::new();
        entry.set_text(&current_name);
        entry.set_activates_default(true);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        actions.append(&cancel);
        actions.append(&save);
        body.append(&entry);
        body.append(&actions);
        dialog.set_child(Some(&body));
        dialog.set_default_widget(Some(&save));
        dialog.set_focus(Some(&entry));

        let dialog_for_cancel = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog_for_cancel.close();
        });

        let worker = Rc::clone(&self.worker);
        let services = self.clone();
        let dialog_for_save = dialog.clone();
        save.connect_clicked(move |_| {
            let name = entry.text().trim().to_owned();
            if name.is_empty() {
                entry.add_css_class("error");
                return;
            }
            entry.remove_css_class("error");
            let display_name = name.clone();
            let receiver =
                match worker.submit(move |database| database.rename_playlist(playlist_id, &name)) {
                    Ok(receiver) => receiver,
                    Err(error) => {
                        tracing::warn!(%error, playlist_id, "Could not schedule playlist rename");
                        entry.add_css_class("error");
                        return;
                    }
                };
            let services_after = services.clone();
            let dialog_after = dialog_for_save.clone();
            let entry_after = entry.clone();
            receive_result(receiver, move |result| match result {
                Ok(()) => {
                    tracing::info!(action = "rename", changed = true, "Playlist updated");
                    services_after.update_renamed_playlist(playlist_id, &display_name);
                    dialog_after.close();
                    services_after
                        .toast_manager
                        .add_toast(adw::Toast::new("Playlist renamed"));
                }
                Err(error) => {
                    tracing::warn!(%error, playlist_id, "Could not rename playlist");
                    entry_after.add_css_class("error");
                    services_after
                        .toast_manager
                        .add_toast(adw::Toast::new("Couldn't rename playlist"));
                }
            });
        });
        if let Some(window) = self.window.upgrade() {
            dialog.present(Some(&window));
        }
    }

    fn confirm_delete_playlist(&self, playlist_id: i64, playlist_name: String) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Delete playlist?");
        dialog.set_content_width(400);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        body.set_margin_top(24);
        body.set_margin_bottom(24);
        body.set_margin_start(24);
        body.set_margin_end(24);
        let message = gtk::Label::new(Some(&format!(
            "Delete \"{playlist_name}\" and its saved track list? Your music files will not be deleted."
        )));
        configure_wrapped_label(&message);
        message.set_xalign(0.0);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let delete = gtk::Button::with_label("Delete playlist");
        delete.add_css_class("destructive-action");
        actions.append(&cancel);
        actions.append(&delete);
        body.append(&message);
        body.append(&actions);
        dialog.set_child(Some(&body));

        let dialog_for_cancel = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog_for_cancel.close();
        });

        let worker = Rc::clone(&self.worker);
        let services = self.clone();
        let dialog_for_delete = dialog.clone();
        delete.connect_clicked(move |_| {
            let receiver =
                match worker.submit(move |database| database.delete_playlist(playlist_id)) {
                    Ok(receiver) => receiver,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            playlist_id,
                            "Could not schedule playlist deletion"
                        );
                        return;
                    }
                };
            let services_after = services.clone();
            let dialog_after = dialog_for_delete.clone();
            receive_result(receiver, move |result| match result {
                Ok(true) => {
                    tracing::info!(action = "delete", changed = true, "Playlist updated");
                    remove_model_entry_by_key(
                        &services_after.playlist_model,
                        &playlist_id.to_string(),
                    );
                    if services_after.playlist_detail_id.get() == Some(playlist_id) {
                        services_after.playlist_detail_id.set(None);
                        services_after.refresh_playlist_detail_view();
                        if let Some(stack) = services_after.playlist_navigation_stack.upgrade() {
                            stack.set_visible_child_name("playlists");
                        }
                        (services_after.navigation_changed)();
                    }
                    dialog_after.close();
                    services_after
                        .toast_manager
                        .add_toast(adw::Toast::new("Playlist deleted"));
                }
                Ok(false) => {
                    dialog_after.close();
                    services_after
                        .toast_manager
                        .add_toast(adw::Toast::new("Playlist no longer exists"));
                }
                Err(error) => {
                    tracing::warn!(%error, playlist_id, "Could not delete playlist");
                    services_after
                        .toast_manager
                        .add_toast(adw::Toast::new("Couldn't delete playlist"));
                }
            });
        });
        if let Some(window) = self.window.upgrade() {
            dialog.present(Some(&window));
        }
    }

    fn show_playlist_track_menu(
        &self,
        playlist_id: i64,
        track_id: i64,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
    ) {
        let receiver = match self
            .worker
            .submit(move |database| database.playlist_track_context(playlist_id, track_id))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    playlist_id,
                    track_id,
                    "Could not schedule playlist track menu"
                );
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| {
            let (has_previous, has_next, path) = match result {
                Ok(Some(context)) => context,
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        playlist_id,
                        track_id,
                        "Could not load playlist track menu"
                    );
                    return;
                }
            };
            let mut items = Vec::new();

            let play_services = services.clone();
            items.push(
                ContextMenuItem::new("Play", move || {
                    play_services.run_playlist_queue_action(playlist_id, Some(track_id));
                })
                .in_section(0),
            );

            if let Some(item) = services.queue_context_menu_item(
                vec![path.clone()],
                "Added to queue",
                "Removed from queue",
                1,
            ) {
                items.push(item);
            }

            if has_previous {
                let move_services = services.clone();
                items.push(
                    ContextMenuItem::new("Move Up", move || {
                        move_services.move_playlist_track(playlist_id, track_id, true);
                    })
                    .in_section(2),
                );
            }
            if has_next {
                let move_services = services.clone();
                items.push(
                    ContextMenuItem::new("Move Down", move || {
                        move_services.move_playlist_track(playlist_id, track_id, false);
                    })
                    .in_section(2),
                );
            }

            let playlist_services = services.clone();
            let playlist_path = path.clone();
            items.push(
                ContextMenuItem::new("Manage Playlists…", move || {
                    playlist_services.manage_track_playlists(playlist_path.clone());
                })
                .in_section(3),
            );
            show_context_menu(&anchor, x, y, items);
        });
    }

    fn move_playlist_track(&self, playlist_id: i64, track_id: i64, move_up: bool) {
        let receiver = match self
            .worker
            .submit(move |database| database.move_playlist_track(playlist_id, track_id, move_up))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    playlist_id,
                    track_id,
                    "Could not schedule playlist track move"
                );
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(true) => {
                tracing::info!(
                    action = "move_track",
                    changed = true,
                    "Playlist tracks updated"
                );
                services.move_playlist_detail_track(playlist_id, track_id, move_up);
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Playlist reordered"));
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, playlist_id, track_id, "Could not move playlist track");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't reorder playlist"));
            }
        });
    }

    fn remove_playlist_track(
        &self,
        playlist_id: i64,
        track_id: i64,
        on_removed: Option<Rc<dyn Fn()>>,
    ) {
        let receiver = match self
            .worker
            .submit(move |database| database.remove_track_from_playlist(playlist_id, track_id))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    playlist_id,
                    track_id,
                    "Could not schedule playlist track removal"
                );
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(true) => {
                tracing::info!(
                    action = "remove_track",
                    changed = true,
                    "Playlist tracks updated"
                );
                services.refresh_playlist_membership(playlist_id);
                services.update_playlist_track_membership(playlist_id, track_id, false, None);
                if let Some(on_removed) = on_removed {
                    on_removed();
                }
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Removed from playlist"));
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, playlist_id, track_id, "Could not remove playlist track");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't remove from playlist"));
            }
        });
    }

    fn prompt_add_track_to_library(
        &self,
        path: PathBuf,
        destination: &'static str,
        on_added: Rc<dyn Fn()>,
    ) {
        let toast = adw::Toast::new(&format!("Add to Library to save to {destination}"));
        toast.set_button_label(Some("Add to Library"));
        toast.set_timeout(10);
        let services = self.clone();
        toast.connect_button_clicked(move |_| {
            services.add_track_to_library(path.clone(), Some(on_added.clone()));
        });
        self.toast_manager.add_toast(toast);
    }

    fn add_track_to_library(&self, path: PathBuf, on_added: Option<Rc<dyn Fn()>>) {
        let receiver = match self
            .worker
            .submit(move |database| crate::library::scanner::add_track_to_library(database, &path))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule explicit track import");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't add track to Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(added) => {
                services.refresh_library_views();
                services.refresh_files();
                if let Err(error) = services.library_monitor.refresh_standalone_files() {
                    tracing::warn!(%error, "Could not refresh standalone track monitoring");
                }
                services.toast_manager.add_toast(adw::Toast::new(if added {
                    "Added to Library"
                } else {
                    "Already in Library"
                }));
                if let Some(on_added) = on_added {
                    on_added();
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not add track to Library");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't add track to Library"));
            }
        });
    }

    fn set_track_library_state(&self, path: PathBuf, add: bool) {
        let receiver = match self.worker.submit(move |database| {
            let path = path.canonicalize()?;
            if add {
                let indexed_now = crate::library::scanner::add_track_to_library(database, &path)?;
                let is_indexed = database.track_id_for_path(&path)?.is_some();
                Ok((indexed_now && is_indexed, is_indexed))
            } else {
                if database.track_id_for_path(&path)?.is_none() {
                    return Ok((false, false));
                }
                Ok((database.exclude_path(&path)?, false))
            }
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule track library update");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((changed, is_indexed)) => {
                if changed {
                    tracing::info!(
                        action = if add { "add_track" } else { "remove_track" },
                        changed = true,
                        "Library membership updated"
                    );
                    if add {
                        services.refresh_library_views_with_options(false, false, false);
                    } else {
                        services.refresh_library_views();
                    }
                    services.refresh_files();
                }
                let message = match (add, changed, is_indexed) {
                    (true, true, _) => "Added to Library",
                    (true, false, true) => "Already in Library",
                    (true, false, false) => "Couldn't add file to Library",
                    (false, true, _) => "Removed from Library",
                    (false, false, _) => "Not in Library",
                };
                services.toast_manager.add_toast(adw::Toast::new(message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not update the music library");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't update Library"));
            }
        });
    }

    fn toggle_queue(&self, path: PathBuf, add: bool, button: Option<gtk::ToggleButton>) {
        if let Some(button) = button.as_ref() {
            button.set_tooltip_text(Some(if add {
                "Remove from Queue"
            } else {
                "Add to Queue"
            }));
        }
        if add {
            let receiver = match self.engine.enqueue_unique_with_result([path.clone()]) {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %path.display(),
                        "Could not update playback queue"
                    );
                    if let Some(button) = button {
                        button.set_active(false);
                        button.set_tooltip_text(Some("Add to Queue"));
                    }
                    self.toast_manager
                        .add_toast(adw::Toast::new("Couldn't update queue"));
                    return;
                }
            };
            let services = self.clone();
            receive_result(receiver, move |result| match result {
                Ok(added) => {
                    let message = queue_add_toast_message(added, 1, "Added to queue");
                    services.toast_manager.add_toast(adw::Toast::new(&message));
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %path.display(),
                        "Could not update playback queue"
                    );
                    if let Some(button) = button {
                        button.set_active(false);
                        button.set_tooltip_text(Some("Add to Queue"));
                    }
                    services
                        .toast_manager
                        .add_toast(adw::Toast::new("Couldn't update queue"));
                }
            });
            return;
        }

        match self.engine.remove_from_queue(path.clone()) {
            Ok(()) => self
                .toast_manager
                .add_toast(adw::Toast::new("Removed from queue")),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "Could not update playback queue");
                if let Some(button) = button {
                    button.set_active(true);
                    button.set_tooltip_text(Some("Remove from Queue"));
                }
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update queue"));
            }
        }
    }

    fn enqueue_tracks_with_feedback(
        &self,
        paths: Vec<PathBuf>,
        all_added_message: &'static str,
        failure_message: &'static str,
    ) {
        let requested = paths.iter().collect::<HashSet<_>>().len();
        if requested == 0 {
            self.toast_manager
                .add_toast(adw::Toast::new("No tracks to add"));
            return;
        }

        let receiver = match self.engine.enqueue_unique_with_result(paths) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule queue addition");
                self.toast_manager
                    .add_toast(adw::Toast::new(failure_message));
                return;
            }
        };
        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(added) => {
                let message = queue_add_toast_message(added, requested, all_added_message);
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not add tracks to queue");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new(failure_message));
            }
        });
    }

    fn queue_context_menu_item(
        &self,
        paths: Vec<PathBuf>,
        added_message: &'static str,
        removed_message: &'static str,
        section: u8,
    ) -> Option<ContextMenuItem> {
        let mut seen = HashSet::new();
        let paths = paths
            .into_iter()
            .filter(|path| seen.insert(path.clone()))
            .collect::<Vec<_>>();
        let queue_tracks = match self.engine.snapshot() {
            Ok(snapshot) => snapshot.queue_tracks,
            Err(error) => {
                tracing::warn!(%error, "Could not read queue for context menu");
                return None;
            }
        };

        let action_label = queue_context_action_label(&queue_tracks, &paths);
        if action_label == "Remove from Queue" {
            let services = self.clone();
            let remove_paths = paths.clone();
            Some(
                ContextMenuItem::new(action_label, move || match services.engine.snapshot() {
                    Ok(snapshot)
                        if Arc::ptr_eq(&snapshot.queue_tracks, &queue_tracks)
                            && remove_paths
                                .iter()
                                .all(|path| snapshot.queue_tracks.contains(path)) =>
                    {
                        match services.engine.remove_from_queue_many(remove_paths.clone()) {
                            Ok(()) => services
                                .toast_manager
                                .add_toast(adw::Toast::new(removed_message)),
                            Err(error) => {
                                tracing::warn!(%error, "Could not remove tracks from queue");
                                services
                                    .toast_manager
                                    .add_toast(adw::Toast::new("Couldn't remove from queue"));
                            }
                        }
                    }
                    Ok(_) => services
                        .toast_manager
                        .add_toast(adw::Toast::new("Queue changed. Reopen the menu.")),
                    Err(error) => {
                        tracing::warn!(%error, "Could not recheck playback queue");
                        services
                            .toast_manager
                            .add_toast(adw::Toast::new("Couldn't remove from queue"));
                    }
                })
                .in_section(section),
            )
        } else {
            let services = self.clone();
            Some(
                ContextMenuItem::new(action_label, move || {
                    services.enqueue_tracks_with_feedback(
                        paths.clone(),
                        added_message,
                        "Couldn't add to queue",
                    );
                })
                .in_section(section),
            )
        }
    }

    fn toggle_favorite(
        &self,
        path: PathBuf,
        add: bool,
        button: Option<gtk::ToggleButton>,
        button_guard: Option<Rc<dyn Fn() -> bool>>,
        on_updated: Option<Rc<dyn Fn()>>,
    ) {
        if let Some(button) = button.as_ref() {
            button.set_tooltip_text(Some(if add {
                "Remove from Favorites"
            } else {
                "Add to Favorites"
            }));
        }
        let refresh_files = button.is_none();
        let action_path = path.clone();
        let button = button.map(|button| button.downgrade());
        let receiver = match self.worker.submit(move |database| {
            let path = path.canonicalize()?;
            let track_id = match database.track_id_for_path(&path)? {
                Some(track_id) => track_id,
                None => return Ok((None, None, false, false, false, None)),
            };
            let indexed_now = false;
            let favorites_id = database.get_or_create_playlist(FAVORITES_PLAYLIST)?;
            let changed = if add {
                database.add_tracks_to_playlist(favorites_id, &[track_id])? > 0
            } else {
                database.remove_track_from_playlist(favorites_id, track_id)?
            };
            let is_favorite = database.playlist_contains_track(favorites_id, track_id)?;
            let track = if changed && is_favorite {
                database.track_by_id(track_id)?
            } else {
                None
            };
            Ok((
                Some(favorites_id),
                Some(track_id),
                indexed_now,
                changed,
                is_favorite,
                track,
            ))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule Favorites update");
                if button_guard.as_ref().is_none_or(|guard| guard())
                    && let Some(button) = button.and_then(|button| button.upgrade())
                {
                    button.set_active(!add);
                    button.set_tooltip_text(Some(if add {
                        "Add to Favorites"
                    } else {
                        "Remove from Favorites"
                    }));
                }
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update Favorites"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((favorites_id, track_id, indexed_now, changed, is_favorite, track)) => {
                if add && favorites_id.is_none() {
                    if button_guard.as_ref().is_none_or(|guard| guard())
                        && let Some(button) = button.as_ref().and_then(|button| button.upgrade())
                    {
                        button.set_active(false);
                        button.set_tooltip_text(Some("Add to Favorites"));
                    }
                    let retry_services = services.clone();
                    let retry_path = action_path.clone();
                    let retry_button = button.as_ref().and_then(|button| button.upgrade());
                    let retry_guard = button_guard.clone();
                    let retry_on_updated = on_updated.clone();
                    let after_added: Rc<dyn Fn()> = Rc::new(move || {
                        retry_services.toggle_favorite(
                            retry_path.clone(),
                            true,
                            retry_button.clone(),
                            retry_guard.clone(),
                            retry_on_updated.clone(),
                        );
                    });
                    services.prompt_add_track_to_library(
                        action_path.clone(),
                        "Favorites",
                        after_added,
                    );
                    return;
                }
                if let (Some(favorites_id), Some(track_id)) = (favorites_id, track_id) {
                    services.favorites_id.set(Some(favorites_id));
                    if indexed_now {
                        services.refresh_library_views_with_options(false, false, false);
                    }
                    services.update_playlist_track_membership(
                        favorites_id,
                        track_id,
                        is_favorite,
                        track,
                    );
                }
                if refresh_files && indexed_now {
                    services.refresh_files();
                }
                if let Some(on_updated) = on_updated {
                    on_updated();
                }
                let message = if changed {
                    if is_favorite {
                        "Added to Favorites"
                    } else {
                        "Removed from Favorites"
                    }
                } else if is_favorite {
                    "Already in Favorites"
                } else {
                    "Not in Favorites"
                };
                services.toast_manager.add_toast(adw::Toast::new(message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not update Favorites");
                if button_guard.as_ref().is_none_or(|guard| guard())
                    && let Some(button) = button.and_then(|button| button.upgrade())
                {
                    button.set_active(!add);
                    button.set_tooltip_text(Some(if add {
                        "Add to Favorites"
                    } else {
                        "Remove from Favorites"
                    }));
                }
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't update Favorites"));
            }
        });
    }

    fn open_playlist_picker(&self, path: PathBuf, on_updated: Option<Rc<dyn Fn()>>) {
        let toggle_membership = on_updated.is_some();
        self.open_playlist_picker_with_options(path, toggle_membership, false, on_updated);
    }

    fn manage_track_playlists(&self, path: PathBuf) {
        self.open_playlist_picker_with_options(path, true, true, None);
    }

    fn open_playlist_picker_with_options(
        &self,
        path: PathBuf,
        toggle_membership: bool,
        force_dialog: bool,
        on_updated: Option<Rc<dyn Fn()>>,
    ) {
        let action_path = path.clone();
        let receiver = match self.worker.submit(move |database| {
            let path = path.canonicalize().unwrap_or(path);
            let track_id = database.track_id_for_path(&path)?;
            let mut playlists =
                database.playlist_options_for_track(track_id, FAVORITES_PLAYLIST)?;
            let total_playlists = playlists.len();
            if !toggle_membership {
                playlists.retain(|(_, _, is_member)| !*is_member);
            }
            Ok((path, track_id, playlists, total_playlists))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not load playlists for track row");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't load playlists"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((_, None, _, 0)) => {
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Create a playlist first"));
            }
            Ok((_, None, _, _)) => {
                let retry_services = services.clone();
                let retry_path = action_path.clone();
                let retry_updated = on_updated.clone();
                let after_added: Rc<dyn Fn()> = Rc::new(move || {
                    retry_services.open_playlist_picker_with_options(
                        retry_path.clone(),
                        toggle_membership,
                        force_dialog,
                        retry_updated.clone(),
                    );
                });
                services.prompt_add_track_to_library(
                    action_path.clone(),
                    "a playlist",
                    after_added,
                );
            }
            Ok((path, track_id, playlists, _)) if !force_dialog && playlists.len() == 1 => {
                let Some((playlist_id, playlist_name, is_member)) = playlists.into_iter().next()
                else {
                    return;
                };
                services.toggle_playlist_membership(
                    path,
                    track_id,
                    playlist_id,
                    is_member,
                    playlist_name,
                    on_updated,
                );
            }
            Ok((path, track_id, playlists, _)) if !playlists.is_empty() => {
                services.present_playlist_picker(path, track_id, playlists, on_updated);
            }
            Ok((_, _, _, 0)) => {
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Create a playlist first"));
            }
            Ok(_) => {
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Track is in all playlists"));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not load playlists for track row");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't load playlists"));
            }
        });
    }

    fn toggle_playlist_membership(
        &self,
        _path: PathBuf,
        track_id: Option<i64>,
        playlist_id: i64,
        was_member: bool,
        playlist_name: String,
        on_updated: Option<Rc<dyn Fn()>>,
    ) {
        let receiver = match self.worker.submit(move |database| {
            let track_id = track_id
                .ok_or_else(|| anyhow::anyhow!("The selected track is not in the Library"))?;
            let indexed_now = false;
            let changed = if was_member {
                database.remove_track_from_playlist(playlist_id, track_id)?
            } else {
                database.add_tracks_to_playlist(playlist_id, &[track_id])? > 0
            };
            let is_member = !was_member;
            let track = if is_member {
                match database.track_by_id(track_id) {
                    Ok(track) => track,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            track_id,
                            playlist_id,
                            "Could not load track after playlist membership update"
                        );
                        None
                    }
                }
            } else {
                None
            };
            Ok((track_id, indexed_now, changed, is_member, track))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(
                    %error,
                    playlist_id,
                    "Could not schedule playlist membership update"
                );
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update playlist"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((track_id, indexed_now, changed, is_member, track)) => {
                if indexed_now {
                    services.refresh_library_views_with_options(false, false, false);
                    services.refresh_files();
                }
                if changed {
                    tracing::info!(
                        action = if is_member {
                            "add_track"
                        } else {
                            "remove_track"
                        },
                        changed = true,
                        "Playlist membership updated"
                    );
                    services.refresh_playlist_membership(playlist_id);
                }
                let refresh_detail = is_member
                    && track.is_none()
                    && services.playlist_detail_id.get() == Some(playlist_id);
                services.update_playlist_track_membership(playlist_id, track_id, is_member, track);
                if refresh_detail {
                    services.refresh_playlist_detail_view();
                }
                if let Some(on_updated) = on_updated {
                    on_updated();
                }
                let message = if changed {
                    if is_member {
                        format!("Added to {playlist_name}")
                    } else {
                        format!("Removed from {playlist_name}")
                    }
                } else if is_member {
                    format!("Already in {playlist_name}")
                } else {
                    format!("Not in {playlist_name}")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not update playlist membership");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't update playlist"));
            }
        });
    }

    fn present_playlist_picker(
        &self,
        path: PathBuf,
        track_id: Option<i64>,
        playlists: Vec<(i64, String, bool)>,
        on_updated: Option<Rc<dyn Fn()>>,
    ) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Manage Playlists");
        dialog.set_content_width(400);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(20);
        body.set_margin_bottom(20);
        body.set_margin_start(20);
        body.set_margin_end(20);

        let heading = gtk::Label::new(Some("Choose which playlists contain this track."));
        heading.set_xalign(0.0);
        configure_wrapped_label(&heading);
        heading.add_css_class("dimmed");
        body.append(&heading);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list.set_hexpand(true);
        for (playlist_id, playlist_name, is_member) in &playlists {
            let label = if *is_member {
                format!("✓  {playlist_name}")
            } else {
                format!("＋  {playlist_name}")
            };
            let button = gtk::Button::new();
            button.set_halign(gtk::Align::Fill);
            button.add_css_class("flat");
            button.set_size_request(-1, 48);
            let button_label = gtk::Label::new(Some(&label));
            button_label.set_xalign(0.0);
            button_label.set_width_chars(1);
            button_label.set_max_width_chars(34);
            configure_ellipsized_label(&button_label);
            button.set_child(Some(&button_label));
            let playlist_id = *playlist_id;
            let playlist_name = playlist_name.clone();
            let is_member = *is_member;
            let path = path.clone();
            let services = self.clone();
            let on_updated = on_updated.clone();
            let dialog_for_action = dialog.downgrade();
            button.connect_clicked(move |_| {
                services.toggle_playlist_membership(
                    path.clone(),
                    track_id,
                    playlist_id,
                    is_member,
                    playlist_name.clone(),
                    on_updated.clone(),
                );
                if let Some(dialog) = dialog_for_action.upgrade() {
                    dialog.close();
                }
            });
            list.append(&button);
        }

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hexpand(true);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_propagate_natural_height(true);
        scroll.set_min_content_height((playlists.len().min(5) as i32 * 48).max(48));
        scroll.set_max_content_height(5 * 48);
        scroll.set_child(Some(&list));
        body.append(&scroll);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let close = gtk::Button::with_label("Close");
        let dialog_for_close = dialog.downgrade();
        close.connect_clicked(move |_| {
            if let Some(dialog) = dialog_for_close.upgrade() {
                dialog.close();
            }
        });
        actions.append(&close);
        body.append(&actions);
        dialog.set_child(Some(&body));

        if let Some(window) = self.window.upgrade() {
            dialog.present(Some(&window));
        }
    }

    fn show_folder_menu(&self, folder: PathBuf, anchor: gtk::Widget, x: f64, y: f64) {
        let folder = folder.canonicalize().unwrap_or(folder);
        let folders = self.config_state.borrow().library.music_folders.clone();
        let normalized = folders
            .iter()
            .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()))
            .collect::<Vec<_>>();
        let exact_root = normalized.iter().any(|root| root == &folder);
        let covered_by_root = normalized.iter().any(|root| folder.starts_with(root));

        let mut items = Vec::new();
        let content_stack = self.content_stack.clone();
        let stack = self.stack.clone();
        let split = self.split.clone();
        let refresh_slot = Rc::clone(&self.files_refresh_slot);
        let open_folder = folder.clone();
        items.push(
            ContextMenuItem::new("Open", move || {
                if let (Some(content_stack), Some(stack), Some(split)) =
                    (content_stack.upgrade(), stack.upgrade(), split.upgrade())
                {
                    content_stack.set_visible_child_name("library");
                    stack.set_visible_child_name("files");
                    if split.is_collapsed() {
                        split.set_show_sidebar(false);
                    }
                }
                let refresh = refresh_slot.borrow().as_ref().cloned();
                if let Some(refresh) = refresh {
                    refresh(Some(open_folder.clone()));
                }
            })
            .in_section(0),
        );

        let file_manager_services = self.clone();
        let file_manager_path = folder.clone();
        items.push(
            ContextMenuItem::new("Open in File Manager", move || {
                file_manager_services.open_path_in_file_manager(file_manager_path.clone());
            })
            .in_section(1),
        );

        let copy_services = self.clone();
        let copy_path = folder.clone();
        items.push(
            ContextMenuItem::new("Copy Path", move || {
                copy_services.copy_path(copy_path.clone());
            })
            .in_section(1),
        );

        if exact_root {
            let remove_slot = self.remove_music_folder_callback.clone();
            let remove_folder = folder.clone();
            items.push(
                ContextMenuItem::new("Remove Folder from Library", move || {
                    if let Some(remove_slot) = remove_slot.upgrade() {
                        let remove = remove_slot.borrow().as_ref().cloned();
                        if let Some(remove) = remove {
                            remove(remove_folder.clone());
                        }
                    }
                })
                .in_section(2),
            );
        } else if covered_by_root {
            items.push(ContextMenuItem::disabled("Already in Library").in_section(2));
        } else {
            let services = self.clone();
            let add_folder = folder.clone();
            items.push(
                ContextMenuItem::new("Add Folder to Library", move || {
                    services.add_folder_to_library(add_folder.clone());
                })
                .in_section(2),
            );
        }

        show_context_menu(&anchor, x, y, items);
    }

    fn add_tracks_to_favorites(&self, paths: Vec<PathBuf>) {
        let retry_paths = paths.clone();
        let receiver = match self.worker.submit(move |database| {
            let (track_ids, failed, untracked) = selected_library_track_ids(database, &paths)?;
            if !untracked.is_empty() || track_ids.is_empty() {
                return Ok((None, 0, failed, untracked, Vec::new()));
            }

            let favorites_id = database.get_or_create_playlist(FAVORITES_PLAYLIST)?;
            let added = database.add_tracks_to_playlist(favorites_id, &track_ids)?;
            let mut tracks = Vec::with_capacity(track_ids.len());
            for track_id in track_ids {
                if let Some(track) = database.track_by_id(track_id)? {
                    tracks.push(track);
                }
            }
            Ok((Some(favorites_id), added, failed, Vec::new(), tracks))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule selected Favorites update");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update Favorites"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((None, _, _, untracked, _)) if !untracked.is_empty() => {
                let retry_services = services.clone();
                let paths = retry_paths.clone();
                let on_added: Rc<dyn Fn()> = Rc::new(move || {
                    retry_services.add_tracks_to_favorites(paths.clone());
                });
                services.prompt_add_tracks_to_library(untracked, "Favorites", on_added);
            }
            Ok((Some(favorites_id), added, failed, _, tracks)) => {
                tracing::info!(added, failed, "Favorites updated");
                services.favorites_id.set(Some(favorites_id));
                services.refresh_favorite_tracks(favorites_id, tracks);
                let message = if failed == 0 && added == 0 {
                    "Tracks already in Favorites".to_owned()
                } else if failed == 0 {
                    format!("{added} added to Favorites")
                } else {
                    format!("{added} added · {failed} failed")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Ok((None, _, failed, _, _)) => {
                let message = if failed == 0 {
                    "No valid tracks selected".to_owned()
                } else {
                    format!("Couldn't open {failed} tracks")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not add selected tracks to Favorites");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't add tracks to Favorites"));
            }
        });
    }

    fn open_multi_playlist_picker(&self, paths: Vec<PathBuf>) {
        let receiver = match self
            .worker
            .submit(|database| database.playlist_names_except(FAVORITES_PLAYLIST))
        {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not load playlists for multi-selection");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't load playlists"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(playlists) if playlists.is_empty() => services
                .toast_manager
                .add_toast(adw::Toast::new("Create a playlist first")),
            Ok(playlists) => services.present_multi_playlist_picker(paths, playlists),
            Err(error) => {
                tracing::warn!(%error, "Could not load playlists for multi-selection");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't load playlists"));
            }
        });
    }

    fn present_multi_playlist_picker(&self, paths: Vec<PathBuf>, playlists: Vec<(i64, String)>) {
        let dialog = adw::Dialog::new();
        dialog.set_title("Add Selected Tracks to Playlist");
        dialog.set_content_width(400);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_top(20);
        body.set_margin_bottom(20);
        body.set_margin_start(20);
        body.set_margin_end(20);

        let heading = gtk::Label::new(Some("Choose a playlist for the selected tracks."));
        heading.set_xalign(0.0);
        configure_wrapped_label(&heading);
        heading.add_css_class("dimmed");
        body.append(&heading);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list.set_hexpand(true);
        let playlist_count = playlists.len();
        let selected_paths = Arc::new(paths);
        for (playlist_id, playlist_name) in playlists {
            let button = gtk::Button::new();
            button.set_halign(gtk::Align::Fill);
            button.add_css_class("flat");
            button.set_size_request(-1, 48);
            let label = gtk::Label::new(Some(&playlist_name));
            label.set_xalign(0.0);
            label.set_width_chars(1);
            label.set_max_width_chars(34);
            configure_ellipsized_label(&label);
            button.set_child(Some(&label));

            let services = self.clone();
            let paths_for_action = Arc::clone(&selected_paths);
            let playlist_name = playlist_name.clone();
            let dialog_for_action = dialog.downgrade();
            button.connect_clicked(move |_| {
                services.add_tracks_to_playlist(
                    paths_for_action.as_ref().clone(),
                    playlist_id,
                    playlist_name.clone(),
                );
                if let Some(dialog) = dialog_for_action.upgrade() {
                    dialog.close();
                }
            });
            list.append(&button);
        }

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hexpand(true);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_propagate_natural_height(true);
        scroll.set_min_content_height((playlist_count.min(5) as i32 * 48).max(48));
        scroll.set_max_content_height(5 * 48);
        scroll.set_child(Some(&list));
        body.append(&scroll);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let close = gtk::Button::with_label("Close");
        let dialog_for_close = dialog.downgrade();
        close.connect_clicked(move |_| {
            if let Some(dialog) = dialog_for_close.upgrade() {
                dialog.close();
            }
        });
        actions.append(&close);
        body.append(&actions);
        dialog.set_child(Some(&body));
        if let Some(window) = self.window.upgrade() {
            dialog.present(Some(&window));
        }
    }

    fn add_tracks_to_playlist(&self, paths: Vec<PathBuf>, playlist_id: i64, playlist_name: String) {
        let retry_paths = paths.clone();
        let retry_playlist_name = playlist_name.clone();
        let receiver = match self.worker.submit(move |database| {
            let (track_ids, failed, untracked) = selected_library_track_ids(database, &paths)?;
            if !untracked.is_empty() || track_ids.is_empty() {
                return Ok((None, failed, untracked, Vec::new()));
            }

            let added = database.add_tracks_to_playlist(playlist_id, &track_ids)?;
            let mut tracks = Vec::with_capacity(track_ids.len());
            for track_id in track_ids {
                if let Some(track) = database.track_by_id(track_id)? {
                    tracks.push(track);
                }
            }
            Ok((Some(added), failed, Vec::new(), tracks))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule selected playlist update");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't update playlist"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((None, _, untracked, _)) if !untracked.is_empty() => {
                let retry_services = services.clone();
                let paths = retry_paths.clone();
                let playlist_name = retry_playlist_name.clone();
                let on_added: Rc<dyn Fn()> = Rc::new(move || {
                    retry_services.add_tracks_to_playlist(
                        paths.clone(),
                        playlist_id,
                        playlist_name.clone(),
                    );
                });
                services.prompt_add_tracks_to_library(untracked, "a playlist", on_added);
            }
            Ok((Some(added), failed, _, tracks)) => {
                tracing::info!(
                    action = "add_tracks",
                    added,
                    failed,
                    "Playlist tracks updated"
                );
                if added > 0 {
                    services.refresh_playlist_membership(playlist_id);
                }
                services.refresh_playlist_detail_tracks(playlist_id, tracks);
                let message = if failed == 0 && added == 0 {
                    format!("Tracks already in {playlist_name}")
                } else if failed == 0 {
                    format!("{added} added to {playlist_name}")
                } else {
                    format!("{added} added · {failed} failed")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Ok((None, _, _, _)) => {
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("No valid tracks selected"));
            }
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not add selected tracks to playlist");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't add tracks to playlist"));
            }
        });
    }

    fn show_storage_device_menu(
        &self,
        volume: Option<gtk::gio::Volume>,
        mount: Option<gtk::gio::Mount>,
        path: Option<PathBuf>,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
    ) {
        let mut items = Vec::new();
        let mut library_section = 0;

        if let Some(path) = path {
            let open_services = self.clone();
            let open_path = path.clone();
            items.push(
                ContextMenuItem::new("Open", move || {
                    open_services.show_path_in_files(open_path.clone());
                })
                .in_section(0),
            );

            let file_manager_services = self.clone();
            let file_manager_path = path.clone();
            items.push(
                ContextMenuItem::new("Open in File Manager", move || {
                    file_manager_services.open_path_in_file_manager(file_manager_path.clone());
                })
                .in_section(1),
            );

            let copy_services = self.clone();
            let copy_path = path.clone();
            items.push(
                ContextMenuItem::new("Copy Path", move || {
                    copy_services.copy_path(copy_path.clone());
                })
                .in_section(1),
            );

            let folders = self.config_state.borrow().library.music_folders.clone();
            let normalized = folders
                .iter()
                .map(|folder| folder.canonicalize().unwrap_or_else(|_| folder.clone()))
                .collect::<Vec<_>>();
            let exact_root = normalized.iter().any(|root| root == &path);
            let covered_by_root = normalized.iter().any(|root| path.starts_with(root));

            if exact_root {
                let remove_slot = self.remove_music_folder_callback.clone();
                let remove_path = path.clone();
                items.push(
                    ContextMenuItem::new("Remove Folder from Library", move || {
                        if let Some(remove_slot) = remove_slot.upgrade() {
                            let remove = remove_slot.borrow().as_ref().cloned();
                            if let Some(remove) = remove {
                                remove(remove_path.clone());
                            }
                        }
                    })
                    .in_section(2),
                );
            } else if covered_by_root {
                items.push(ContextMenuItem::disabled("Already in Library").in_section(2));
            } else {
                let add_services = self.clone();
                let add_path = path.clone();
                items.push(
                    ContextMenuItem::new("Add Folder to Library", move || {
                        add_services.add_folder_to_library(add_path.clone());
                    })
                    .in_section(2),
                );
            }
            library_section = 2;
        }

        if let Some(mount) = mount {
            if mount.can_eject() {
                let mount_for_eject = mount.clone();
                let window = self.window.clone();
                let toasts = self.toast_manager.clone();
                items.push(
                    ContextMenuItem::new("Eject", move || {
                        let Some(window) = window.upgrade() else {
                            return;
                        };
                        let operation = gtk::MountOperation::new(Some(&window));
                        let toasts = toasts.clone();
                        mount_for_eject.eject_with_operation(
                            gtk::gio::MountUnmountFlags::NONE,
                            Some(&operation),
                            None::<&gtk::gio::Cancellable>,
                            move |result| match result {
                                Ok(()) => toasts.add_toast(adw::Toast::new("Drive ejected")),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not eject storage device");
                                    toasts.add_toast(adw::Toast::new("Couldn't eject drive"));
                                }
                            },
                        );
                    })
                    .in_section(library_section + 1),
                );
            } else if mount.can_unmount() {
                let mount_for_unmount = mount.clone();
                let window = self.window.clone();
                let toasts = self.toast_manager.clone();
                items.push(
                    ContextMenuItem::new("Unmount", move || {
                        let Some(window) = window.upgrade() else {
                            return;
                        };
                        let operation = gtk::MountOperation::new(Some(&window));
                        let toasts = toasts.clone();
                        mount_for_unmount.unmount_with_operation(
                            gtk::gio::MountUnmountFlags::NONE,
                            Some(&operation),
                            None::<&gtk::gio::Cancellable>,
                            move |result| match result {
                                Ok(()) => toasts.add_toast(adw::Toast::new("Drive unmounted")),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not unmount storage device");
                                    toasts.add_toast(adw::Toast::new("Couldn't unmount drive"));
                                }
                            },
                        );
                    })
                    .in_section(library_section + 1),
                );
            }
        } else if let Some(volume) = volume {
            if volume.can_mount() {
                let volume_to_mount = volume.clone();
                let window = self.window.clone();
                let toasts = self.toast_manager.clone();
                items.push(
                    ContextMenuItem::new("Mount", move || {
                        let Some(window) = window.upgrade() else {
                            return;
                        };
                        let operation = gtk::MountOperation::new(Some(&window));
                        let toasts = toasts.clone();
                        volume_to_mount.mount(
                            gtk::gio::MountMountFlags::NONE,
                            Some(&operation),
                            None::<&gtk::gio::Cancellable>,
                            move |result| match result {
                                Ok(()) => toasts.add_toast(adw::Toast::new("Drive mounted")),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not mount storage device");
                                    toasts.add_toast(adw::Toast::new("Couldn't mount drive"));
                                }
                            },
                        );
                    })
                    .in_section(library_section + 1),
                );
            } else if volume.can_eject() {
                let volume_to_eject = volume.clone();
                let window = self.window.clone();
                let toasts = self.toast_manager.clone();
                items.push(
                    ContextMenuItem::new("Eject", move || {
                        let Some(window) = window.upgrade() else {
                            return;
                        };
                        let operation = gtk::MountOperation::new(Some(&window));
                        let toasts = toasts.clone();
                        volume_to_eject.eject_with_operation(
                            gtk::gio::MountUnmountFlags::NONE,
                            Some(&operation),
                            None::<&gtk::gio::Cancellable>,
                            move |result| match result {
                                Ok(()) => toasts.add_toast(adw::Toast::new("Drive ejected")),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not eject storage volume");
                                    toasts.add_toast(adw::Toast::new("Couldn't eject drive"));
                                }
                            },
                        );
                    })
                    .in_section(library_section + 1),
                );
            }
        }

        show_context_menu(&anchor, x, y, items);
    }

    fn remove_tracks_from_library(&self, paths: Vec<PathBuf>) {
        let receiver = match self.worker.submit(move |database| {
            let mut canonical_paths = Vec::with_capacity(paths.len());
            let mut seen = HashSet::with_capacity(paths.len());
            let mut not_in_library = 0_usize;
            let mut failed = 0_usize;

            for requested in paths {
                match requested.canonicalize() {
                    Ok(path)
                        if path.is_file() && crate::library::scanner::is_audio_candidate(&path) =>
                    {
                        if seen.insert(path.clone()) {
                            canonical_paths.push(path);
                        }
                    }
                    Ok(_) => not_in_library += 1,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            path = %requested.display(),
                            "Could not resolve selected track for Library removal"
                        );
                        failed += 1;
                    }
                }
            }

            let track_ids = database.track_ids_for_paths(&canonical_paths)?;
            let existing_paths = canonical_paths
                .into_iter()
                .zip(track_ids)
                .filter_map(|(path, track_id)| track_id.map(|_| path))
                .collect::<Vec<_>>();
            not_in_library += seen.len().saturating_sub(existing_paths.len());
            let removed = database.exclude_paths(&existing_paths)?;
            Ok((removed, not_in_library, failed))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule selected track removal from Library");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't remove tracks from Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((removed, not_in_library, failed)) => {
                if removed > 0 {
                    services.refresh_library_views();
                    services.refresh_files();
                }
                let message = if failed > 0 {
                    format!("{removed} removed · {failed} failed")
                } else if removed == 0 {
                    "No selected tracks in Library".to_owned()
                } else if not_in_library > 0 {
                    format!("{removed} removed · {not_in_library} not in Library")
                } else {
                    format!("{removed} removed from Library")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not remove selected tracks from Library");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't remove tracks from Library"));
            }
        });
    }

    fn show_files_selection_menu(
        &self,
        entries: Vec<(PathBuf, bool)>,
        folder_tracks: Arc<Vec<PathBuf>>,
        anchor: gtk::Widget,
        x: f64,
        y: f64,
    ) {
        if entries.len() == 1 {
            if let Some((path, is_directory)) = entries.into_iter().next() {
                if is_directory {
                    self.show_folder_menu(path, anchor, x, y);
                } else {
                    let playback_queue_context =
                        files_folder_track_index(folder_tracks.as_ref(), &path)
                            .map(|index| (Arc::clone(&folder_tracks), index));
                    self.show_track_menu(
                        path,
                        anchor,
                        x,
                        y,
                        TrackMenuOptions {
                            playback_queue_context,
                            ..Default::default()
                        },
                    );
                }
            }
            return;
        }

        let track_paths = Arc::new(
            entries
                .iter()
                .filter(|(path, is_directory)| {
                    !*is_directory && crate::library::scanner::is_audio_candidate(path)
                })
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
        );
        let folder_paths = entries
            .iter()
            .filter(|(_, is_directory)| *is_directory)
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let mut items = Vec::new();

        if !track_paths.is_empty() {
            let play_services = self.clone();
            let play_entries = entries.clone();
            let play_folder_tracks = Arc::clone(&folder_tracks);
            items.push(
                ContextMenuItem::new("Play Selected Tracks", move || {
                    play_services.play_files_selection(
                        play_entries.clone(),
                        Arc::clone(&play_folder_tracks),
                    );
                })
                .in_section(0),
            );

            if let Some(item) = self.queue_context_menu_item(
                track_paths.as_ref().clone(),
                "Selected tracks added to queue",
                "Selected tracks removed from queue",
                1,
            ) {
                items.push(item);
            }

            let favorite_services = self.clone();
            let favorite_paths = Arc::clone(&track_paths);
            items.push(
                ContextMenuItem::new("Add Selected to Favorites", move || {
                    favorite_services.add_tracks_to_favorites(favorite_paths.as_ref().clone());
                })
                .in_section(2),
            );

            let playlist_services = self.clone();
            let playlist_paths = Arc::clone(&track_paths);
            items.push(
                ContextMenuItem::new("Add Selected to Playlist…", move || {
                    playlist_services.open_multi_playlist_picker(playlist_paths.as_ref().clone());
                })
                .in_section(3),
            );

            let library_services = self.clone();
            let library_paths = Arc::clone(&track_paths);
            items.push(
                ContextMenuItem::new("Add Selected to Library", move || {
                    library_services.add_tracks_to_library(library_paths.as_ref().clone());
                })
                .in_section(4),
            );

            let remove_library_services = self.clone();
            let remove_library_paths = Arc::clone(&track_paths);
            items.push(
                ContextMenuItem::new("Remove Selected from Library", move || {
                    remove_library_services
                        .remove_tracks_from_library(remove_library_paths.as_ref().clone());
                })
                .in_section(5),
            );
        }

        if !folder_paths.is_empty() {
            let folder_services = self.clone();
            items.push(
                ContextMenuItem::new("Add Folders to Library", move || {
                    folder_services.add_folders_to_library(folder_paths.clone());
                })
                .in_section(6),
            );
        }

        if !items.is_empty() {
            show_context_menu(&anchor, x, y, items);
        }
    }

    fn add_folder_to_library(&self, folder: PathBuf) {
        self.add_folders_to_library(vec![folder]);
    }

    fn add_folders_to_library(&self, requested: Vec<PathBuf>) {
        let mut candidates = Vec::new();
        let mut unavailable = 0usize;
        for folder in requested {
            match folder.canonicalize() {
                Ok(folder) if folder.is_dir() => candidates.push(folder),
                Ok(_) => unavailable += 1,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %folder.display(),
                        "Could not resolve selected folder for Library"
                    );
                    unavailable += 1;
                }
            }
        }
        candidates.sort_by_key(|folder| folder.components().count());

        let previous = self.config_state.borrow().library.music_folders.clone();
        let normalized_roots = previous
            .iter()
            .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
            .collect::<Vec<_>>();
        let mut additions = Vec::<PathBuf>::new();
        for folder in candidates {
            let already_covered = normalized_roots.iter().any(|root| folder.starts_with(root))
                || additions.iter().any(|root| folder.starts_with(root));
            if !already_covered {
                additions.push(folder);
            }
        }

        if additions.is_empty() {
            self.toast_manager
                .add_toast(adw::Toast::new(if unavailable > 0 {
                    "Selected folders unavailable"
                } else {
                    "Folders already in Library"
                }));
            return;
        }

        let added_count = additions.len();
        let folders = {
            let mut config = self.config_state.borrow_mut();
            config.library.music_folders.extend(additions);
            if let Err(error) = config.save(&self.config_path) {
                config.library.music_folders = previous;
                tracing::warn!(%error, "Could not save added music folders");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't add folders to Library"));
                return;
            }
            config.library.music_folders.clone()
        };
        self.refresh_folder_preferences(&folders);

        let receiver = match self.library_monitor.update_roots(folders.clone()) {
            Ok(receiver) => receiver,
            Err(error) => {
                {
                    let mut config = self.config_state.borrow_mut();
                    config.library.music_folders = previous.clone();
                    if let Err(save_error) = config.save(&self.config_path) {
                        tracing::warn!(%save_error, "Could not restore music folders");
                    }
                }
                self.refresh_folder_preferences(&previous);
                tracing::warn!(%error, "Could not update library roots");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't add folders to Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok(_) => {
                services.refresh_library_views();
                services.refresh_files();
                let message = if unavailable == 0 {
                    format!("{added_count} folders added")
                } else {
                    format!("{added_count} added · {unavailable} unavailable")
                };
                services
                    .toast_manager
                    .add_toast(adw::Toast::new(message.as_str()));
            }
            Err(error) => {
                tracing::warn!(%error, "Could not scan added music folders");
                {
                    let mut config = services.config_state.borrow_mut();
                    config.library.music_folders = previous.clone();
                    if let Err(save_error) = config.save(&services.config_path) {
                        tracing::warn!(%save_error, "Could not restore music folder settings");
                    }
                }
                services.refresh_folder_preferences(&previous);
                match services.library_monitor.update_roots(previous) {
                    Ok(_) => {}
                    Err(update_error) => {
                        tracing::warn!(%update_error, "Could not restore library roots");
                    }
                }
                services.refresh_library_views();
                services.refresh_files();
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't add folders to Library"));
            }
        });
    }

    fn add_tracks_to_library(&self, paths: Vec<PathBuf>) {
        self.add_tracks_to_library_with_completion(paths, None);
    }

    fn prompt_add_tracks_to_library(
        &self,
        paths: Vec<PathBuf>,
        destination: &'static str,
        on_added: Rc<dyn Fn()>,
    ) {
        let toast = adw::Toast::new(&format!("Add to Library to save to {destination}"));
        toast.set_button_label(Some("Add to Library"));
        toast.set_timeout(10);
        let services = self.clone();
        toast.connect_button_clicked(move |_| {
            services.add_tracks_to_library_with_completion(paths.clone(), Some(on_added.clone()));
        });
        self.toast_manager.add_toast(toast);
    }

    fn add_tracks_to_library_with_completion(
        &self,
        paths: Vec<PathBuf>,
        on_added: Option<Rc<dyn Fn()>>,
    ) {
        let receiver = match self.worker.submit(move |database| {
            let (track_ids, failed, indexed) =
                ensure_selected_audio_tracks_indexed(database, &paths)?;
            Ok((track_ids.len(), failed, indexed))
        }) {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule selected tracks for Library");
                self.toast_manager
                    .add_toast(adw::Toast::new("Couldn't add tracks to Library"));
                return;
            }
        };

        let services = self.clone();
        receive_result(receiver, move |result| match result {
            Ok((present, failed, indexed)) => {
                if indexed > 0 {
                    services.refresh_library_views_with_options(false, false, false);
                    services.refresh_files();
                }
                if let Err(error) = services.library_monitor.refresh_standalone_files() {
                    tracing::warn!(%error, "Could not refresh standalone track monitoring");
                }
                let newly_added = indexed.min(present);
                let already_present = present.saturating_sub(newly_added);
                let mut details = Vec::new();
                if newly_added > 0 {
                    details.push(format!("{newly_added} added"));
                }
                if already_present > 0 {
                    details.push(format!("{already_present} already in Library"));
                }
                if failed > 0 {
                    details.push(format!("{failed} failed"));
                }
                let message = if details.is_empty() {
                    "No tracks added".to_owned()
                } else {
                    details.join(" · ")
                };
                services.toast_manager.add_toast(adw::Toast::new(&message));
                if failed == 0
                    && let Some(on_added) = on_added
                {
                    on_added();
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not add selected tracks to Library");
                services
                    .toast_manager
                    .add_toast(adw::Toast::new("Couldn't add tracks to Library"));
            }
        });
    }

    fn show_background_menu(&self, anchor: gtk::Widget, x: f64, y: f64) {
        let Some(stack) = self.stack.upgrade() else {
            return;
        };
        let is_library_page = matches!(
            stack.visible_child_name().as_deref(),
            Some("queue" | "favorites" | "tracks" | "albums" | "artists" | "genres" | "playlists")
        );
        if !is_library_page {
            return;
        }

        let refresh_services = self.clone();
        show_context_menu(
            &anchor,
            x,
            y,
            vec![ContextMenuItem::new("Refresh Library", move || {
                refresh_services.refresh_library();
            })],
        );
    }
}

fn format_track_count(count: i64) -> String {
    let unit = if count == 1 { "track" } else { "tracks" };
    format!("{count} {unit}")
}

fn format_album_detail_subtitle(artist: &str, track_count: i64) -> String {
    let artist = artist.trim();
    if track_count > 0 {
        format!("{artist} ({})", format_track_count(track_count))
    } else {
        artist.to_owned()
    }
}

fn playlist_track_count_from_summary_row(row: &str) -> Option<i64> {
    let mut fields = row.splitn(3, '\t');
    fields.next()?;
    fields.next()?;
    fields
        .next()?
        .split_whitespace()
        .next()
        .and_then(|count| count.parse::<i64>().ok())
}

fn playlist_summary_track_count(model: &gtk::StringList, playlist_id: i64) -> Option<i64> {
    for position in 0..model.n_items() {
        let Some(value) = model.string(position) else {
            continue;
        };
        let mut fields = value.splitn(3, '\t');
        let Some(id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        if id == playlist_id {
            return playlist_track_count_from_summary_row(&value);
        }
    }
    None
}

fn set_optional_subtitle(label: &gtk::Label, subtitle: &str) {
    let subtitle = subtitle.trim();
    label.set_text(subtitle);
    label.set_visible(!subtitle.is_empty());
}

fn set_track_count_subtitle(label: &gtk::Label, count: i64) {
    if count > 0 {
        set_optional_subtitle(label, &format_track_count(count));
    } else {
        set_optional_subtitle(label, "");
    }
}

fn set_item_count_subtitle(label: &gtk::Label, count: i64, singular: &str, plural: &str) {
    if count > 0 {
        let unit = if count == 1 { singular } else { plural };
        set_optional_subtitle(label, &format!("{count} {unit}"));
    } else {
        set_optional_subtitle(label, "");
    }
}

fn bind_model_count_subtitle(
    model: &gtk::StringList,
    label: &gtk::Label,
    singular: &'static str,
    plural: &'static str,
) {
    set_item_count_subtitle(label, i64::from(model.n_items()), singular, plural);
    let label = label.downgrade();
    model.connect_items_changed(move |model, _, _, _| {
        if let Some(label) = label.upgrade() {
            set_item_count_subtitle(&label, i64::from(model.n_items()), singular, plural);
        }
    });
}

fn find_page_heading_subtitle(widget: &impl IsA<gtk::Widget>) -> Option<gtk::Label> {
    fn find(widget: &gtk::Widget) -> Option<gtk::Label> {
        if widget
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label.has_css_class("title-1"))
        {
            return widget
                .next_sibling()
                .and_then(|sibling| sibling.downcast::<gtk::Label>().ok());
        }

        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(label) = find(&current) {
                return Some(label);
            }
            child = current.next_sibling();
        }
        None
    }

    find(widget.upcast_ref())
}

#[derive(Clone)]
struct LibraryCountSubtitles {
    favorites: gtk::Label,
    tracks: gtk::Label,
    albums: gtk::Label,
    artists: gtk::Label,
    genres: gtk::Label,
}

fn configure_page_container(page: &gtk::Box) {
    page.set_hexpand(true);
    page.set_vexpand(true);
    page.set_margin_top(PAGE_CONTENT_MARGIN);
    page.set_margin_bottom(PAGE_CONTENT_MARGIN);
    page.set_margin_start(PAGE_CONTENT_MARGIN);
    page.set_margin_end(PAGE_CONTENT_MARGIN);
}

fn page_heading(title: &str, subtitle: &str) -> gtk::Box {
    let heading = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let title_label = gtk::Label::new(Some(title));
    title_label.add_css_class("title-1");
    title_label.set_xalign(0.0);
    configure_ellipsized_label(&title_label);
    let subtitle_label = gtk::Label::new(Some(subtitle));
    subtitle_label.add_css_class("dimmed");
    subtitle_label.set_xalign(0.0);
    configure_wrapped_label(&subtitle_label);
    set_optional_subtitle(&subtitle_label, subtitle);
    heading.append(&title_label);
    heading.append(&subtitle_label);
    heading
}

fn make_collection_content(
    model: &gtk::StringList,
    view: &impl IsA<gtk::Widget>,
    icon_name: &str,
    empty_title: &str,
    empty_description: &str,
    transition_type: gtk::StackTransitionType,
    grid_views: &mut Vec<gtk::GridView>,
) -> gtk::Box {
    let grid = view.as_ref().downcast_ref::<gtk::GridView>().cloned();
    let items_page: gtk::Widget = if let Some(grid) = grid.as_ref() {
        let grid_scroll = gtk::ScrolledWindow::new();
        grid_scroll.set_hexpand(true);
        grid_scroll.set_vexpand(true);
        grid_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        grid_scroll.add_css_class("collection-viewport-scroll");
        grid_scroll.set_child(Some(grid));
        grid_scroll.upcast()
    } else {
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hexpand(true);
        scroll.set_vexpand(true);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.add_css_class("collection-viewport-scroll");
        scroll.set_child(Some(view));
        scroll.upcast()
    };

    let empty_page = adw::StatusPage::new();
    empty_page.set_icon_name(Some(icon_name));
    empty_page.set_title(empty_title);
    if !empty_description.trim().is_empty() {
        empty_page.set_description(Some(empty_description));
    }

    let content = gtk::Stack::new();
    content.set_hexpand(true);
    content.set_vexpand(true);
    content.set_hhomogeneous(false);
    content.set_vhomogeneous(false);
    content.set_transition_type(transition_type);
    content.set_transition_duration(150);
    content.add_named(&items_page, Some("items"));
    content.add_named(&empty_page, Some("empty"));
    content.set_visible_child_name(if model.n_items() == 0 {
        "empty"
    } else {
        "items"
    });

    let content_for_model = content.downgrade();
    model.connect_items_changed(move |model, _, _, _| {
        if let Some(content) = content_for_model.upgrade() {
            content.set_visible_child_name(if model.n_items() == 0 {
                "empty"
            } else {
                "items"
            });
        }
    });

    let viewport = gtk::Box::new(gtk::Orientation::Vertical, 0);
    configure_collection_viewport(&viewport);
    content.set_margin_top(COLLECTION_VIEWPORT_CONTENT_INSET);
    content.set_margin_bottom(COLLECTION_VIEWPORT_CONTENT_INSET);
    content.set_margin_start(COLLECTION_VIEWPORT_CONTENT_INSET);
    content.set_margin_end(COLLECTION_VIEWPORT_CONTENT_INSET);
    viewport.append(&content);
    if let Some(grid) = grid {
        viewport.set_width_request(collection_grid_minimum_width_for_columns(
            COLLECTION_GRID_MIN_COLUMNS,
        ));
        viewport.set_hexpand(true);
        viewport.set_halign(gtk::Align::Fill);
        grid_views.push(grid);
    } else {
        viewport.set_hexpand(true);
        viewport.set_halign(gtk::Align::Fill);
    }
    viewport
}

struct CollectionEmptyState<'a> {
    icon_name: &'a str,
    title: &'a str,
    description: &'a str,
}

fn make_scrolled_page(
    title: &str,
    subtitle: &str,
    model: &gtk::StringList,
    view: &impl IsA<gtk::Widget>,
    empty_state: CollectionEmptyState<'_>,
    grid_views: &mut Vec<gtk::GridView>,
) -> adw::Clamp {
    make_scrolled_page_with_actions(title, subtitle, model, view, empty_state, None, grid_views)
}

fn make_scrolled_page_with_actions(
    title: &str,
    subtitle: &str,
    model: &gtk::StringList,
    view: &impl IsA<gtk::Widget>,
    empty_state: CollectionEmptyState<'_>,
    actions: Option<&gtk::Box>,
    grid_views: &mut Vec<gtk::GridView>,
) -> adw::Clamp {
    let page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&page);
    if let Some(actions) = actions {
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        heading.set_valign(gtk::Align::Center);
        let heading_text = page_heading(title, subtitle);
        heading_text.set_hexpand(true);
        heading.append(&heading_text);
        heading.append(actions);
        page.append(&heading);
    } else {
        page.append(&page_heading(title, subtitle));
    }
    let collection_content = make_collection_content(
        model,
        view,
        empty_state.icon_name,
        empty_state.title,
        empty_state.description,
        gtk::StackTransitionType::None,
        grid_views,
    );
    let collection_scroll = find_scrolled_window(collection_content.upcast_ref())
        .expect("Collection page must contain its collection viewport");
    page.append(&collection_content);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    clamp.set_hexpand(true);
    clamp.set_vexpand(true);
    clamp.set_child(Some(&page));
    attach_page_scroll_fallback(&clamp, &collection_scroll);
    clamp
}

fn make_collection_playback_actions() -> (gtk::Box, gtk::Button, gtk::Button) {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    actions.set_valign(gtk::Align::Center);
    actions.set_hexpand(false);

    let play_all = gtk::Button::with_label("Play All");
    play_all.add_css_class("suggested-action");
    play_all.set_halign(gtk::Align::Center);
    play_all.set_valign(gtk::Align::Center);
    play_all.set_hexpand(false);

    let shuffle = gtk::Button::with_label("Shuffle");
    shuffle.set_halign(gtk::Align::Center);
    shuffle.set_valign(gtk::Align::Center);
    shuffle.set_hexpand(false);

    actions.append(&play_all);
    actions.append(&shuffle);
    (actions, play_all, shuffle)
}

fn selected_library_track_ids(
    database: &mut crate::database::Database,
    requested: &[PathBuf],
) -> anyhow::Result<(Vec<i64>, usize, Vec<PathBuf>)> {
    let mut paths = Vec::with_capacity(requested.len());
    let mut seen_paths = HashSet::with_capacity(requested.len());
    let mut failed = 0_usize;

    for requested_path in requested {
        match requested_path.canonicalize() {
            Ok(path) if path.is_file() && crate::library::scanner::is_audio_candidate(&path) => {
                if seen_paths.insert(path.clone()) {
                    paths.push(path);
                }
            }
            Ok(_) => failed += 1,
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %requested_path.display(),
                    "Could not resolve selected audio track"
                );
                failed += 1;
            }
        }
    }

    let track_ids = database.track_ids_for_paths(&paths)?;
    let mut unique_ids = HashSet::with_capacity(track_ids.len());
    let mut selected_ids = Vec::with_capacity(track_ids.len());
    let mut untracked = Vec::new();
    for (path, track_id) in paths.into_iter().zip(track_ids) {
        match track_id {
            Some(track_id) if unique_ids.insert(track_id) => selected_ids.push(track_id),
            Some(_) => {}
            None => untracked.push(path),
        }
    }

    Ok((selected_ids, failed, untracked))
}

fn ensure_selected_audio_tracks_indexed(
    database: &mut crate::database::Database,
    requested: &[PathBuf],
) -> anyhow::Result<(Vec<i64>, usize, usize)> {
    let mut paths = Vec::with_capacity(requested.len());
    let mut seen = HashSet::with_capacity(requested.len());
    let mut failed = 0_usize;

    for requested_path in requested {
        match requested_path.canonicalize() {
            Ok(path) if path.is_file() && crate::library::scanner::is_audio_candidate(&path) => {
                if seen.insert(path.clone()) {
                    paths.push(path);
                }
            }
            Ok(_) => failed += 1,
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %requested_path.display(),
                    "Could not resolve selected audio track"
                );
                failed += 1;
            }
        }
    }

    if paths.is_empty() {
        return Ok((Vec::new(), failed, 0));
    }

    database.include_paths(&paths)?;
    let initial_ids = database.track_ids_for_paths(&paths)?;
    let missing_paths = paths
        .iter()
        .zip(initial_ids)
        .filter(|&(_, track_id)| track_id.is_none())
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();

    let indexed = if missing_paths.is_empty() {
        0
    } else {
        match crate::library::scanner::index_files(database, &missing_paths) {
            Ok(summary) => summary.indexed,
            Err(batch_error) => {
                tracing::warn!(
                    %batch_error,
                    count = missing_paths.len(),
                    "Batch indexing failed; retrying selected tracks individually"
                );
                let mut indexed = 0_usize;
                for path in &missing_paths {
                    match crate::library::scanner::index_file(database, path) {
                        Ok(true) => indexed += 1,
                        Ok(false) => {}
                        Err(error) => tracing::warn!(
                            %error,
                            path = %path.display(),
                            "Could not index selected audio track"
                        ),
                    }
                }
                indexed
            }
        }
    };

    let track_ids = database.track_ids_for_paths(&paths)?;
    let mut unique_ids = HashSet::with_capacity(track_ids.len());
    let mut indexed_ids = Vec::with_capacity(track_ids.len());
    for (path, track_id) in paths.iter().zip(track_ids) {
        match track_id {
            Some(track_id) if unique_ids.insert(track_id) => {
                crate::library::scanner::register_standalone_library_track(database, path)?;
                indexed_ids.push(track_id);
            }
            Some(_) => {}
            None => failed += 1,
        }
    }

    Ok((indexed_ids, failed, indexed))
}

fn load_all_track_pages<F>(mut load_page: F) -> anyhow::Result<Vec<LibraryTrack>>
where
    F: FnMut(usize, Option<TrackPageCursor>) -> anyhow::Result<LibraryTrackPage>,
{
    let mut tracks = Vec::new();
    let mut cursor = None;
    loop {
        let page = load_page(QUEUE_LIMIT, cursor)?;
        let reached_end = page.next_cursor.is_none();
        cursor = page.next_cursor;
        tracks.extend(page.tracks);
        if reached_end {
            return Ok(tracks);
        }
    }
}

fn collection_track_query<F>(
    worker: Rc<DatabaseWorker>,
    collection_id: Rc<Cell<Option<i64>>>,
    load_page: F,
) -> TrackListQuery
where
    F: Fn(
            &mut crate::database::Database,
            i64,
            usize,
            Option<TrackPageCursor>,
        ) -> anyhow::Result<LibraryTrackPage>
        + Clone
        + Send
        + 'static,
{
    Rc::new(move || {
        let Some(collection_id) = collection_id.get() else {
            anyhow::bail!("No collection is selected");
        };
        let load_page = load_page.clone();
        worker.submit(move |database| {
            load_all_track_pages(|limit, cursor| {
                load_page(&mut *database, collection_id, limit, cursor)
            })
        })
    })
}

fn connect_collection_playback_actions(
    play_all: &gtk::Button,
    shuffle: &gtk::Button,
    query: TrackListQuery,
    engine: Rc<AudioEngine>,
    toasts: ToastManager,
    collection_name: &'static str,
) {
    for (button, shuffle_enabled) in [(play_all.clone(), false), (shuffle.clone(), true)] {
        let query = Rc::clone(&query);
        let engine = Rc::clone(&engine);
        let toasts = toasts.clone();
        button.connect_clicked(move |_| {
            let action = if shuffle_enabled { "shuffle" } else { "play" };
            let failure_message = format!("Couldn't {action} collection");
            let receiver = match query() {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        collection = collection_name,
                        action,
                        "Could not schedule collection playback"
                    );
                    toasts.add_toast(adw::Toast::new(&failure_message));
                    return;
                }
            };
            let empty_message = "No tracks to play".to_owned();
            let result_engine = Rc::clone(&engine);
            let result_toasts = toasts.clone();
            receive_result(receiver, move |result| match result {
                Ok(tracks) if tracks.is_empty() => {
                    result_toasts.add_toast(adw::Toast::new(&empty_message));
                }
                Ok(tracks) => {
                    let queue = tracks
                        .into_iter()
                        .map(|track| path_from_database_key(&track.file_path))
                        .collect::<Vec<_>>();
                    if let Err(error) = result_engine
                        .set_shuffle(shuffle_enabled)
                        .and_then(|()| result_engine.set_queue_at(queue, 0))
                        .and_then(|()| result_engine.play())
                    {
                        tracing::warn!(
                            %error,
                            collection = collection_name,
                            action,
                            "Could not start collection playback"
                        );
                        result_toasts.add_toast(adw::Toast::new(&failure_message));
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        collection = collection_name,
                        action,
                        "Could not load collection tracks"
                    );
                    result_toasts.add_toast(adw::Toast::new(&failure_message));
                }
            });
        });
    }
}

fn make_entity_tracks_page(
    back_label: &str,
    model: &gtk::StringList,
    view: &impl IsA<gtk::Widget>,
    load_more: &gtk::Button,
    grid_views: &mut Vec<gtk::GridView>,
) -> (
    adw::Clamp,
    gtk::Button,
    gtk::Label,
    gtk::Label,
    gtk::Button,
    gtk::Button,
) {
    let page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&page);

    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    heading.set_valign(gtk::Align::Center);
    let back = gtk::Button::with_label(back_label);
    back.add_css_class("flat");

    let text = gtk::Box::new(gtk::Orientation::Vertical, TRACK_DETAIL_HEADING_SPACING);
    text.set_hexpand(true);
    let title = gtk::Label::new(Some("Tracks"));
    title.add_css_class("title-1");
    title.set_xalign(0.0);
    configure_ellipsized_label(&title);
    let subtitle = gtk::Label::new(Some(""));
    subtitle.add_css_class("dimmed");
    subtitle.set_xalign(0.0);
    configure_wrapped_label(&subtitle);
    subtitle.set_visible(false);
    text.append(&title);
    text.append(&subtitle);
    heading.append(&back);
    heading.append(&text);
    let (actions, play_all, shuffle) = make_collection_playback_actions();
    heading.append(&actions);
    page.append(&heading);
    let collection_content = make_collection_content(
        model,
        view,
        "audio-x-generic-symbolic",
        "No tracks yet",
        "",
        gtk::StackTransitionType::None,
        grid_views,
    );
    let collection_scroll = find_scrolled_window(collection_content.upcast_ref())
        .expect("Entity track page must contain its collection viewport");
    page.append(&collection_content);
    page.append(load_more);

    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    clamp.set_hexpand(true);
    clamp.set_vexpand(true);
    clamp.set_child(Some(&page));
    attach_page_scroll_fallback(&clamp, &collection_scroll);
    (clamp, back, title, subtitle, play_all, shuffle)
}

fn collection_metadata(
    model: &gtk::StringList,
    collection_id: i64,
    kind: ContextCollectionKind,
) -> (String, String) {
    for position in 0..model.n_items() {
        let Some(value) = model.string(position) else {
            continue;
        };
        let mut fields = value.splitn(5, '\t');
        let Some(id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        if id != collection_id {
            continue;
        }
        let name = fields.next().unwrap_or("Collection").to_owned();
        let subtitle = match kind {
            ContextCollectionKind::Album => {
                let artist = fields.next().unwrap_or_default();
                let track_count = fields
                    .next()
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or_default();
                format_album_detail_subtitle(artist, track_count)
            }
            ContextCollectionKind::Artist | ContextCollectionKind::Genre => {
                fields.next().unwrap_or_default().to_owned()
            }
        };
        return (name, subtitle);
    }
    ("Collection".to_owned(), String::new())
}

fn clean_field(value: &str) -> String {
    value.replace(['\t', '\n', '\r'], " ")
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn format_playback_duration(value: Duration, track_duration: Duration) -> String {
    let total_seconds = track_duration.as_secs();
    let seconds = value.as_secs();
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if total_seconds >= 86_400 {
        format!("{days:02}:{hours:02}:{minutes:02}:{seconds:02}")
    } else if total_seconds >= 3_600 {
        let total_hours = value.as_secs() / 3_600;
        format!("{total_hours:02}:{minutes:02}:{seconds:02}")
    } else {
        let total_minutes = value.as_secs() / 60;
        format!("{total_minutes:02}:{seconds:02}")
    }
}

fn format_total_playback_duration(duration: Option<Duration>) -> String {
    duration
        .map(|duration| format_playback_duration(duration, duration))
        .unwrap_or_default()
}

fn is_lossy_audio_codec(codec: &str) -> bool {
    let normalized_codec = codec
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect::<String>();
    [
        "MP1",
        "MP2",
        "MPA",
        "MP3",
        "MPEGLAYER1",
        "MPEGLAYER2",
        "MPEGLAYER3",
        "MPEGAUDIOLAYER1",
        "MPEGAUDIOLAYER2",
        "MPEGAUDIOLAYER3",
        "AAC",
        "AC3",
        "EAC3",
        "VORBIS",
        "OPUS",
        "MUSEPACK",
        "MPC",
        "SPEEX",
        "AMR",
        "ATRAC",
        "WMA1",
        "WMA2",
        "WMAV1",
        "WMAV2",
        "WMAPRO",
        "ADPCM",
        "G722",
        "G726",
        "GSM",
        "ACELP",
    ]
    .iter()
    .any(|needle| normalized_codec.contains(needle))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FeedbackDetailItem {
    Section(&'static str),
    Row(String, String),
    Note(String),
}

const FEEDBACK_PILL_CLASSES: [&str; 5] = [
    "feedback-pill-neutral",
    "feedback-pill-source-success",
    "feedback-pill-source-standard",
    "feedback-pill-source-caution",
    "feedback-pill-source-warning",
];

fn set_feedback_badge_class(label: &gtk::Label, class: &str) {
    for previous in FEEDBACK_PILL_CLASSES {
        label.remove_css_class(previous);
    }
    label.add_css_class(class);
}

fn attach_feedback_dialog(
    label: &gtk::Label,
    parent: &impl IsA<gtk::Widget>,
    title: &str,
    tooltip: &str,
) -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_min_content_height(120);
    scroll.set_max_content_height(560);
    scroll.set_size_request(460, -1);
    scroll.set_child(Some(&content));

    let toolbar = adw::ToolbarView::new();
    let header_bar = adw::HeaderBar::new();
    let copy_button = gtk::Button::with_label("Copy All");
    copy_button.add_css_class("flat");
    copy_button.set_tooltip_text(Some("Copy all details to the clipboard"));
    let parent_for_copy = parent.downgrade();
    let content_for_copy = content.clone();
    let copy_title = title.to_owned();
    copy_button.connect_clicked(move |_| {
        let Some(parent) = parent_for_copy.upgrade() else {
            return;
        };
        let details = feedback_dialog_copy_text(&content_for_copy);
        if !details.is_empty() {
            parent
                .display()
                .clipboard()
                .set_text(&format!("{copy_title}\n\n{details}"));
        }
    });
    header_bar.pack_end(&copy_button);
    toolbar.add_top_bar(&header_bar);
    toolbar.set_content(Some(&scroll));

    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_follows_content_size(true);
    dialog.set_presentation_mode(adw::DialogPresentationMode::Floating);
    dialog.set_child(Some(&toolbar));

    label.set_can_target(true);
    label.set_focusable(true);
    label.set_tooltip_text(Some(tooltip));

    let parent_for_click = parent.downgrade();
    let dialog_for_click = dialog.clone();
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.connect_released(move |_, _, _, _| {
        if let Some(parent) = parent_for_click.upgrade() {
            dialog_for_click.present(Some(&parent));
        }
    });
    label.add_controller(click);

    let parent_for_key = parent.downgrade();
    let key_dialog = dialog;
    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed(move |_, key, _, _| {
        if matches!(
            key,
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter | gtk::gdk::Key::space
        ) {
            if let Some(parent) = parent_for_key.upgrade() {
                key_dialog.present(Some(&parent));
            }
            gtk::glib::Propagation::Stop
        } else {
            gtk::glib::Propagation::Proceed
        }
    });
    label.add_controller(key_controller);

    content
}

fn feedback_dialog_copy_text(content: &gtk::Box) -> String {
    let mut lines = Vec::new();
    let mut child = content.first_child();

    while let Some(widget) = child {
        if let Ok(label) = widget.clone().downcast::<gtk::Label>() {
            let text = label.text();
            if !text.is_empty() {
                lines.push(text.to_string());
            }
        } else if let Ok(row) = widget.clone().downcast::<gtk::Box>() {
            let key = row
                .first_child()
                .and_then(|child| child.downcast::<gtk::Label>().ok());
            let value = row
                .last_child()
                .and_then(|child| child.downcast::<gtk::Label>().ok());
            if let (Some(key), Some(value)) = (key, value) {
                lines.push(format!("{}: {}", key.text(), value.text()));
            }
        }

        child = widget.next_sibling();
    }

    lines.join("\n")
}

fn update_feedback_dialog_content(content: &gtk::Box, details: Vec<FeedbackDetailItem>) {
    while let Some(child) = content.first_child() {
        content.remove(&child);
    }

    for detail in details {
        match detail {
            FeedbackDetailItem::Section(title) => {
                let section = gtk::Label::new(Some(title));
                section.set_xalign(0.0);
                section.set_hexpand(true);
                section.add_css_class("caption");
                section.add_css_class("feedback-dialog-section");
                content.append(&section);
            }
            FeedbackDetailItem::Row(key, value) => {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
                row.set_hexpand(true);
                row.set_halign(gtk::Align::Fill);
                row.set_valign(gtk::Align::Start);
                row.add_css_class("feedback-dialog-row");

                let key_label = gtk::Label::new(Some(&key));
                key_label.set_xalign(0.0);
                key_label.set_halign(gtk::Align::Start);
                key_label.set_valign(gtk::Align::Start);
                key_label.set_width_chars(18);
                key_label.set_max_width_chars(22);
                key_label.set_wrap(true);
                key_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                key_label.add_css_class("feedback-dialog-key");

                let value_label = gtk::Label::new(Some(&value));
                value_label.set_xalign(1.0);
                value_label.set_halign(gtk::Align::Fill);
                value_label.set_valign(gtk::Align::Start);
                value_label.set_hexpand(true);
                value_label.set_width_chars(14);
                value_label.set_max_width_chars(32);
                value_label.set_wrap(true);
                value_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                value_label.set_selectable(true);
                value_label.add_css_class("feedback-dialog-value");

                row.append(&key_label);
                row.append(&value_label);
                content.append(&row);
            }
            FeedbackDetailItem::Note(note) => {
                let note_label = gtk::Label::new(Some(&note));
                note_label.set_xalign(0.0);
                note_label.set_halign(gtk::Align::Fill);
                note_label.set_hexpand(true);
                note_label.set_wrap(true);
                note_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
                note_label.add_css_class("feedback-dialog-note");
                content.append(&note_label);
            }
        }
    }
}

const PLAYBACK_CAPSULE_LABELS: [&str; 20] = [
    "Bit-Perfect",
    "Exclusive",
    "Native",
    "Error",
    "Connecting",
    "Negotiating",
    "PCM",
    "Unavailable",
    "Hi-Res",
    "Hi-Res Unconfirmed",
    "CD Quality",
    "Standard",
    "High Bitrate",
    "Mid Bitrate",
    "Low Bitrate",
    "Very Low Bitrate",
    "Transcoded",
    "Upsampled",
    "Bandwidth Cut",
    "Unverified",
];

fn configure_playback_capsule(label: &gtk::Label) {
    let width = PLAYBACK_CAPSULE_LABELS
        .iter()
        .map(|text| label.create_pango_layout(Some(text)).pixel_size().0)
        .max()
        .unwrap_or_default();

    label.set_xalign(0.5);
    label.set_halign(gtk::Align::End);
    label.set_hexpand(false);
    label.set_single_line_mode(true);
    label.set_size_request(width, -1);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(label);
}

fn playback_output_badge_class(_status: &str) -> &'static str {
    "feedback-pill-neutral"
}

fn source_quality_capsule_label(report: Option<&SourceQualityReport>) -> String {
    report
        .map(|report| {
            match report.verdict {
                SourceQualityVerdict::HiRes => "Hi-Res",
                SourceQualityVerdict::HiResNotConfirmed => "Hi-Res Unconfirmed",
                SourceQualityVerdict::CdQuality => "CD Quality",
                SourceQualityVerdict::StandardQuality => "Standard",
                SourceQualityVerdict::HighBitrateLossy => "High Bitrate",
                SourceQualityVerdict::MediumBitrateLossy => "Mid Bitrate",
                SourceQualityVerdict::LowBitrateLossy => "Low Bitrate",
                SourceQualityVerdict::VeryLowBitrateLossy => "Very Low Bitrate",
                SourceQualityVerdict::LossyTranscodeSuspected => "Transcoded",
                SourceQualityVerdict::UpsampledTranscodeSuspected => "Upsampled",
                SourceQualityVerdict::ReducedBandwidthLossySuspected => "Bandwidth Cut",
                SourceQualityVerdict::PaddedBitDepthSuspected => "Padded Bit Depth",
                SourceQualityVerdict::Unverified => "Unverified",
            }
            .to_owned()
        })
        .unwrap_or_else(|| "Unverified".to_owned())
}

fn source_quality_badge_class(report: Option<&SourceQualityReport>) -> &'static str {
    match report.map(|report| report.verdict) {
        Some(SourceQualityVerdict::HiRes | SourceQualityVerdict::CdQuality) => {
            "feedback-pill-source-success"
        }
        Some(SourceQualityVerdict::StandardQuality | SourceQualityVerdict::HighBitrateLossy) => {
            "feedback-pill-source-standard"
        }
        Some(
            SourceQualityVerdict::HiResNotConfirmed | SourceQualityVerdict::MediumBitrateLossy,
        ) => "feedback-pill-source-caution",
        Some(
            SourceQualityVerdict::LossyTranscodeSuspected
            | SourceQualityVerdict::UpsampledTranscodeSuspected
            | SourceQualityVerdict::ReducedBandwidthLossySuspected
            | SourceQualityVerdict::PaddedBitDepthSuspected
            | SourceQualityVerdict::LowBitrateLossy
            | SourceQualityVerdict::VeryLowBitrateLossy,
        ) => "feedback-pill-source-warning",
        Some(SourceQualityVerdict::Unverified) | None => "feedback-pill-neutral",
    }
}

fn set_source_quality_badge_class(label: &gtk::Label, report: Option<&SourceQualityReport>) {
    let class = source_quality_badge_class(report);
    set_feedback_badge_class(label, "feedback-pill-neutral");
    if class == "feedback-pill-neutral" {
        label.add_css_class("dimmed");
    } else {
        label.remove_css_class("dimmed");
        label.add_css_class(class);
    }
}

fn pcm_sample_format_label(sample_format: PcmSampleFormat) -> String {
    if sample_format.is_float() {
        format!("{}-bit Float", sample_format.bits_per_sample())
    } else {
        format!("{}-bit PCM", sample_format.bits_per_sample())
    }
}

fn channel_count_label(channels: usize) -> String {
    match channels {
        1 => "Mono".to_owned(),
        2 => "Stereo".to_owned(),
        count => format!("{count} channels"),
    }
}

fn audio_output_state_label(state: AudioOutputState) -> &'static str {
    match state {
        AudioOutputState::Idle => "Idle",
        AudioOutputState::Disconnected => "Disconnected",
        AudioOutputState::Connecting => "Connecting",
        AudioOutputState::Ready => "Ready",
        AudioOutputState::Paused => "Paused",
        AudioOutputState::Failed => "Failed",
    }
}

fn alsa_native_pcm_format_preserves_source(
    source_sample_format: PcmSampleFormat,
    output_sample_format: PcmSampleFormat,
) -> bool {
    source_sample_format == output_sample_format
        || (!source_sample_format.is_float()
            && !output_sample_format.is_float()
            && output_sample_format.bits_per_sample() > source_sample_format.bits_per_sample())
}

fn playback_output_status_detail_text(
    has_track: bool,
    playback_failed: bool,
    output: &AudioOutputStatus,
) -> &'static str {
    if !has_track {
        return "";
    }

    if playback_failed || output.error.is_some() || output.state == AudioOutputState::Failed {
        return "Error";
    }

    match output.state {
        AudioOutputState::Idle => "Idle",
        AudioOutputState::Disconnected => "Unavailable",
        AudioOutputState::Connecting => "Connecting",
        AudioOutputState::Failed => "Error",
        AudioOutputState::Ready | AudioOutputState::Paused => {
            if output.sample_rate.is_none_or(|rate| rate == 0)
                || output.channels.is_none_or(|channels| channels == 0)
                || output.sample_format.is_none()
            {
                "Negotiating"
            } else if (output.backend == AudioBackendKind::AlsaDirect
                && output.bit_perfect
                && output.native_pcm
                && output.source_sample_format.is_some())
                || (output.backend == AudioBackendKind::PipeWire
                    && output.bit_perfect
                    && output.exclusive_pcm_verified
                    && output.native_pcm)
            {
                "Bit-Perfect"
            } else if output.backend == AudioBackendKind::PipeWire
                && output.exclusive_pcm_verified
                && output.native_pcm
            {
                "Exclusive PCM"
            } else if output.native_pcm
                && output
                    .source_sample_format
                    .is_some_and(|source_format| match output.backend {
                        AudioBackendKind::PipeWire => true,
                        AudioBackendKind::AlsaDirect => {
                            output.sample_format.is_some_and(|output_format| {
                                alsa_native_pcm_format_preserves_source(
                                    source_format,
                                    output_format,
                                )
                            })
                        }
                    })
            {
                "Native PCM"
            } else {
                "PCM"
            }
        }
    }
}

fn playback_output_status_text(
    has_track: bool,
    playback_failed: bool,
    output: &AudioOutputStatus,
) -> &'static str {
    match playback_output_status_detail_text(has_track, playback_failed, output) {
        "Native PCM" => "Native",
        "Exclusive PCM" => "Exclusive",
        status => status,
    }
}

fn hardware_volume_status(
    output: &AudioOutputStatus,
) -> (&'static str, &'static str, &'static str) {
    if output.error.is_some() {
        return ("Unavailable", "error", "Output failed.");
    }

    match output.state {
        AudioOutputState::Idle => ("Idle", "dimmed", "Play audio to check ALSA mixer support."),
        AudioOutputState::Disconnected => ("Unavailable", "error", "Output disconnected."),
        AudioOutputState::Connecting => ("Checking", "accent", "Checking ALSA mixer."),
        AudioOutputState::Failed => ("Unavailable", "error", "Output failed."),
        AudioOutputState::Ready | AudioOutputState::Paused => {
            if output.backend != AudioBackendKind::AlsaDirect {
                (
                    "N/A",
                    "dimmed",
                    "PipeWire output does not use the ALSA mixer.",
                )
            } else if output.native_pcm_requested && output.hardware_volume {
                (
                    "Available",
                    "accent",
                    "ALSA exposes a playback-volume control; Neyva leaves it unchanged in Native PCM mode.",
                )
            } else if output.native_pcm_requested {
                (
                    "Not detected",
                    "warning",
                    "No ALSA mixer playback-volume control was detected.",
                )
            } else if output.hardware_volume {
                ("Active", "success", "ALSA mixer playback volume is active.")
            } else {
                (
                    "Software fallback",
                    "warning",
                    "ALSA mixer volume is unavailable; software volume is active.",
                )
            }
        }
    }
}

fn format_sample_rate(sample_rate: f64) -> String {
    let rate = format!("{:.3}", sample_rate / 1_000.0);
    let rate = rate.trim_end_matches('0').trim_end_matches('.');
    format!("{rate} kHz")
}

fn format_pipewire_graph_rate_status(
    graph_rate: PipeWireGraphRateStatus,
    source_sample_rate: u32,
) -> String {
    match graph_rate {
        PipeWireGraphRateStatus::NotRequested => {
            "Graph-clock verification not requested".to_owned()
        }
        PipeWireGraphRateStatus::Pending => "Graph-clock verification pending".to_owned(),
        PipeWireGraphRateStatus::Unavailable => "PipeWire graph-clock rate unavailable".to_owned(),
        PipeWireGraphRateStatus::Observed {
            numerator,
            denominator,
            matches_source,
            stable,
        } if numerator > 0 && denominator > 0 => {
            let graph_rate = format_sample_rate(f64::from(denominator) / f64::from(numerator));
            if matches_source && stable {
                format!("Graph clock {graph_rate} (stable source-rate match)")
            } else if matches_source {
                format!("Graph clock {graph_rate} (confirming source-rate match)")
            } else {
                format!(
                    "Graph clock {graph_rate} (does not match {} source)",
                    format_sample_rate(f64::from(source_sample_rate))
                )
            }
        }
        PipeWireGraphRateStatus::Observed { .. } => "PipeWire graph-clock rate invalid".to_owned(),
    }
}

fn format_output_status_details(
    status: &AudioOutputStatus,
    playback_status: &str,
    playback_error: Option<&str>,
) -> Vec<FeedbackDetailItem> {
    let mut details = vec![
        FeedbackDetailItem::Section("OUTPUT"),
        FeedbackDetailItem::Row(
            "Backend".to_owned(),
            match status.backend {
                AudioBackendKind::PipeWire => "PipeWire".to_owned(),
                AudioBackendKind::AlsaDirect => "ALSA".to_owned(),
            },
        ),
        FeedbackDetailItem::Row(
            "State".to_owned(),
            audio_output_state_label(status.state).to_owned(),
        ),
        FeedbackDetailItem::Row(
            "Playback status".to_owned(),
            if playback_status.is_empty() {
                audio_output_state_label(status.state).to_owned()
            } else {
                playback_status.to_owned()
            },
        ),
    ];

    if let Some(device) = status.device.as_deref().filter(|device| !device.is_empty()) {
        details.push(FeedbackDetailItem::Row(
            "Output device".to_owned(),
            device.to_owned(),
        ));
    }

    details.push(FeedbackDetailItem::Section("NEGOTIATED PCM"));
    if let Some(sample_format) = status.sample_format {
        details.push(FeedbackDetailItem::Row(
            "Output format".to_owned(),
            pcm_sample_format_label(sample_format),
        ));
    }
    if let Some(sample_rate) = status.sample_rate.filter(|rate| *rate > 0) {
        details.push(FeedbackDetailItem::Row(
            "Sample rate".to_owned(),
            format_sample_rate(f64::from(sample_rate)),
        ));
    }
    if let Some(channels) = status.channels.filter(|channels| *channels > 0) {
        details.push(FeedbackDetailItem::Row(
            "Channels".to_owned(),
            channel_count_label(channels),
        ));
    }
    if let Some(source_format) = status.source_sample_format {
        details.push(FeedbackDetailItem::Row(
            "Source PCM".to_owned(),
            pcm_sample_format_label(source_format),
        ));
    }

    details.push(FeedbackDetailItem::Section("PROCESSING"));
    let output_active = matches!(
        status.state,
        AudioOutputState::Ready | AudioOutputState::Paused
    );
    details.push(FeedbackDetailItem::Row(
        "Native PCM".to_owned(),
        if output_active && status.native_pcm {
            "Active".to_owned()
        } else if output_active && status.native_pcm_requested {
            "Format converted".to_owned()
        } else if status.native_pcm_requested {
            "Requested".to_owned()
        } else {
            "Inactive".to_owned()
        },
    ));
    details.push(FeedbackDetailItem::Row(
        "Neyva DSP / volume".to_owned(),
        if output_active && status.native_pcm_requested {
            "Bypassed".to_owned()
        } else if status.native_pcm_requested {
            "Requested".to_owned()
        } else {
            "Standard".to_owned()
        },
    ));

    details.push(FeedbackDetailItem::Section("VERIFICATION"));
    match status.backend {
        AudioBackendKind::PipeWire => {
            details.push(FeedbackDetailItem::Row(
                "Exclusive PCM".to_owned(),
                if status.exclusive_pcm_verified {
                    "Verified".to_owned()
                } else {
                    "Not verified".to_owned()
                },
            ));
            details.push(FeedbackDetailItem::Row(
                "Hardware path".to_owned(),
                if status.hardware_path_verified {
                    "Verified".to_owned()
                } else {
                    "Not verified".to_owned()
                },
            ));
            details.push(FeedbackDetailItem::Row(
                "Graph clock".to_owned(),
                format_pipewire_graph_rate_status(
                    status.pipewire_graph_rate,
                    status.sample_rate.unwrap_or_default(),
                ),
            ));
            details.push(FeedbackDetailItem::Note(
                "Verifies the stream, graph clock, and exposed sink path, not the DAC's physical output.".to_owned(),
            ));
        }
        AudioBackendKind::AlsaDirect => {
            details.push(FeedbackDetailItem::Row(
                "Bit-Perfect".to_owned(),
                if status.bit_perfect {
                    "Verified".to_owned()
                } else {
                    "Not verified".to_owned()
                },
            ));
            details.push(FeedbackDetailItem::Row(
                "Channel map".to_owned(),
                match status.alsa_channel_map_verified {
                    Some(true) => "Verified",
                    Some(false) => "Not verified",
                    None => "Not checked",
                }
                .to_owned(),
            ));
            let hardware_volume = hardware_volume_status(status);
            details.push(FeedbackDetailItem::Row(
                "ALSA mixer volume".to_owned(),
                hardware_volume.0.to_owned(),
            ));
            details.push(FeedbackDetailItem::Note(
                "Bit-Perfect verifies the PCM path and channel map, not source provenance or the DAC's physical output.".to_owned(),
            ));
        }
    }

    details.push(FeedbackDetailItem::Section("PLAYBACK HEALTH"));
    details.push(FeedbackDetailItem::Row(
        "Underruns".to_owned(),
        status.underruns.to_string(),
    ));
    if let Some(error) = playback_error.or(status.error.as_deref()) {
        details.push(FeedbackDetailItem::Note(format!("Playback error: {error}")));
    }

    details
}

fn source_codec_label(track: &ScannedTrack) -> String {
    let codec = track
        .codec
        .as_deref()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if codec.contains("PCM") {
        return match track
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "wav" | "wave" => "WAV".to_owned(),
            "aif" | "aiff" => "AIFF".to_owned(),
            _ => "PCM".to_owned(),
        };
    }

    [
        ("FLAC", "FLAC"),
        ("ALAC", "ALAC"),
        ("MPEG_AUDIO_LAYER_1", "MP1"),
        ("MPEG_LAYER_1", "MP1"),
        ("MP1", "MP1"),
        ("MPEG_AUDIO_LAYER_2", "MP2"),
        ("MPEG_LAYER_2", "MP2"),
        ("MP2", "MP2"),
        ("MPEG_AUDIO_LAYER_3", "MP3"),
        ("MPEG_LAYER_3", "MP3"),
        ("MP3", "MP3"),
        ("AAC", "AAC"),
        ("MPA", "MP3"),
        ("EAC3", "E-AC-3"),
        ("AC3", "AC3"),
        ("VORBIS", "Vorbis"),
        ("OPUS", "Opus"),
        ("MUSEPACK", "Musepack"),
        ("MPC", "Musepack"),
        ("SPEEX", "Speex"),
        ("AMR_NB", "AMR-NB"),
        ("AMR_WB", "AMR-WB"),
        ("AMR", "AMR"),
        ("ATRAC", "ATRAC"),
        ("WMA_LOSSLESS", "WMA Lossless"),
        ("WMA_PRO", "WMA Pro"),
        ("WMAV1", "WMA"),
        ("WMAV2", "WMA"),
        ("WMA1", "WMA"),
        ("WMA2", "WMA"),
        ("ADPCM", "ADPCM"),
        ("G722", "G.722"),
        ("G726", "G.726"),
        ("GSM", "GSM"),
        ("ACELP", "ACELP"),
        ("WAVPACK", "WavPack"),
        ("APE", "APE"),
        ("TTA", "TTA"),
        ("TRUEHD", "TrueHD"),
        ("RALF", "RALF"),
        ("PCM", "PCM"),
    ]
    .iter()
    .find_map(|(needle, label)| codec.contains(needle).then_some(*label))
    .map(str::to_owned)
    .unwrap_or_else(|| {
        track
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_uppercase)
            .filter(|extension| !extension.is_empty())
            .unwrap_or_else(|| "Audio".to_owned())
    })
}

fn is_lossless_audio_codec(codec: &str) -> bool {
    let normalized_codec = codec
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect::<String>();
    [
        "FLAC",
        "ALAC",
        "MONKEYSAUDIO",
        "APE",
        "RALF",
        "TTA",
        "TRUEHD",
        "WAVPACK",
        "WMALOSSLESS",
        "PCM",
    ]
    .iter()
    .any(|needle| normalized_codec.contains(needle))
}

fn format_track_audio_info(
    track: &ScannedTrack,
    source_quality: Option<&SourceQualityReport>,
) -> String {
    let codec = track.codec.as_deref().unwrap_or_default();
    let lossy = is_lossy_audio_codec(codec);
    let lossless = is_lossless_audio_codec(codec)
        || source_quality.is_some_and(|report| report.source_is_lossless_codec);
    let source_class = if lossy {
        "Lossy"
    } else if lossless {
        "Lossless"
    } else {
        "Unknown"
    };
    format!("{source_class} {}", source_codec_label(track))
}

fn format_source_quality_details(
    track: Option<&ScannedTrack>,
    source_quality: Option<&SourceQualityReport>,
) -> Vec<FeedbackDetailItem> {
    let mut details = vec![FeedbackDetailItem::Section("SOURCE FORMAT")];

    if let Some(track) = track {
        let container = track
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_uppercase)
            .filter(|extension| !extension.is_empty())
            .unwrap_or_else(|| "Unknown".to_owned());
        details.push(FeedbackDetailItem::Row("Container".to_owned(), container));
        details.push(FeedbackDetailItem::Row(
            "Codec".to_owned(),
            format_track_audio_info(track, source_quality),
        ));
        if track.file_size_bytes > 0 {
            details.push(FeedbackDetailItem::Row(
                "File size".to_owned(),
                format_cache_size(track.file_size_bytes),
            ));
        }
        if let Some(duration_ms) = track
            .duration_ms
            .and_then(|value| u64::try_from(value).ok())
        {
            details.push(FeedbackDetailItem::Row(
                "Duration".to_owned(),
                format_duration(Duration::from_millis(duration_ms)),
            ));
        }
    } else {
        details.push(FeedbackDetailItem::Row(
            "Container and codec".to_owned(),
            "Source metadata unavailable".to_owned(),
        ));
    }

    let sample_format = source_quality
        .map(|report| pcm_sample_format_label(report.sample_format))
        .or_else(|| track.and_then(|track| track.bit_depth.map(|depth| format!("{depth}-bit"))));
    let sample_rate = source_quality
        .map(|report| report.sample_rate)
        .or_else(|| track.and_then(|track| track.sample_rate));
    let channels = source_quality
        .map(|report| report.channels)
        .or_else(|| track.and_then(|track| track.channels.map(|count| count as usize)));

    if let Some(sample_format) = sample_format {
        details.push(FeedbackDetailItem::Row(
            "Sample format".to_owned(),
            sample_format,
        ));
    }
    if let Some(report) = source_quality
        && let Some(effective_bits) = report.effective_bit_depth
        && effective_bits < report.sample_format.bits_per_sample()
    {
        details.push(FeedbackDetailItem::Row(
            "Effective bit depth".to_owned(),
            format!(
                "{effective_bits}-bit (stored as {}-bit)",
                report.sample_format.bits_per_sample()
            ),
        ));
    }
    if let Some(sample_rate) = sample_rate {
        details.push(FeedbackDetailItem::Row(
            "Sample rate".to_owned(),
            format_sample_rate(f64::from(sample_rate)),
        ));
    }
    if let Some(channels) = channels {
        details.push(FeedbackDetailItem::Row(
            "Channels".to_owned(),
            channel_count_label(channels),
        ));
    }

    details.push(FeedbackDetailItem::Section("SIGNAL ANALYSIS"));
    if let Some(report) = source_quality {
        details.push(FeedbackDetailItem::Row(
            "Assessment".to_owned(),
            report.quality_label().to_owned(),
        ));
        if let Some(bitrate) = report.estimated_bitrate_kbps {
            details.push(FeedbackDetailItem::Row(
                "Estimated average bitrate".to_owned(),
                format!("~{bitrate} kbps"),
            ));
        }
        details.push(FeedbackDetailItem::Row(
            "Analyzed duration".to_owned(),
            format!("{:.1} seconds", report.analyzed_seconds),
        ));
        details.push(FeedbackDetailItem::Row(
            "FFT windows".to_owned(),
            report.analysis_windows.to_string(),
        ));
        if let Some(cutoff_hz) = report.spectral_cutoff_hz {
            details.push(FeedbackDetailItem::Row(
                "Spectral cutoff".to_owned(),
                format!("{:.1} kHz", cutoff_hz as f32 / 1_000.0),
            ));
        }
        if let Some(drop_db) = report.cutoff_drop_db {
            details.push(FeedbackDetailItem::Row(
                "Cutoff drop".to_owned(),
                format!("{drop_db:.1} dB"),
            ));
        }
        if let Some(level_dbfs) = report.post_cutoff_level_dbfs {
            details.push(FeedbackDetailItem::Row(
                "Level above cutoff".to_owned(),
                format!("{level_dbfs:.1} dBFS/bin"),
            ));
        }
        if let Some(level_dbfs) = report.high_band_level_dbfs {
            details.push(FeedbackDetailItem::Row(
                "Content above 22.05 kHz".to_owned(),
                format!("{level_dbfs:.1} dBFS/bin"),
            ));
        }
    } else {
        details.push(FeedbackDetailItem::Row(
            "Assessment".to_owned(),
            "Unverified".to_owned(),
        ));
        details.push(FeedbackDetailItem::Note(
            "Signal analysis is unavailable for this track.".to_owned(),
        ));
    }

    details.push(FeedbackDetailItem::Note(
        "Spectral analysis is heuristic. It can flag suspicious bandwidth patterns, but cannot prove the original recording or master.".to_owned(),
    ));
    details
}

fn track_row(track: &LibraryTrack) -> String {
    let artist = track.artist.as_deref().unwrap_or("Unknown artist");
    let album = track.album.as_deref().unwrap_or("Unknown album");
    let duration = track
        .duration_ms
        .map(|milliseconds| format_duration(Duration::from_millis(milliseconds.max(0) as u64)))
        .unwrap_or_else(|| "--:--".to_owned());
    format!(
        "{}\t{}\t{} · {}\t{}\t{}",
        track.id,
        clean_field(&track.title),
        clean_field(artist),
        clean_field(album),
        duration,
        clean_field(&track.file_path)
    )
}

fn playlist_track_row(playlist_id: i64, track: &LibraryTrack) -> String {
    let row = track_row(track);
    let mut fields = row.splitn(5, '\t');
    let _track_id = fields.next();
    let title = fields.next().unwrap_or_default();
    let details = fields.next().unwrap_or_default();
    let duration = fields.next().unwrap_or_default();
    let path = fields.next().unwrap_or_default();
    format!(
        "{playlist_id}:{}\t{title}\t{details}\t{duration}\t{path}",
        track.id
    )
}

fn move_playlist_track_model_entry(
    model: &gtk::StringList,
    playlist_id: i64,
    track_id: i64,
    move_up: bool,
) -> bool {
    let prefix = format!("{playlist_id}:{track_id}\t");
    let Some(position) = (0..model.n_items()).find(|position| {
        model
            .string(*position)
            .is_some_and(|value| value.starts_with(&prefix))
    }) else {
        return false;
    };
    let target = if move_up {
        let Some(target) = position.checked_sub(1) else {
            return false;
        };
        target
    } else {
        position + 1
    };
    if target >= model.n_items() {
        return false;
    }
    let Some(value) = model.string(position).map(|value| value.to_string()) else {
        return false;
    };
    model.remove(position);
    model.splice(target, 0, &[&value]);
    true
}

fn receive_result<T, F>(receiver: Receiver<std::result::Result<T, String>>, callback: F)
where
    T: Send + 'static,
    F: FnOnce(std::result::Result<T, String>) + 'static,
{
    let mut callback = Some(callback);
    gtk::glib::timeout_add_local(Duration::from_millis(16), move || {
        match receiver.try_recv() {
            Ok(result) => {
                if let Some(callback) = callback.take() {
                    callback(result);
                }
                gtk::glib::ControlFlow::Break
            }
            Err(TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
            Err(TryRecvError::Disconnected) => {
                if let Some(callback) = callback.take() {
                    callback(Err(
                        "Background worker stopped before returning a result".to_owned()
                    ));
                }
                gtk::glib::ControlFlow::Break
            }
        }
    });
}

fn effective_track_search_query(query: &str) -> &str {
    let query = query.trim();
    let character_count = query
        .chars()
        .filter(|character| !character.is_whitespace())
        .count();

    if character_count >= 3 { query } else { "" }
}

fn refresh_tracks(
    worker: &DatabaseWorker,
    model: &gtk::StringList,
    state: &Rc<RefCell<TrackPageState>>,
    query: &str,
    append: bool,
) -> anyhow::Result<()> {
    let (active_query, cursor, generation) = {
        let mut page = state.borrow_mut();
        if append {
            if !page.has_more || page.loading_more {
                return Ok(());
            }
            page.loading_more = true;
            (page.query.clone(), page.cursor.clone(), page.generation)
        } else {
            page.generation = page.generation.wrapping_add(1);
            page.loading_more = false;
            page.query = query.to_owned();
            page.cursor = None;
            page.has_more = false;
            (page.query.clone(), None, page.generation)
        }
    };

    let receiver = match worker
        .submit(move |database| database.search_tracks_page(&active_query, PAGE_SIZE, cursor))
    {
        Ok(receiver) => receiver,
        Err(error) => {
            if append {
                state.borrow_mut().loading_more = false;
            }
            return Err(error);
        }
    };
    let model = model.clone();
    let state = Rc::clone(state);
    receive_result(receiver, move |result| {
        let mut page = state.borrow_mut();
        if page.generation != generation {
            return;
        }
        page.loading_more = false;
        match result {
            Ok(page_result) => {
                page.cursor = page_result.next_cursor;
                page.has_more = page.cursor.is_some();
                let tracks = page_result.tracks;
                let rows = tracks.iter().map(track_row).collect::<Vec<_>>();
                if append {
                    for row in &rows {
                        model.append(row);
                    }
                } else {
                    page.tracks.clear();
                    let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
                    model.splice(0, model.n_items(), additions.as_slice());
                }
                page.tracks.extend(tracks);
            }
            Err(error) => tracing::warn!(%error, "Could not refresh the music library"),
        }
    });
    Ok(())
}

fn refresh_library_views(
    worker: &DatabaseWorker,
    track_model: &gtk::StringList,
    track_state: &Rc<RefCell<TrackPageState>>,
    album_pager: &CollectionPage,
    artist_pager: &CollectionPage,
    genre_pager: &CollectionPage,
) {
    let query = track_state.borrow().query.clone();
    if let Err(error) = refresh_tracks(worker, track_model, track_state, &query, false) {
        tracing::warn!(%error, "Could not refresh tracks after library import");
    }
    album_pager.refresh();
    artist_pager.refresh();
    genre_pager.refresh();
}

struct LibraryViewModels<'a> {
    track_model: &'a gtk::StringList,
    track_state: &'a Rc<RefCell<TrackPageState>>,
    album_pager: &'a CollectionPage,
    artist_pager: &'a CollectionPage,
    genre_pager: &'a CollectionPage,
    playlist_model: &'a gtk::StringList,
    favorites_pager: &'a PlaylistTrackPage,
}

fn refresh_all_library_views(worker: &DatabaseWorker, views: LibraryViewModels<'_>) {
    refresh_all_library_views_with_options(worker, views, true, true);
}

fn refresh_all_library_views_with_options(
    worker: &DatabaseWorker,
    views: LibraryViewModels<'_>,
    update_favorites_model: bool,
    update_playlist_model: bool,
) {
    refresh_library_views(
        worker,
        views.track_model,
        views.track_state,
        views.album_pager,
        views.artist_pager,
        views.genre_pager,
    );
    if update_playlist_model && let Err(error) = refresh_playlists(worker, views.playlist_model) {
        tracing::warn!(%error, "Could not refresh playlists after library update");
    }
    if update_favorites_model {
        views.favorites_pager.refresh();
    }
}

fn refresh_playlists(worker: &DatabaseWorker, model: &gtk::StringList) -> anyhow::Result<()> {
    let receiver = worker.submit(|database| database.list_playlists())?;
    let model = model.clone();
    receive_result(receiver, move |result| match result {
        Ok(playlists) => {
            let rows = playlists
                .into_iter()
                .filter(|playlist| !playlist.name.eq_ignore_ascii_case(FAVORITES_PLAYLIST))
                .map(|playlist| {
                    format!(
                        "{}\t{}\t{}",
                        playlist.id,
                        clean_field(&playlist.name),
                        format_track_count(playlist.track_count)
                    )
                })
                .collect::<Vec<_>>();
            let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
            model.splice(0, model.n_items(), additions.as_slice());
        }
        Err(error) => tracing::warn!(%error, "Could not refresh playlists"),
    });
    Ok(())
}

const SEARCH_RESULTS_PREVIEW_LIMIT: usize = 5;

fn search_result_section(
    title: &str,
) -> (
    gtk::Box,
    gtk::ListBox,
    gtk::Button,
    Rc<RefCell<Vec<gtk::Button>>>,
) {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    section.set_visible(false);
    let heading_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("title-3");
    heading.set_xalign(0.0);
    heading.set_hexpand(true);
    let see_all = gtk::Button::with_label("See all");
    see_all.add_css_class("flat");
    see_all.add_css_class("caption");
    see_all.set_valign(gtk::Align::Center);
    see_all.set_visible(false);
    heading_row.append(&heading);
    heading_row.append(&see_all);
    let results = gtk::ListBox::new();
    results.set_selection_mode(gtk::SelectionMode::None);
    results.set_show_separators(true);

    let remaining_results = Rc::new(RefCell::new(Vec::new()));
    let results_for_show_all = results.clone();
    let remaining_for_show_all = Rc::clone(&remaining_results);
    see_all.connect_clicked(move |button| {
        let remaining = std::mem::take(&mut *remaining_for_show_all.borrow_mut());
        for result in remaining {
            results_for_show_all.append(&result);
        }
        button.set_visible(false);
    });

    section.append(&heading_row);
    section.append(&results);
    (section, results, see_all, remaining_results)
}

fn append_search_result(
    results: &gtk::ListBox,
    see_all: &gtk::Button,
    remaining_results: &Rc<RefCell<Vec<gtk::Button>>>,
    index: usize,
    button: &gtk::Button,
) {
    if index < SEARCH_RESULTS_PREVIEW_LIMIT {
        results.append(button);
    } else {
        remaining_results.borrow_mut().push(button.clone());
        see_all.set_visible(true);
    }
}

fn search_result_button(title: &str, subtitle: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("flat");
    button.add_css_class("search-result-row");
    button.set_hexpand(true);
    button.set_halign(gtk::Align::Fill);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 3);
    content.set_margin_top(5);
    content.set_margin_bottom(5);
    content.set_margin_start(8);
    content.set_margin_end(8);
    let title_label = gtk::Label::new(Some(title));
    title_label.set_xalign(0.0);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.add_css_class("heading");
    let subtitle_label = gtk::Label::new(Some(subtitle));
    subtitle_label.set_xalign(0.0);
    subtitle_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    subtitle_label.add_css_class("dimmed");
    subtitle_label.add_css_class("caption");
    content.append(&title_label);
    content.append(&subtitle_label);
    button.set_child(Some(&content));
    button
}

fn clear_search_after_selection(
    search_entry: &gtk::SearchEntry,
    search_guard: &Cell<bool>,
    generation: &Cell<u64>,
    debounce: &RefCell<Option<gtk::glib::SourceId>>,
) {
    generation.set(generation.get().wrapping_add(1));
    if let Some(source) = debounce.borrow_mut().take() {
        source.remove();
    }
    if !search_entry.text().is_empty() {
        search_guard.set(true);
        search_entry.set_text("");
    }
}

fn clear_list_box(list: &gtk::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

fn start_track_queue(engine: &Rc<AudioEngine>, selected_path: String, tracks: Vec<LibraryTrack>) {
    let Some(selected_index) = tracks
        .iter()
        .position(|track| track.file_path == selected_path)
    else {
        return;
    };
    let queue = tracks
        .into_iter()
        .map(|track| path_from_database_key(&track.file_path))
        .collect::<Vec<_>>();
    if queue.is_empty() {
        return;
    }
    if let Err(error) = engine
        .set_queue_at(queue, selected_index)
        .and_then(|()| engine.play())
    {
        tracing::warn!(%error, "Could not start playback");
    }
}

fn play_track_page_selection(
    worker: &DatabaseWorker,
    state: &Rc<RefCell<TrackPageState>>,
    engine: &Rc<AudioEngine>,
    track_id: i64,
) {
    let (selected_path, loaded_tracks, query, has_more) = {
        let state = state.borrow();
        let Some(selected) = state.tracks.iter().find(|track| track.id == track_id) else {
            return;
        };
        (
            selected.file_path.clone(),
            state.tracks.clone(),
            state.query.clone(),
            state.has_more,
        )
    };
    if has_more {
        let receiver =
            match worker.submit(move |database| database.search_tracks(&query, QUEUE_LIMIT, 0)) {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(%error, "Could not prepare the playback queue");
                    return;
                }
            };
        let engine = Rc::clone(engine);
        receive_result(receiver, move |result| match result {
            Ok(tracks) => start_track_queue(&engine, selected_path, tracks),
            Err(error) => tracing::warn!(%error, "Could not prepare the playback queue"),
        });
    } else {
        start_track_queue(engine, selected_path, loaded_tracks);
    }
}

fn connect_filtered_track_playback(
    view: &gtk::ListView,
    state: Rc<RefCell<TrackPageState>>,
    engine: Rc<AudioEngine>,
    query: TrackListQuery,
) {
    view.connect_activate(move |_, position| {
        let selected_path = {
            let state = state.borrow();
            let Some(selected) = state.tracks.get(position as usize) else {
                return;
            };
            selected.file_path.clone()
        };
        let receiver = match query() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not prepare collection playback");
                return;
            }
        };
        let engine = Rc::clone(&engine);
        receive_result(receiver, move |result| match result {
            Ok(tracks) => start_track_queue(&engine, selected_path, tracks),
            Err(error) => tracing::warn!(%error, "Could not load collection tracks for playback"),
        });
    });
}

fn read_files_directory(
    location: Option<PathBuf>,
    music_folders: Vec<PathBuf>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Vec<FilesEntry>> {
    let mut entries = Vec::<FilesEntry>::new();
    if let Some(directory) = location {
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("Could not read {}", directory.display()))?
            .flatten()
        {
            if cancelled.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                entries.push((path, true));
            } else if file_type.is_file() && crate::library::scanner::is_audio_candidate(&path) {
                entries.push((path, false));
            }
        }
    } else {
        for folder in music_folders {
            if cancelled.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }
            if folder.is_dir()
                && !folder
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            {
                entries.push((folder, true));
            }
        }
    }

    entries.sort_by_cached_key(|(path, is_directory)| {
        let name = path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new(""))
            .to_string_lossy()
            .to_lowercase();
        (!*is_directory, name)
    });
    Ok(entries)
}

fn start_duration_lookup_worker() -> anyhow::Result<DurationLookupWorker> {
    let (task_sender, task_receiver) = std::sync::mpsc::channel::<PathBuf>();
    let (result_sender, result_receiver) = std::sync::mpsc::channel::<DurationLookupResult>();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);

    std::thread::Builder::new()
        .name("neyva-duration-lookup".to_owned())
        .spawn(move || {
            while let Ok(path) = task_receiver.recv() {
                if worker_cancelled.load(Ordering::Acquire) {
                    break;
                }
                let duration = crate::library::metadata::read_duration_cached(&path)
                    .ok()
                    .flatten();
                if result_sender.send((path, duration)).is_err() {
                    break;
                }
            }
        })
        .context("Could not start duration lookup")?;

    Ok((task_sender, result_receiver, cancelled))
}

fn receive_stream<T, F>(receiver: Receiver<T>, mut callback: F)
where
    T: Send + 'static,
    F: FnMut(T) + 'static,
{
    gtk::glib::timeout_add_local(Duration::from_millis(16), move || {
        for _ in 0..128 {
            match receiver.try_recv() {
                Ok(value) => callback(value),
                Err(TryRecvError::Empty) => return gtk::glib::ControlFlow::Continue,
                Err(TryRecvError::Disconnected) => return gtk::glib::ControlFlow::Break,
            }
        }
        gtk::glib::ControlFlow::Continue
    });
}

fn files_folder_track_paths(entries: &[FilesEntry]) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|(_, is_directory)| !*is_directory)
        .map(|(path, _)| path.clone())
        .collect()
}

fn files_folder_track_index(queue: &[PathBuf], selected_path: &PathBuf) -> Option<usize> {
    queue.iter().position(|path| path == selected_path)
}

fn files_drag_selection_range(anchor: u32, position: u32) -> (u32, u32) {
    let start = anchor.min(position);
    (start, anchor.max(position) - start + 1)
}

fn apply_files_drag_selection(
    selection: &gtk::MultiSelection,
    anchor: u32,
    previous_position: u32,
    position: u32,
    original: &[u32],
) {
    let selected = gtk::Bitset::new_empty();
    let mask = gtk::Bitset::new_empty();
    for index in original {
        selected.add(*index);
        mask.add(*index);
    }
    let (start, n_items) = files_drag_selection_range(anchor, position);
    selected.add_range(start, n_items);

    let (previous_start, previous_count) = files_drag_selection_range(anchor, previous_position);
    mask.add_range(previous_start, previous_count);
    mask.add_range(start, n_items);
    selection.set_selection(&selected, &mask);
}

fn files_visible_row_position_at_point(
    coordinate_space: &impl IsA<gtk::Widget>,
    visible_rows: &FilesVisibleRows,
    x: f64,
    y: f64,
) -> Option<u32> {
    for visible in visible_rows.borrow().values() {
        let (Some(row), Some(item)) = (visible.row.upgrade(), visible.item.upgrade()) else {
            continue;
        };
        let position = item.position();
        if position == gtk::INVALID_LIST_POSITION {
            continue;
        }
        let Some(bounds) = row.compute_bounds(coordinate_space) else {
            continue;
        };
        let left = f64::from(bounds.x());
        let top = f64::from(bounds.y());
        let right = left + f64::from(bounds.width());
        let bottom = top + f64::from(bounds.height());
        if (left..=right).contains(&x) && (top..=bottom).contains(&y) {
            return Some(position);
        }
    }
    None
}

fn files_list_point_hits_action_widget(list: &gtk::ListView, x: f64, y: f64) -> bool {
    let Some(mut picked) = list.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return true;
    };
    loop {
        if picked.downcast_ref::<gtk::Button>().is_some()
            || picked.downcast_ref::<gtk::ToggleButton>().is_some()
        {
            return true;
        }
        if picked.has_css_class("files-browser-row") {
            return false;
        }
        let Some(parent) = picked.parent() else {
            return true;
        };
        picked = parent;
    }
}

fn files_selection_context_target(
    position: u32,
    selection: &gtk::MultiSelection,
    entries: &Rc<RefCell<Vec<FilesEntry>>>,
) -> Option<ContextMenuTarget> {
    let entries = entries.borrow();
    entries.get(position as usize)?;

    if !selection.is_selected(position) {
        selection.unselect_all();
        selection.select_item(position, false);
    }

    let selected = selection.selection();
    let selected_entries = (0..selected.size())
        .filter_map(|index| u32::try_from(index).ok())
        .filter_map(|index| entries.get(selected.nth(index) as usize).cloned())
        .collect::<Vec<_>>();
    let folder_tracks = Arc::new(files_folder_track_paths(entries.as_slice()));
    Some(ContextMenuTarget::FilesSelection {
        selected: selected_entries,
        folder_tracks,
    })
}

fn attach_files_context_menu(
    row: &gtk::Box,
    popover_bin: &gtk::PopoverBin,
    list_item: &gtk::ListItem,
    selection: &gtk::MultiSelection,
    entries: &Rc<RefCell<Vec<FilesEntry>>>,
    context_slot: &WeakContextMenuSlot,
) {
    row.set_focusable(true);

    let keyboard_item = list_item.downgrade();
    let keyboard_row = row.downgrade();
    let keyboard_bin = popover_bin.downgrade();
    let keyboard_selection = selection.clone();
    let keyboard_entries = Rc::clone(entries);
    let keyboard_slot = context_slot.clone();
    let keyboard_controller = gtk::EventControllerKey::new();
    keyboard_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    keyboard_controller.connect_key_pressed(move |_, key, _, state| {
        let opens_context_menu = key == gtk::gdk::Key::Menu
            || (key == gtk::gdk::Key::F10 && state.contains(gtk::gdk::ModifierType::SHIFT_MASK));
        if !opens_context_menu {
            return gtk::glib::Propagation::Proceed;
        }

        let Some(item) = keyboard_item.upgrade() else {
            return gtk::glib::Propagation::Proceed;
        };
        let Some(target) =
            files_selection_context_target(item.position(), &keyboard_selection, &keyboard_entries)
        else {
            return gtk::glib::Propagation::Proceed;
        };
        let (Some(row), Some(popover_bin)) = (keyboard_row.upgrade(), keyboard_bin.upgrade())
        else {
            return gtk::glib::Propagation::Proceed;
        };
        let Some(bounds) = row.compute_bounds(&popover_bin) else {
            return gtk::glib::Propagation::Proceed;
        };
        let x = f64::from(bounds.x() + bounds.width() / 2.0);
        let y = f64::from(bounds.y() + bounds.height() / 2.0);
        let Some(handler) = keyboard_slot
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        else {
            return gtk::glib::Propagation::Proceed;
        };
        handler(target, popover_bin.upcast(), x, y);
        gtk::glib::Propagation::Stop
    });
    row.add_controller(keyboard_controller);

    let context_item = list_item.downgrade();
    let context_selection = selection.clone();
    let context_entries = Rc::clone(entries);
    let context_popover_bin = popover_bin.downgrade();
    let context_slot = context_slot.clone();
    let context_gesture = gtk::GestureClick::new();
    context_gesture.set_button(3);
    context_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    context_gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(item) = context_item.upgrade() else {
            return;
        };
        let Some(target) =
            files_selection_context_target(item.position(), &context_selection, &context_entries)
        else {
            return;
        };
        let (Some(anchor), Some(popover_bin)) = (gesture.widget(), context_popover_bin.upgrade())
        else {
            return;
        };
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let Some(point) = anchor.compute_point(&popover_bin, &point) else {
            return;
        };
        if let Some(handler) = context_slot
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            handler(
                target,
                popover_bin.upcast(),
                f64::from(point.x()),
                f64::from(point.y()),
            );
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    row.add_controller(context_gesture);
}

fn files_surface_point_is_empty(surface: &gtk::Widget, x: f64, y: f64) -> bool {
    let Some(mut picked) = surface.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return true;
    };
    if picked.downcast_ref::<gtk::Paned>().is_some() {
        return false;
    }
    loop {
        if picked.has_css_class("files-browser-row")
            || picked.downcast_ref::<gtk::Button>().is_some()
            || picked.downcast_ref::<gtk::ToggleButton>().is_some()
            || picked.downcast_ref::<gtk::Scrollbar>().is_some()
            || picked.css_name() == "separator"
        {
            return false;
        }
        if picked == *surface {
            return true;
        }
        let Some(parent) = picked.parent() else {
            return true;
        };
        picked = parent;
    }
}

struct FilesListRowContext<'a> {
    duration_sender: &'a FilesDurationSenderSlot,
    duration_labels: &'a FilesDurationLabelSlot,
    duration_cache: &'a FilesDurationCache,
    duration_requests: &'a FilesDurationRequests,
    playback_path: &'a Rc<RefCell<Option<PathBuf>>>,
    playback_playing: &'a Cell<bool>,
    playback_paused: &'a Cell<bool>,
    queue_tracks: &'a FilesQueueTracks,
    row_services: &'a std::rc::Weak<RefCell<Option<ContextMenuServices>>>,
    selection: &'a gtk::MultiSelection,
    entries: &'a Rc<RefCell<Vec<FilesEntry>>>,
}

fn connect_files_track_play(
    button: &gtk::Button,
    list_item: &gtk::ListItem,
    selection: &gtk::MultiSelection,
    entries: &Rc<RefCell<Vec<FilesEntry>>>,
    row_services: &std::rc::Weak<RefCell<Option<ContextMenuServices>>>,
) {
    let item = list_item.downgrade();
    let selection = selection.clone();
    let entries = Rc::clone(entries);
    let services = row_services.clone();
    button.connect_clicked(move |_| {
        let Some(item) = item.upgrade() else {
            return;
        };
        let Some(target) = files_selection_context_target(item.position(), &selection, &entries)
        else {
            return;
        };
        if let Some(services) = services
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            services.play_context_target(target, None);
        }
    });
}

fn bind_files_list_row(
    entry: &FilesEntry,
    row: &gtk::Box,
    list_item: &gtk::ListItem,
    context: FilesListRowContext<'_>,
) {
    let (path, is_directory) = entry;
    while let Some(child) = row.first_child() {
        row.remove(&child);
    }
    row.remove_css_class("track-row");
    row.remove_css_class("playback-active-track");
    row.remove_css_class("track-playing");
    row.set_hexpand(true);
    row.set_halign(gtk::Align::Fill);
    row.set_spacing(12);
    row.set_margin_top(0);
    row.set_margin_bottom(0);
    row.set_margin_start(0);
    row.set_margin_end(0);

    if *is_directory {
        row.set_margin_top(8);
        row.set_margin_bottom(8);
        row.set_margin_start(8);
        row.set_margin_end(8);
        let icon = gtk::Image::from_icon_name("folder-symbolic");
        icon.set_pixel_size(20);
        let title = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| path.display().to_string());
        let name = gtk::Label::new(Some(&title));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        configure_ellipsized_label(&name);
        name.add_css_class("heading");
        row.append(&icon);
        row.append(&name);
        return;
    }

    row.add_css_class("track-row");
    row.set_margin_top(1);
    row.set_margin_bottom(1);
    let play_action_label = files_track_play_action_label(
        context.selection.selection().size(),
        context.selection.is_selected(list_item.position()),
    );
    let (leading, play_button) =
        make_track_leading_icon(row, "audio-x-generic-symbolic", play_action_label);
    let title_text = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string());
    let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
    text.set_hexpand(true);
    text.set_halign(gtk::Align::Fill);
    text.set_valign(gtk::Align::Center);

    let name = gtk::Label::new(Some(&title_text));
    name.add_css_class("heading");
    name.set_xalign(0.0);
    name.set_hexpand(true);
    name.set_halign(gtk::Align::Fill);
    name.set_width_chars(0);
    name.set_single_line_mode(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_track_label(&name);

    let subtitle = gtk::Label::new(Some(&path.display().to_string()));
    subtitle.add_css_class("dimmed");
    subtitle.set_xalign(0.0);
    subtitle.set_hexpand(true);
    subtitle.set_halign(gtk::Align::Fill);
    subtitle.set_width_chars(0);
    subtitle.set_single_line_mode(true);
    subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_track_label(&subtitle);

    text.append(&name);
    text.append(&subtitle);
    text.set_tooltip_text(Some(&path_to_database_key(path)));
    text.set_has_tooltip(false);

    let (actions, queue_button, playlist_button, favorite_button, duration) =
        track_action_controls();
    if let Some(cached_duration) = context.duration_cache.borrow().get(path).copied() {
        duration.set_text(
            &cached_duration
                .map(format_duration)
                .unwrap_or_else(|| "--:--".to_owned()),
        );
    } else if let Some(sender) = context.duration_sender.borrow().as_ref().cloned() {
        let labels = context.duration_labels.borrow().as_ref().cloned();
        if let Some(labels) = labels.as_ref() {
            labels
                .borrow_mut()
                .insert(path.clone(), duration.downgrade());
        }
        if context.duration_requests.borrow_mut().insert(path.clone())
            && sender.send(path.clone()).is_err()
        {
            context.duration_requests.borrow_mut().remove(path);
            if let Some(labels) = labels {
                labels.borrow_mut().remove(path);
            }
        }
    }

    connect_file_track_row_actions(
        &queue_button,
        &playlist_button,
        &favorite_button,
        row,
        list_item,
        path.clone(),
        context.row_services,
    );
    connect_files_track_play(
        &play_button,
        list_item,
        context.selection,
        context.entries,
        context.row_services,
    );

    row.append(&leading);
    row.append(&text);
    row.append(&actions);

    if context.playback_path.borrow().as_ref() == Some(path) {
        row.add_css_class("playback-active-track");
        let is_playing = context.playback_playing.get();
        let is_paused = context.playback_paused.get();
        if is_playing {
            row.add_css_class("track-playing");
        }
        leading.set_visible_child_name(if is_playing || is_paused {
            "equalizer"
        } else {
            "icon"
        });
    }

    set_track_row_queue_state(row, context.queue_tracks.borrow().contains(path));
    if let Some(services) = context
        .row_services
        .upgrade()
        .and_then(|slot| slot.borrow().as_ref().cloned())
    {
        load_track_row_membership(
            &services,
            row,
            Some(list_item),
            path.display().to_string(),
            path.clone(),
            ContextListKind::Track,
            true,
        );
    }
}

fn add_stack_page_with_icon(
    stack: &gtk::Stack,
    sidebar: &adw::SidebarSection,
    child: &impl IsA<gtk::Widget>,
    name: &str,
    title: &str,
    icon_name: &str,
) {
    stack
        .add_titled(child, Some(name), title)
        .set_icon_name(icon_name);

    let item = adw::SidebarItem::new(title);
    item.set_icon_name(Some(icon_name));
    sidebar.append(item);
}

fn append_files_page(
    entries: &[(PathBuf, bool)],
    start: usize,
    limit: usize,
    model: &gtk::gio::ListStore,
) -> usize {
    let end = start.saturating_add(limit).min(entries.len());
    for entry in entries.iter().skip(start).take(end.saturating_sub(start)) {
        model.append(&gtk::glib::BoxedAnyObject::new(entry.clone()));
    }
    end
}

const LIBRARY_PAGE_NAMES: [&str; 9] = [
    "now-playing",
    "queue",
    "tracks",
    "albums",
    "artists",
    "genres",
    "favorites",
    "playlists",
    "files",
];

fn library_page_index(page_name: &str) -> Option<usize> {
    LIBRARY_PAGE_NAMES
        .iter()
        .position(|name| *name == page_name)
}

fn now_playing_hero_spacing(compact: bool) -> i32 {
    if compact {
        NOW_PLAYING_COMPACT_HERO_SPACING
    } else {
        NOW_PLAYING_HERO_SPACING
    }
}

fn now_playing_content_spacing(compact: bool) -> i32 {
    now_playing_hero_spacing(compact) - NOW_PLAYING_HERO_BOTTOM_INSET
}

fn now_playing_page_scroll_policy() -> gtk::PolicyType {
    gtk::PolicyType::Automatic
}

fn playback_space_shortcut_allowed(focused_is_text_input: bool) -> bool {
    !focused_is_text_input
}

pub(crate) struct UiBuildContext<'a> {
    pub(crate) config: &'a AppConfig,
    pub(crate) database_file: &'a Path,
    pub(crate) config_file: &'a Path,
    pub(crate) audio_engine: Rc<AudioEngine>,
    pub(crate) artwork_loader: Rc<RefCell<ArtworkLoader>>,
    pub(crate) library_monitor: Rc<LibraryMonitor>,
    pub(crate) open_files_handler: OpenFilesHandler,
    pub(crate) show_nothing_to_play: bool,
}

pub(crate) fn build(
    application: &adw::Application,
    context: UiBuildContext<'_>,
) -> anyhow::Result<()> {
    let UiBuildContext {
        config,
        database_file,
        config_file,
        audio_engine,
        artwork_loader,
        library_monitor,
        open_files_handler,
        show_nothing_to_play,
    } = context;
    let database_worker = Rc::new(DatabaseWorker::new(database_file.to_path_buf(), 2, 64)?);
    let artist_artwork_loader = Rc::new(RefCell::new(ArtistArtworkLoader::new()?));
    let artist_artwork_shutdown = Rc::clone(&artist_artwork_loader);
    application.connect_shutdown(move |_| artist_artwork_shutdown.borrow().request_shutdown());
    apply_color_scheme(config.appearance.color_scheme);
    apply_accent_color(config.appearance.accent_color);

    let (window_width, window_height) = if config.window.remember_size {
        config
            .window
            .width
            .zip(config.window.height)
            .filter(|(width, height)| {
                (WINDOW_MINIMUM_WIDTH..=8192).contains(width)
                    && (WINDOW_MINIMUM_HEIGHT..=8192).contains(height)
            })
            .unwrap_or((WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT))
    } else {
        (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT)
    };

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("Neyva")
        .default_width(window_width)
        .default_height(window_height)
        .build();
    window.set_size_request(WINDOW_MINIMUM_WIDTH, WINDOW_MINIMUM_HEIGHT);

    let config_state = Rc::new(RefCell::new(config.clone()));
    let online_metadata_refresh_path = Rc::new(RefCell::new(None::<PathBuf>));
    let audio_restart_baseline = Rc::new(config.audio.clone());
    let config_path = config_file.to_path_buf();
    let files_refresh_slot: FilesRefreshSlot = Rc::new(RefCell::new(None));
    let context_menu_slot: ContextMenuSlot = Rc::new(RefCell::new(None));
    let track_row_services: TrackRowServicesSlot = Rc::new(RefCell::new(None));
    let track_selections: TrackSelections = Rc::new(RefCell::new(Vec::new()));

    let header_bar = adw::HeaderBar::new();
    let window_title = adw::WindowTitle::new("Neyva", concat!("v", env!("CARGO_PKG_VERSION")));
    header_bar.set_title_widget(Some(&window_title));
    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.set_top_bar_style(adw::ToolbarStyle::Raised);
    toolbar_view.add_top_bar(&header_bar);

    let app_menu_model = gtk::gio::Menu::new();
    app_menu_model.append(Some("Preferences"), Some("win.preferences"));
    app_menu_model.append(Some("About"), Some("win.about"));
    app_menu_model.append(Some("Quit"), Some("app.quit"));
    let app_menu_button = gtk::MenuButton::new();
    app_menu_button.set_icon_name("open-menu-symbolic");
    app_menu_button.set_menu_model(Some(&app_menu_model));
    app_menu_button.set_size_request(34, 34);
    app_menu_button.set_tooltip_text(Some("Main menu"));

    let sidebar_button = icon_toggle_button("sidebar-show-symbolic", "Show sidebar");
    sidebar_button.set_visible(false);
    header_bar.pack_start(&sidebar_button);

    let back_button = gtk::Button::from_icon_name("go-previous-symbolic");
    back_button.set_tooltip_text(Some("Back to library"));
    back_button.set_visible(false);
    header_bar.pack_start(&back_button);

    let search_entry = gtk::SearchEntry::new();
    search_entry.set_placeholder_text(Some("Search (Ctrl+F)"));
    search_entry.set_tooltip_text(None);
    search_entry.set_size_request(190, -1);

    let header_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header_actions.append(&app_menu_button);
    header_actions.append(&search_entry);
    header_bar.pack_end(&header_actions);

    let stack = gtk::Stack::new();
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(150);

    let sidebar_navigation = adw::Sidebar::new();
    let sidebar_section = adw::SidebarSection::new();
    sidebar_navigation.append(sidebar_section.clone());

    let playback_highlight = PlaybackHighlightState::default();
    let queue_model = gtk::StringList::new(&[]);
    let queue_duration_paths = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let queue_duration_cache: QueueDurationCache = Rc::new(RefCell::new(HashMap::new()));
    let queue_duration_order: QueueDurationOrder = Rc::new(RefCell::new(VecDeque::new()));
    let queue_duration_requests: QueueDurationRequests = Rc::new(RefCell::new(HashSet::new()));
    let queue_duration_sender: QueueDurationSenderSlot = Rc::new(RefCell::new(None));

    match start_duration_lookup_worker() {
        Ok((sender, receiver, _cancelled)) => {
            *queue_duration_sender.borrow_mut() = Some(sender);
            let model = queue_model.clone();
            let paths = Rc::clone(&queue_duration_paths);
            let cache = Rc::clone(&queue_duration_cache);
            let order = Rc::clone(&queue_duration_order);
            let requests = Rc::clone(&queue_duration_requests);
            receive_stream(receiver, move |(path, duration)| {
                requests.borrow_mut().remove(&path);
                let matching_indices = paths
                    .borrow()
                    .iter()
                    .enumerate()
                    .filter_map(|(index, queued_path)| (queued_path == &path).then_some(index))
                    .collect::<Vec<_>>();
                if matching_indices.is_empty() {
                    return;
                }
                let mut cache = cache.borrow_mut();
                if !cache.contains_key(&path) {
                    let mut order = order.borrow_mut();
                    if order.len() >= QUEUE_DURATION_CACHE_CAPACITY
                        && let Some(oldest) = order.pop_front()
                    {
                        cache.remove(&oldest);
                    }
                    order.push_back(path.clone());
                }
                cache.insert(path.clone(), duration);
                drop(cache);
                for index in matching_indices {
                    let Some(value) = model.string(index as u32) else {
                        continue;
                    };
                    let mut fields = value.splitn(4, '\t');
                    let _queue_index = fields.next();
                    let title = fields.next().unwrap_or_default();
                    let subtitle = fields.next().unwrap_or_default();
                    let duration_text = duration
                        .map(format_duration)
                        .unwrap_or_else(|| "--:--".to_owned());
                    let row = format!("{index}\t{title}\t{subtitle}\t{duration_text}");
                    model.splice(index as u32, 1, &[row.as_str()]);
                }
            });
        }
        Err(error) => {
            tracing::warn!(%error, "Could not start Queue duration lookup");
        }
    }

    let queue_duration_request: QueueDurationRequest = {
        let sender = Rc::clone(&queue_duration_sender);
        let cache = Rc::clone(&queue_duration_cache);
        let requests = Rc::clone(&queue_duration_requests);
        let paths = Rc::clone(&queue_duration_paths);
        Rc::new(move |index| {
            let Some(path) = paths.borrow().get(index).cloned() else {
                return;
            };
            if cache.borrow().contains_key(&path) || !requests.borrow_mut().insert(path.clone()) {
                return;
            }
            let sent = sender
                .borrow()
                .as_ref()
                .is_some_and(|sender| sender.send(path.clone()).is_ok());
            if !sent {
                requests.borrow_mut().remove(&path);
            }
        })
    };

    let mut collection_grid_views = Vec::new();
    let queue_view = create_context_list_view(
        &queue_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::Queue,
        &playback_highlight,
        &track_row_services,
    );
    queue_view.set_show_separators(true);
    let queue_page = make_scrolled_page(
        "Queue",
        "",
        &queue_model,
        &queue_view,
        CollectionEmptyState {
            icon_name: "view-list-symbolic",
            title: "Queue is empty",
            description: "",
        },
        &mut collection_grid_views,
    );
    let queue_count_subtitle = find_page_heading_subtitle(&queue_page)
        .expect("Queue page should contain a subtitle label");
    bind_model_count_subtitle(&queue_model, &queue_count_subtitle, "track", "tracks");

    let favorites_id = Rc::new(Cell::new(None::<i64>));
    let favorites_pager = PlaylistTrackPage::new(
        Rc::clone(&database_worker),
        Rc::clone(&favorites_id),
        PlaylistTrackPageKind::Favorites,
    );
    let favorites_model = favorites_pager.model.clone();
    let favorites_view = create_context_list_view(
        &favorites_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::Favorites,
        &playback_highlight,
        &track_row_services,
    );
    favorites_view.set_show_separators(true);
    let (favorites_actions, favorites_play_all, favorites_shuffle) =
        make_collection_playback_actions();
    let favorites_page = make_scrolled_page_with_actions(
        "Favorites",
        "",
        &favorites_model,
        &favorites_view,
        CollectionEmptyState {
            icon_name: "starred-symbolic",
            title: "No favorites yet",
            description: "",
        },
        Some(&favorites_actions),
        &mut collection_grid_views,
    );

    append_collection_viewport_page_button(
        &favorites_page,
        &favorites_model,
        &favorites_pager.load_more,
    );

    let track_model = gtk::StringList::new(&[]);
    let track_view = create_context_list_view(
        &track_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::AllTracks,
        &playback_highlight,
        &track_row_services,
    );
    track_view.set_show_separators(true);
    let (tracks_actions, tracks_play_all, tracks_shuffle) = make_collection_playback_actions();
    let track_page = make_scrolled_page_with_actions(
        "All tracks",
        "",
        &track_model,
        &track_view,
        CollectionEmptyState {
            icon_name: "audio-x-generic-symbolic",
            title: "No tracks yet",
            description: "",
        },
        Some(&tracks_actions),
        &mut collection_grid_views,
    );

    let search_results_page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&search_results_page);
    search_results_page.append(&page_heading("Search", ""));
    let search_results_status = gtk::Label::new(Some("Enter at least 3 characters."));
    search_results_status.set_xalign(0.0);
    search_results_status.add_css_class("dimmed");
    search_results_page.append(&search_results_status);
    let search_results_content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    search_results_content.set_hexpand(true);
    let (
        search_tracks_section,
        search_tracks_rows,
        search_tracks_see_all,
        search_tracks_remaining_results,
    ) = search_result_section("Tracks");
    let (
        search_artists_section,
        search_artists_rows,
        search_artists_see_all,
        search_artists_remaining_results,
    ) = search_result_section("Artists");
    let (
        search_albums_section,
        search_albums_rows,
        search_albums_see_all,
        search_albums_remaining_results,
    ) = search_result_section("Albums");
    let (
        search_genres_section,
        search_genres_rows,
        search_genres_see_all,
        search_genres_remaining_results,
    ) = search_result_section("Genres");
    let (
        search_playlists_section,
        search_playlists_rows,
        search_playlists_see_all,
        search_playlists_remaining_results,
    ) = search_result_section("Playlists");
    search_results_content.append(&search_tracks_section);
    search_results_content.append(&search_artists_section);
    search_results_content.append(&search_albums_section);
    search_results_content.append(&search_genres_section);
    search_results_content.append(&search_playlists_section);
    search_results_page.append(&search_results_content);
    let search_results_clamp = adw::Clamp::new();
    search_results_clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    search_results_clamp.set_tightening_threshold(760);
    search_results_clamp.set_hexpand(true);
    search_results_clamp.set_vexpand(true);
    search_results_clamp.set_child(Some(&search_results_page));
    let search_results_scroll = gtk::ScrolledWindow::new();
    search_results_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    search_results_scroll.set_hexpand(true);
    search_results_scroll.set_vexpand(true);
    search_results_scroll.set_child(Some(&search_results_clamp));

    let album_pager = CollectionPage::new(Rc::clone(&database_worker), CollectionPageKind::Albums);
    let album_model = album_pager.model.clone();
    let album_selection = gtk::NoSelection::new(Some(album_model.clone()));
    let album_grid = gtk::GridView::new(
        Some(album_selection),
        Some(album_factory(
            Rc::clone(&artwork_loader),
            Rc::clone(&database_worker),
            Rc::clone(&context_menu_slot),
        )),
    );
    configure_collection_grid(&album_grid);
    let album_page = make_scrolled_page(
        "Albums",
        "",
        &album_model,
        &album_grid,
        CollectionEmptyState {
            icon_name: "media-optical-symbolic",
            title: "No albums yet",
            description: "",
        },
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(&album_page, &album_model, &album_pager.load_more);

    let artist_pager =
        CollectionPage::new(Rc::clone(&database_worker), CollectionPageKind::Artists);
    let artist_model = artist_pager.model.clone();
    let artist_selection = gtk::NoSelection::new(Some(artist_model.clone()));
    let artist_grid = gtk::GridView::new(
        Some(artist_selection),
        Some(artist_factory(
            Rc::clone(&artist_artwork_loader),
            Rc::clone(&context_menu_slot),
        )),
    );
    configure_collection_grid(&artist_grid);
    let artist_page = make_scrolled_page(
        "Artists",
        "",
        &artist_model,
        &artist_grid,
        CollectionEmptyState {
            icon_name: "system-users-symbolic",
            title: "No artists yet",
            description: "",
        },
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(&artist_page, &artist_model, &artist_pager.load_more);

    let genre_pager = CollectionPage::new(Rc::clone(&database_worker), CollectionPageKind::Genres);
    let genre_model = genre_pager.model.clone();
    let genre_selection = gtk::NoSelection::new(Some(genre_model.clone()));
    let genre_grid = gtk::GridView::new(
        Some(genre_selection),
        Some(collection_grid_factory(
            Rc::clone(&artwork_loader),
            Rc::clone(&database_worker),
            CollectionGridKind::Genre,
            Some(Rc::clone(&context_menu_slot)),
        )),
    );
    configure_collection_grid(&genre_grid);
    let genre_page = make_scrolled_page(
        "Genres",
        "",
        &genre_model,
        &genre_grid,
        CollectionEmptyState {
            icon_name: "view-grid-symbolic",
            title: "No genres yet",
            description: "",
        },
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(&genre_page, &genre_model, &genre_pager.load_more);

    let album_detail_model = gtk::StringList::new(&[]);
    let album_detail_state = Rc::new(RefCell::new(TrackPageState::default()));
    let album_detail_id = Rc::new(Cell::new(None::<i64>));
    let album_detail_pager = EntityTrackPage::new(
        Rc::clone(&database_worker),
        album_detail_model.clone(),
        Rc::clone(&album_detail_state),
        Rc::clone(&album_detail_id),
        |database, id, limit, cursor| database.tracks_by_album_page(id, limit, cursor),
    );
    let album_detail_view = create_context_list_view(
        &album_detail_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::AlbumTrack,
        &playback_highlight,
        &track_row_services,
    );
    album_detail_view.set_show_separators(true);
    let (
        album_detail_page,
        album_detail_back,
        album_detail_title,
        album_detail_subtitle,
        album_detail_play_all,
        album_detail_shuffle,
    ) = make_entity_tracks_page(
        "Back to Albums",
        &album_detail_model,
        &album_detail_view,
        &album_detail_pager.load_more,
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(
        &album_detail_page,
        &album_detail_model,
        &album_detail_pager.load_more,
    );

    let artist_detail_model = gtk::StringList::new(&[]);
    let artist_detail_state = Rc::new(RefCell::new(TrackPageState::default()));
    let artist_detail_id = Rc::new(Cell::new(None::<i64>));
    let artist_detail_pager = EntityTrackPage::new(
        Rc::clone(&database_worker),
        artist_detail_model.clone(),
        Rc::clone(&artist_detail_state),
        Rc::clone(&artist_detail_id),
        |database, id, limit, cursor| database.tracks_by_artist_page(id, limit, cursor),
    );
    let artist_detail_view = create_context_list_view(
        &artist_detail_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::ArtistTrack,
        &playback_highlight,
        &track_row_services,
    );
    artist_detail_view.set_show_separators(true);
    let (
        artist_detail_page,
        artist_detail_back,
        artist_detail_title,
        artist_detail_subtitle,
        artist_detail_play_all,
        artist_detail_shuffle,
    ) = make_entity_tracks_page(
        "Back to Artists",
        &artist_detail_model,
        &artist_detail_view,
        &artist_detail_pager.load_more,
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(
        &artist_detail_page,
        &artist_detail_model,
        &artist_detail_pager.load_more,
    );

    let genre_detail_model = gtk::StringList::new(&[]);
    let genre_detail_state = Rc::new(RefCell::new(TrackPageState::default()));
    let genre_detail_id = Rc::new(Cell::new(None::<i64>));
    let genre_detail_pager = EntityTrackPage::new(
        Rc::clone(&database_worker),
        genre_detail_model.clone(),
        Rc::clone(&genre_detail_state),
        Rc::clone(&genre_detail_id),
        |database, id, limit, cursor| database.tracks_by_genre_page(id, limit, cursor),
    );
    let genre_detail_view = create_context_list_view(
        &genre_detail_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::GenreTrack,
        &playback_highlight,
        &track_row_services,
    );
    genre_detail_view.set_show_separators(true);
    let (
        genre_detail_page,
        genre_detail_back,
        genre_detail_title,
        genre_detail_subtitle,
        genre_detail_play_all,
        genre_detail_shuffle,
    ) = make_entity_tracks_page(
        "Back to Genres",
        &genre_detail_model,
        &genre_detail_view,
        &genre_detail_pager.load_more,
        &mut collection_grid_views,
    );
    append_collection_viewport_page_button(
        &genre_detail_page,
        &genre_detail_model,
        &genre_detail_pager.load_more,
    );

    let playlist_detail_id = Rc::new(Cell::new(None::<i64>));
    let playlist_detail_pager = PlaylistTrackPage::new(
        Rc::clone(&database_worker),
        Rc::clone(&playlist_detail_id),
        PlaylistTrackPageKind::Playlist,
    );
    let playlist_detail_model = playlist_detail_pager.model.clone();
    let playlist_detail_view = create_context_list_view(
        &playlist_detail_model,
        &context_menu_slot,
        &track_selections,
        ContextListKind::PlaylistTrack,
        &playback_highlight,
        &track_row_services,
    );
    playlist_detail_view.set_show_separators(true);

    let playback_highlight_views = Rc::new(vec![
        (queue_view.clone(), ContextListKind::Queue),
        (favorites_view.clone(), ContextListKind::Favorites),
        (track_view.clone(), ContextListKind::AllTracks),
        (album_detail_view.clone(), ContextListKind::AlbumTrack),
        (artist_detail_view.clone(), ContextListKind::ArtistTrack),
        (genre_detail_view.clone(), ContextListKind::GenreTrack),
        (playlist_detail_view.clone(), ContextListKind::PlaylistTrack),
    ]);

    let playlist_model = gtk::StringList::new(&[]);
    let playlist_selection = gtk::NoSelection::new(Some(playlist_model.clone()));
    let playlist_grid = gtk::GridView::new(
        Some(playlist_selection),
        Some(collection_grid_factory(
            Rc::clone(&artwork_loader),
            Rc::clone(&database_worker),
            CollectionGridKind::Playlist,
            Some(Rc::clone(&context_menu_slot)),
        )),
    );
    configure_collection_grid(&playlist_grid);
    let playlist_page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&playlist_page);
    let playlist_heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    playlist_heading.set_valign(gtk::Align::Center);
    let playlist_heading_text = page_heading("Playlists", "");
    let playlist_count_subtitle = find_page_heading_subtitle(&playlist_heading_text)
        .expect("Playlists heading should contain a subtitle label");
    bind_model_count_subtitle(
        &playlist_model,
        &playlist_count_subtitle,
        "playlist",
        "playlists",
    );
    playlist_heading.append(&playlist_heading_text);
    let new_playlist = gtk::Button::with_label("New playlist");
    new_playlist.add_css_class("suggested-action");
    new_playlist.set_valign(gtk::Align::Center);
    playlist_heading.append(&new_playlist);
    playlist_page.append(&playlist_heading);
    let playlist_content = make_collection_content(
        &playlist_model,
        &playlist_grid,
        "user-bookmarks-symbolic",
        "No playlists yet",
        "",
        gtk::StackTransitionType::None,
        &mut collection_grid_views,
    );
    let playlist_scroll = find_scrolled_window(playlist_content.upcast_ref())
        .expect("Playlist page must contain its collection viewport");
    playlist_page.append(&playlist_content);
    let playlist_clamp = adw::Clamp::new();
    playlist_clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    playlist_clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    playlist_clamp.set_hexpand(true);
    playlist_clamp.set_vexpand(true);
    playlist_clamp.set_child(Some(&playlist_page));
    attach_page_scroll_fallback(&playlist_clamp, &playlist_scroll);

    let playlist_detail_page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&playlist_detail_page);
    let playlist_detail_heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    playlist_detail_heading.set_valign(gtk::Align::Center);
    let playlist_detail_back = gtk::Button::with_label("Back to Playlists");
    playlist_detail_back.add_css_class("flat");
    playlist_detail_heading.append(&playlist_detail_back);
    let playlist_detail_title_box =
        gtk::Box::new(gtk::Orientation::Vertical, TRACK_DETAIL_HEADING_SPACING);
    playlist_detail_title_box.set_hexpand(true);
    let playlist_detail_title = gtk::Label::new(Some("Playlist"));
    playlist_detail_title.add_css_class("title-1");
    playlist_detail_title.set_xalign(0.0);
    configure_ellipsized_label(&playlist_detail_title);
    let playlist_detail_subtitle = gtk::Label::new(Some(""));
    playlist_detail_subtitle.add_css_class("dimmed");
    playlist_detail_subtitle.set_xalign(0.0);
    configure_wrapped_label(&playlist_detail_subtitle);
    set_optional_subtitle(&playlist_detail_subtitle, "");
    playlist_detail_title_box.append(&playlist_detail_title);
    playlist_detail_title_box.append(&playlist_detail_subtitle);
    let playlist_detail_subtitle_for_model = playlist_detail_subtitle.downgrade();
    let playlist_detail_id_for_model = Rc::clone(&playlist_detail_id);
    playlist_model.connect_items_changed(move |model, _, _, _| {
        let Some(playlist_id) = playlist_detail_id_for_model.get() else {
            return;
        };
        let Some(subtitle) = playlist_detail_subtitle_for_model.upgrade() else {
            return;
        };
        set_track_count_subtitle(
            &subtitle,
            playlist_summary_track_count(model, playlist_id).unwrap_or_default(),
        );
    });
    let (playlist_detail_actions, playlist_detail_play_all, playlist_detail_shuffle) =
        make_collection_playback_actions();
    playlist_detail_heading.append(&playlist_detail_title_box);
    playlist_detail_heading.append(&playlist_detail_actions);
    playlist_detail_page.append(&playlist_detail_heading);
    let playlist_detail_content = make_collection_content(
        &playlist_detail_model,
        &playlist_detail_view,
        "user-bookmarks-symbolic",
        "Playlist is empty",
        "",
        gtk::StackTransitionType::None,
        &mut collection_grid_views,
    );
    let playlist_detail_scroll = find_scrolled_window(playlist_detail_content.upcast_ref())
        .expect("Playlist detail page must contain its collection viewport");
    playlist_detail_page.append(&playlist_detail_content);
    playlist_detail_page.append(&playlist_detail_pager.load_more);
    let playlist_detail_clamp = adw::Clamp::new();
    playlist_detail_clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    playlist_detail_clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    playlist_detail_clamp.set_hexpand(true);
    playlist_detail_clamp.set_vexpand(true);
    playlist_detail_clamp.set_child(Some(&playlist_detail_page));
    attach_page_scroll_fallback(&playlist_detail_clamp, &playlist_detail_scroll);
    append_collection_viewport_page_button(
        &playlist_detail_clamp,
        &playlist_detail_model,
        &playlist_detail_pager.load_more,
    );

    let files_page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    configure_page_container(&files_page);
    files_page.set_halign(gtk::Align::Fill);
    files_page.append(&page_heading(
        "Files",
        "Use the context menu to add folders or tracks to your library",
    ));

    let files_card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    configure_collection_viewport(&files_card);
    files_card.add_css_class("files-browser-card");
    files_card.set_hexpand(true);
    files_card.set_vexpand(true);
    files_card.set_halign(gtk::Align::Fill);

    let files_card_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    files_card_content.set_hexpand(true);
    files_card_content.set_vexpand(true);
    files_card_content.set_margin_top(COLLECTION_VIEWPORT_CONTENT_INSET);
    files_card_content.set_margin_bottom(COLLECTION_VIEWPORT_CONTENT_INSET);
    files_card_content.set_margin_start(COLLECTION_VIEWPORT_CONTENT_INSET);
    files_card_content.set_margin_end(COLLECTION_VIEWPORT_CONTENT_INSET);
    files_card.append(&files_card_content);

    let files_toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    files_toolbar.add_css_class("toolbar");
    files_toolbar.add_css_class("files-browser-toolbar");
    files_toolbar.set_hexpand(true);
    files_toolbar.set_valign(gtk::Align::Center);

    let files_back_button = gtk::Button::from_icon_name("go-previous-symbolic");
    files_back_button.set_size_request(34, 34);
    files_back_button.add_css_class("flat");
    files_back_button.set_tooltip_text(Some("Back"));
    files_back_button.set_sensitive(false);
    let files_forward_button = gtk::Button::from_icon_name("go-next-symbolic");
    files_forward_button.set_size_request(34, 34);
    files_forward_button.add_css_class("flat");
    files_forward_button.set_tooltip_text(Some("Forward"));
    files_forward_button.set_sensitive(false);
    let files_parent_button = gtk::Button::from_icon_name("go-up-symbolic");
    files_parent_button.set_size_request(34, 34);
    files_parent_button.add_css_class("flat");
    files_parent_button.set_tooltip_text(Some("Open parent folder"));
    files_parent_button.set_sensitive(false);

    let files_breadcrumbs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    files_breadcrumbs.add_css_class("linked");
    files_breadcrumbs.set_hexpand(true);
    files_breadcrumbs.set_halign(gtk::Align::Fill);
    files_breadcrumbs.set_valign(gtk::Align::Center);

    let files_breadcrumbs_size_probe = gtk::DrawingArea::new();
    files_breadcrumbs_size_probe.set_content_width(1);
    files_breadcrumbs_size_probe.set_content_height(1);
    files_breadcrumbs_size_probe.set_hexpand(true);
    files_breadcrumbs_size_probe.set_vexpand(true);
    files_breadcrumbs_size_probe.set_halign(gtk::Align::Fill);
    files_breadcrumbs_size_probe.set_valign(gtk::Align::Fill);
    files_breadcrumbs_size_probe.set_can_target(false);
    let files_breadcrumbs_container = gtk::Overlay::new();
    files_breadcrumbs_container.add_css_class("files-browser-location");
    files_breadcrumbs_container.set_hexpand(true);
    files_breadcrumbs_container.set_child(Some(&files_breadcrumbs));
    files_breadcrumbs_container.add_overlay(&files_breadcrumbs_size_probe);
    files_breadcrumbs_container.set_measure_overlay(&files_breadcrumbs_size_probe, false);
    files_breadcrumbs_container.set_clip_overlay(&files_breadcrumbs_size_probe, false);

    let files_refresh_button = gtk::Button::from_icon_name("view-refresh-symbolic");
    files_refresh_button.set_size_request(34, 34);
    files_refresh_button.add_css_class("flat");
    files_refresh_button.set_tooltip_text(Some("Refresh folder"));

    files_toolbar.append(&files_back_button);
    files_toolbar.append(&files_forward_button);
    files_toolbar.append(&files_parent_button);
    files_toolbar.append(&files_breadcrumbs_container);
    files_toolbar.append(&files_refresh_button);

    let files_toolbar_view = adw::ToolbarView::new();
    files_toolbar_view.set_hexpand(true);
    files_toolbar_view.set_vexpand(true);
    files_toolbar_view.set_top_bar_style(adw::ToolbarStyle::Flat);
    files_toolbar_view.add_top_bar(&files_toolbar);

    let files_browser_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    files_browser_content.set_hexpand(true);
    files_browser_content.set_vexpand(true);
    files_toolbar_view.set_content(Some(&files_browser_content));
    files_card_content.append(&files_toolbar_view);

    let files_sidebar = gtk::Box::new(gtk::Orientation::Vertical, 8);
    files_sidebar.add_css_class("navigation-sidebar");
    files_sidebar.add_css_class("files-browser-sidebar");
    files_sidebar.set_hexpand(true);
    files_sidebar.set_vexpand(true);
    files_sidebar.set_margin_top(12);
    files_sidebar.set_margin_bottom(12);
    files_sidebar.set_margin_start(8);
    files_sidebar.set_margin_end(8);

    let files_places_heading = gtk::Label::new(Some("PLACES"));
    files_places_heading.set_xalign(0.0);
    files_places_heading.add_css_class("dimmed");
    files_places_heading.add_css_class("caption");
    files_places_heading.set_margin_start(10);
    files_sidebar.append(&files_places_heading);

    let files_home_button = gtk::Button::new();
    files_home_button.add_css_class("flat");
    files_home_button.set_halign(gtk::Align::Fill);
    files_home_button.set_tooltip_text(Some("Open home folder"));
    let files_home_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    files_home_row.set_margin_top(6);
    files_home_row.set_margin_bottom(6);
    files_home_row.set_margin_start(8);
    files_home_row.set_margin_end(8);
    let files_home_icon = gtk::Image::from_icon_name("user-home-symbolic");
    files_home_icon.set_pixel_size(18);
    let files_home_label = gtk::Label::new(Some("Home"));
    files_home_label.set_xalign(0.0);
    files_home_label.set_hexpand(true);
    files_home_row.append(&files_home_icon);
    files_home_row.append(&files_home_label);
    files_home_button.set_child(Some(&files_home_row));
    files_sidebar.append(&files_home_button);

    let files_os_name = ["NAME", "PRETTY_NAME"]
        .into_iter()
        .find_map(|key| {
            gtk::glib::os_info(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "Computer".to_owned());

    let files_computer_button = gtk::Button::new();
    files_computer_button.add_css_class("flat");
    files_computer_button.set_halign(gtk::Align::Fill);
    let files_computer_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    files_computer_row.set_margin_top(6);
    files_computer_row.set_margin_bottom(6);
    files_computer_row.set_margin_start(8);
    files_computer_row.set_margin_end(8);
    let files_computer_icon = gtk::Image::from_icon_name("drive-harddisk-symbolic");
    files_computer_icon.set_pixel_size(18);
    let files_computer_label = gtk::Label::new(Some(&files_os_name));
    files_computer_label.set_xalign(0.0);
    files_computer_label.set_hexpand(true);
    files_computer_label.set_halign(gtk::Align::Fill);
    files_computer_label.set_single_line_mode(true);
    files_computer_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    files_computer_label.set_width_chars(1);
    files_computer_label.set_max_width_chars(18);
    configure_label_overflow_tooltip(&files_computer_label);
    files_computer_row.append(&files_computer_icon);
    files_computer_row.append(&files_computer_label);
    files_computer_button.set_child(Some(&files_computer_row));
    files_sidebar.append(&files_computer_button);

    let files_devices_heading = gtk::Label::new(Some("DEVICES"));
    files_devices_heading.set_xalign(0.0);
    files_devices_heading.add_css_class("dimmed");
    files_devices_heading.add_css_class("caption");
    files_devices_heading.set_margin_start(10);
    files_devices_heading.set_margin_top(12);
    files_sidebar.append(&files_devices_heading);

    let files_devices_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    files_devices_list.set_hexpand(true);
    files_sidebar.append(&files_devices_list);

    let files_sidebar_scroll = gtk::ScrolledWindow::new();
    files_sidebar_scroll.add_css_class("files-browser-sidebar-scroll");
    files_sidebar_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    files_sidebar_scroll.set_min_content_width(FILES_SIDEBAR_MIN_WIDTH);
    files_sidebar_scroll.set_child(Some(&files_sidebar));

    let files_entries = Rc::new(RefCell::new(Vec::<FilesEntry>::new()));
    let files_model = gtk::gio::ListStore::new::<gtk::glib::BoxedAnyObject>();
    let files_selection = gtk::MultiSelection::new(Some(files_model.clone()));
    let files_popover_bin = gtk::PopoverBin::new();
    files_popover_bin.set_hexpand(true);
    files_popover_bin.set_vexpand(true);
    files_popover_bin.set_handle_input(false);
    let files_duration_sender = Rc::new(RefCell::new(None::<std::sync::mpsc::Sender<PathBuf>>));
    let files_duration_labels = Rc::new(RefCell::new(None::<FilesDurationLabels>));
    let files_duration_cache: FilesDurationCache = Rc::new(RefCell::new(HashMap::new()));
    let files_duration_requests: FilesDurationRequests = Rc::new(RefCell::new(HashSet::new()));
    let files_duration_cancel = Rc::new(RefCell::new(None::<Arc<std::sync::atomic::AtomicBool>>));
    let files_scan_cancel = Rc::new(RefCell::new(None::<Arc<std::sync::atomic::AtomicBool>>));
    let files_scan_generation = Rc::new(Cell::new(0_u64));
    let files_append_page_slot = Rc::new(RefCell::new(None::<Rc<dyn Fn()>>));
    let files_queue_tracks: FilesQueueTracks = Rc::new(RefCell::new(
        audio_engine
            .snapshot()
            .map(|snapshot| snapshot.queue_tracks.iter().cloned().collect())
            .unwrap_or_default(),
    ));
    let files_visible_rows: FilesVisibleRows = Rc::new(RefCell::new(HashMap::new()));

    let files_list_factory = gtk::SignalListItemFactory::new();
    let files_selection_for_setup = files_selection.clone();
    let files_entries_for_setup = Rc::clone(&files_entries);
    let files_context_for_setup = Rc::downgrade(&context_menu_slot);
    let files_popover_bin_for_setup = files_popover_bin.downgrade();
    files_list_factory.connect_setup(move |_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("files-browser-row");
        row.set_hexpand(true);
        row.set_halign(gtk::Align::Fill);
        list_item.set_child(Some(&row));
        list_item.set_selectable(true);
        list_item.set_activatable(true);
        let Some(popover_bin) = files_popover_bin_for_setup.upgrade() else {
            return;
        };
        attach_files_context_menu(
            &row,
            &popover_bin,
            list_item,
            &files_selection_for_setup,
            &files_entries_for_setup,
            &files_context_for_setup,
        );
    });

    let files_selection_for_bind = files_selection.clone();
    let files_entries_for_bind = Rc::clone(&files_entries);
    let files_duration_sender_for_bind = Rc::clone(&files_duration_sender);
    let files_duration_labels_for_bind = Rc::clone(&files_duration_labels);
    let files_duration_cache_for_bind = Rc::clone(&files_duration_cache);
    let files_duration_requests_for_bind = Rc::clone(&files_duration_requests);
    let files_playback_path_for_bind = Rc::clone(&playback_highlight.path);
    let files_playback_playing_for_bind = Rc::clone(&playback_highlight.playing);
    let files_playback_paused_for_bind = Rc::clone(&playback_highlight.paused);
    let files_queue_tracks_for_bind = Rc::clone(&files_queue_tracks);
    let files_row_services_for_bind = Rc::downgrade(&track_row_services);
    let files_visible_rows_for_bind = Rc::clone(&files_visible_rows);
    files_list_factory.connect_bind(move |_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(model_item) = list_item.item().and_downcast::<gtk::glib::BoxedAnyObject>() else {
            return;
        };
        let Some(row) = list_item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let entry = model_item.borrow::<FilesEntry>().clone();
        bind_files_list_row(
            &entry,
            &row,
            list_item,
            FilesListRowContext {
                selection: &files_selection_for_bind,
                entries: &files_entries_for_bind,
                duration_sender: &files_duration_sender_for_bind,
                duration_labels: &files_duration_labels_for_bind,
                duration_cache: &files_duration_cache_for_bind,
                duration_requests: &files_duration_requests_for_bind,
                playback_path: &files_playback_path_for_bind,
                playback_playing: &files_playback_playing_for_bind,
                playback_paused: &files_playback_paused_for_bind,
                queue_tracks: &files_queue_tracks_for_bind,
                row_services: &files_row_services_for_bind,
            },
        );
        let mut visible_rows = files_visible_rows_for_bind.borrow_mut();
        let bound_row = row.clone();
        visible_rows.retain(|_, visible| {
            visible
                .row
                .upgrade()
                .is_some_and(|current| current != bound_row)
        });
        visible_rows.insert(
            entry.0,
            FilesVisibleRow {
                row: row.downgrade(),
                item: list_item.downgrade(),
            },
        );
    });

    let files_visible_rows_for_unbind = Rc::clone(&files_visible_rows);
    files_list_factory.connect_unbind(move |_, object| {
        let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = list_item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let mut visible_rows = files_visible_rows_for_unbind.borrow_mut();
        visible_rows
            .retain(|_, visible| visible.row.upgrade().is_some_and(|current| current != row));
        drop(visible_rows);
        while let Some(child) = row.first_child() {
            row.remove(&child);
        }
        row.remove_css_class("track-row");
        row.remove_css_class("playback-active-track");
        row.remove_css_class("track-playing");
    });

    let files_list = gtk::ListView::new(
        Some(files_selection.clone()),
        Some(files_list_factory.clone()),
    );
    files_list.set_enable_rubberband(false);
    files_list.set_single_click_activate(false);
    files_list.set_show_separators(false);
    files_list.set_focusable(true);
    files_list.set_hexpand(true);
    files_list.set_vexpand(true);
    files_list.add_css_class("files-browser-list");

    let files_drag_selection_state = Rc::new(RefCell::new(FilesDragSelectionState::default()));
    let files_drag_selection = gtk::GestureDrag::new();
    files_drag_selection.set_button(1);
    files_drag_selection.set_propagation_phase(gtk::PropagationPhase::Capture);

    let files_selection_for_drag_begin = files_selection.clone();
    let files_visible_rows_for_drag_begin = Rc::clone(&files_visible_rows);
    let drag_selection_state_for_begin = Rc::clone(&files_drag_selection_state);
    files_drag_selection.connect_drag_begin(move |gesture, start_x, start_y| {
        let Some(list) = gesture.widget().and_downcast::<gtk::ListView>() else {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        };
        let Some(position) = files_visible_row_position_at_point(
            &list,
            &files_visible_rows_for_drag_begin,
            start_x,
            start_y,
        ) else {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        };
        if files_list_point_hits_action_widget(&list, start_x, start_y) {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        }

        let selected = files_selection_for_drag_begin.selection();
        let mut original_selection = (0..selected.size())
            .filter_map(|index| u32::try_from(index).ok())
            .map(|index| selected.nth(index))
            .collect::<Vec<_>>();
        if !original_selection.contains(&position) {
            original_selection.clear();
        }

        *drag_selection_state_for_begin.borrow_mut() = FilesDragSelectionState {
            anchor: Some(position),
            original_selection,
            last_position: Some(position),
            start_x,
            start_y,
            drag_started: false,
        };
    });

    let files_selection_for_drag_update = files_selection.clone();
    let files_visible_rows_for_drag_update = Rc::clone(&files_visible_rows);
    let drag_selection_state_for_update = Rc::clone(&files_drag_selection_state);
    let files_list_for_drag_update = files_list.downgrade();
    files_drag_selection.connect_drag_update(move |gesture, offset_x, offset_y| {
        let Some(list) = files_list_for_drag_update.upgrade() else {
            return;
        };
        let (newly_started, anchor, previous_position, position, original_selection) = {
            let mut state = drag_selection_state_for_update.borrow_mut();
            let Some(anchor) = state.anchor else {
                return;
            };
            let x = state.start_x + offset_x;
            let y = state.start_y + offset_y;
            if !state.drag_started
                && !list.drag_check_threshold(
                    state.start_x.round() as i32,
                    state.start_y.round() as i32,
                    x.round() as i32,
                    y.round() as i32,
                )
            {
                return;
            }
            let newly_started = !state.drag_started;
            state.drag_started = true;
            let Some(previous_position) = state.last_position else {
                return;
            };
            let position = files_visible_row_position_at_point(
                &list,
                &files_visible_rows_for_drag_update,
                x,
                y,
            )
            .unwrap_or(previous_position);
            if position != previous_position {
                state.last_position = Some(position);
            }
            (
                newly_started,
                anchor,
                previous_position,
                position,
                state.original_selection.clone(),
            )
        };
        if newly_started {
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
        if !newly_started && previous_position == position {
            return;
        }
        apply_files_drag_selection(
            &files_selection_for_drag_update,
            anchor,
            previous_position,
            position,
            &original_selection,
        );
    });

    let drag_selection_state_for_end = Rc::clone(&files_drag_selection_state);
    files_drag_selection.connect_drag_end(move |_, _, _| {
        *drag_selection_state_for_end.borrow_mut() = FilesDragSelectionState::default();
    });
    files_list.add_controller(files_drag_selection);

    let files_scroll = gtk::ScrolledWindow::new();
    files_scroll.set_hexpand(true);
    files_scroll.set_vexpand(true);
    files_scroll.set_min_content_height(120);
    files_scroll.set_propagate_natural_height(false);
    files_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);

    let files_more_button = gtk::Button::with_label("Load more tracks");
    files_more_button.add_css_class("flat");
    files_more_button.set_halign(gtk::Align::Center);
    files_more_button.set_margin_top(8);
    files_more_button.set_margin_bottom(8);
    files_more_button.set_visible(false);
    let append_page_slot = Rc::clone(&files_append_page_slot);
    files_more_button.connect_clicked(move |_| {
        let append_page = append_page_slot.borrow().as_ref().cloned();
        if let Some(append_page) = append_page {
            append_page();
        }
    });

    let files_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    files_content.set_hexpand(true);
    files_content.set_vexpand(true);
    files_content.append(&files_list);
    files_content.append(&files_more_button);
    files_scroll.set_child(Some(&files_content));
    files_popover_bin.set_child(Some(&files_scroll));

    let files_paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    files_paned.add_css_class("files-browser-paned");
    files_paned.set_wide_handle(true);
    files_paned.set_start_child(Some(&files_sidebar_scroll));
    files_paned.set_end_child(Some(&files_popover_bin));
    files_paned.set_resize_start_child(false);
    files_paned.set_shrink_start_child(false);
    files_paned.set_position(FILES_SIDEBAR_DEFAULT_WIDTH);
    files_paned.set_hexpand(true);
    files_paned.set_vexpand(true);
    files_paned.connect_position_notify(|paned| {
        let position = clamp_files_sidebar_position(paned.position());
        if position != paned.position() {
            paned.set_position(position);
        }
    });
    files_browser_content.append(&files_paned);

    let files_status_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    files_status_bar.add_css_class("files-browser-statusbar");
    files_status_bar.set_hexpand(true);
    let files_status = gtk::Label::new(Some("Loading home directory…"));
    files_status.set_xalign(0.0);
    files_status.set_halign(gtk::Align::Fill);
    files_status.set_hexpand(true);
    configure_ellipsized_label(&files_status);
    files_status.add_css_class("dimmed");
    files_status.set_margin_start(12);
    files_status.set_margin_end(12);
    files_status.set_margin_top(8);
    files_status.set_margin_bottom(8);
    files_status_bar.append(&files_status);
    files_browser_content.append(&files_status_bar);

    let files_status_base = Rc::new(RefCell::new("Loading home directory…".to_owned()));
    let update_files_status: Rc<dyn Fn()> = {
        let selection = files_selection.downgrade();
        let status = files_status.downgrade();
        let base = Rc::clone(&files_status_base);
        Rc::new(move || {
            let (Some(selection), Some(status)) = (selection.upgrade(), status.upgrade()) else {
                return;
            };
            let selected = selection.selection().size();
            let mut message = base.borrow().clone();
            if selected > 0 {
                message.push_str(&format!("  ·  {selected} selected"));
            }
            status.set_text(&message);
        })
    };
    let update_status_on_selection = Rc::clone(&update_files_status);
    let selection_for_play_tooltips = files_selection.clone();
    let entries_for_play_tooltips = Rc::clone(&files_entries);
    let visible_rows_for_play_tooltips = Rc::clone(&files_visible_rows);
    files_selection.connect_selection_changed(move |_, _, _| {
        update_status_on_selection();
        refresh_files_track_play_tooltips(
            &selection_for_play_tooltips,
            &entries_for_play_tooltips.borrow(),
            &visible_rows_for_play_tooltips,
        );
    });

    let entries_for_open = Rc::clone(&files_entries);
    let refresh_for_open = Rc::downgrade(&files_refresh_slot);
    let engine_for_open = Rc::clone(&audio_engine);
    files_list.connect_activate(move |_, position| {
        let entries = entries_for_open.borrow();
        let Some((path, is_directory)) = entries.get(position as usize).cloned() else {
            return;
        };
        if is_directory {
            drop(entries);
            if let Some(refresh) = refresh_for_open
                .upgrade()
                .and_then(|slot| slot.borrow().as_ref().cloned())
            {
                refresh(Some(path));
            }
            return;
        }

        let queue = files_folder_track_paths(entries.as_slice());
        let Some(index) = queue.iter().position(|candidate| candidate == &path) else {
            return;
        };
        if let Err(error) = engine_for_open
            .set_queue_at(queue, index)
            .and_then(|()| engine_for_open.play())
        {
            tracing::warn!(%error, path = %path.display(), "Could not play selected file");
        }
    });

    files_page.append(&files_card);

    let files_clamp = adw::Clamp::new();
    files_clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    files_clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    files_clamp.set_hexpand(true);
    files_clamp.set_vexpand(true);
    files_clamp.set_child(Some(&files_page));
    attach_page_scroll_fallback(&files_clamp, &files_scroll);

    let clear_selection_gesture = gtk::GestureClick::new();
    clear_selection_gesture.set_button(1);
    clear_selection_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let files_selection_for_clear = files_selection.clone();
    clear_selection_gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(surface) = gesture.widget() else {
            return;
        };
        if files_surface_point_is_empty(&surface, x, y) {
            files_selection_for_clear.unselect_all();
        }
    });
    files_clamp.add_controller(clear_selection_gesture);

    let now_playing_page = gtk::Box::new(gtk::Orientation::Vertical, PAGE_SECTION_SPACING);
    now_playing_page.add_css_class("now-playing-page");
    configure_page_container(&now_playing_page);
    now_playing_page.set_halign(gtk::Align::Fill);
    attach_context_menu_gesture(
        &now_playing_page,
        &Rc::downgrade(&context_menu_slot),
        ContextMenuTarget::CurrentTrack,
    );
    let now_playing_heading = page_heading("Now Playing", "");
    let now_playing_location = now_playing_heading
        .last_child()
        .and_downcast::<gtk::Label>()
        .expect("Now Playing heading should contain a subtitle label");
    configure_ellipsized_label(&now_playing_location);
    now_playing_page.append(&now_playing_heading);

    let now_playing_sections = gtk::Box::new(
        gtk::Orientation::Vertical,
        now_playing_content_spacing(false),
    );
    now_playing_sections.set_hexpand(true);
    now_playing_sections.set_vexpand(true);
    now_playing_sections.set_halign(gtk::Align::Fill);

    let now_playing_hero = gtk::Box::new(
        gtk::Orientation::Horizontal,
        now_playing_hero_spacing(false),
    );
    now_playing_hero.set_hexpand(true);
    now_playing_hero.set_halign(gtk::Align::Fill);
    now_playing_hero.set_valign(gtk::Align::Start);
    now_playing_hero.set_vexpand(false);
    let now_playing_artwork = gtk::Image::from_icon_name("media-optical-symbolic");
    now_playing_artwork.set_pixel_size(144);
    let now_playing_artwork_picture = gtk::Picture::new();
    now_playing_artwork_picture.set_content_fit(gtk::ContentFit::Cover);
    now_playing_artwork_picture.set_can_shrink(true);
    now_playing_artwork_picture.set_hexpand(true);
    now_playing_artwork_picture.set_vexpand(true);
    now_playing_artwork_picture.set_halign(gtk::Align::Fill);
    now_playing_artwork_picture.set_valign(gtk::Align::Fill);
    now_playing_artwork_picture.set_visible(false);
    now_playing_artwork_picture.set_margin_top(10);
    now_playing_artwork_picture.set_margin_bottom(10);
    now_playing_artwork_picture.set_margin_start(10);
    now_playing_artwork_picture.set_margin_end(10);
    now_playing_artwork_picture.add_css_class("now-playing-artwork-picture");
    let now_playing_artwork_slot = gtk::Overlay::new();
    now_playing_artwork_slot.set_child(Some(&now_playing_artwork));
    now_playing_artwork_slot.add_overlay(&now_playing_artwork_picture);
    now_playing_artwork_slot.set_measure_overlay(&now_playing_artwork_picture, false);
    now_playing_artwork_slot.set_clip_overlay(&now_playing_artwork_picture, true);
    let now_playing_artwork_frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
    now_playing_artwork_frame.add_css_class("card");
    now_playing_artwork_frame.add_css_class("now-playing-glass-card");
    now_playing_artwork_frame.set_child(Some(&now_playing_artwork_slot));
    now_playing_artwork_frame.set_size_request(256, 256);
    now_playing_artwork_frame.set_halign(gtk::Align::Start);
    now_playing_artwork_frame.set_margin_bottom(NOW_PLAYING_HERO_BOTTOM_INSET);
    now_playing_artwork_frame.set_valign(gtk::Align::Start);

    let now_playing_background = gtk::Picture::new();
    now_playing_background.set_content_fit(gtk::ContentFit::Cover);
    now_playing_background.set_can_shrink(true);
    now_playing_background.set_hexpand(true);
    now_playing_background.set_vexpand(true);
    now_playing_background.set_halign(gtk::Align::Fill);
    now_playing_background.set_valign(gtk::Align::Fill);
    now_playing_background.add_css_class("now-playing-background");
    now_playing_background.set_visible(false);

    let now_playing_details = gtk::Box::new(gtk::Orientation::Vertical, 6);
    now_playing_details.set_hexpand(true);
    now_playing_details.set_vexpand(false);
    now_playing_details.set_halign(gtk::Align::Fill);
    now_playing_details.set_valign(gtk::Align::Fill);
    now_playing_details.set_size_request(-1, 258);
    let now_playing_title = gtk::Label::new(Some("Nothing playing"));
    now_playing_title.set_xalign(0.0);
    now_playing_title.set_yalign(0.0);
    now_playing_title.add_css_class("title-1");
    now_playing_title.add_css_class("now-playing-track-title");
    configure_now_playing_text(&now_playing_title);
    let now_playing_artist = gtk::Label::new(Some("Choose a track to start listening"));
    now_playing_artist.set_xalign(0.0);
    now_playing_artist.set_opacity(0.0);
    now_playing_artist.add_css_class("title-3");
    now_playing_artist.add_css_class("now-playing-artist-link");
    keep_now_playing_link_cursor_default(&now_playing_artist);
    configure_now_playing_text(&now_playing_artist);
    now_playing_artist.set_hexpand(true);
    now_playing_artist.set_halign(gtk::Align::Fill);
    now_playing_artist.set_can_target(false);
    now_playing_artist.set_focusable(false);
    let now_playing_album = gtk::Label::new(Some("Your music will appear here"));
    now_playing_album.set_xalign(0.0);
    now_playing_album.set_opacity(0.0);
    now_playing_album.add_css_class("dimmed");
    now_playing_album.add_css_class("now-playing-album-link");
    keep_now_playing_link_cursor_default(&now_playing_album);
    configure_now_playing_text(&now_playing_album);
    now_playing_album.set_hexpand(true);
    now_playing_album.set_halign(gtk::Align::Fill);
    now_playing_album.set_can_target(false);
    now_playing_album.set_focusable(false);
    now_playing_details.append(&now_playing_title);
    now_playing_details.append(&now_playing_artist);
    now_playing_details.append(&now_playing_album);
    let visualizer_spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    visualizer_spacer.set_vexpand(true);
    now_playing_details.append(&visualizer_spacer);

    let visualizer_panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
    visualizer_panel.add_css_class("card");
    visualizer_panel.add_css_class("now-playing-glass-card");
    visualizer_panel.add_css_class("now-playing-visualizer-card");
    visualizer_panel.set_hexpand(true);
    visualizer_panel.set_halign(gtk::Align::Fill);
    visualizer_panel.set_margin_top(12);
    visualizer_panel.set_margin_bottom(NOW_PLAYING_HERO_BOTTOM_INSET);
    visualizer_panel.set_valign(gtk::Align::End);
    let visualizer_heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let visualizer_title = gtk::Label::new(Some("LIVE VISUALIZER"));
    visualizer_title.set_xalign(0.0);
    visualizer_title.add_css_class("caption");
    visualizer_title.add_css_class("accent");
    visualizer_heading.set_margin_top(12);
    visualizer_heading.set_margin_start(14);
    visualizer_heading.set_margin_end(14);
    visualizer_heading.append(&visualizer_title);
    let (visualizer_area, visualizer_levels) = create_visualizer();
    visualizer_area.set_margin_start(14);
    visualizer_area.set_margin_end(14);
    visualizer_area.set_margin_bottom(12);
    visualizer_panel.append(&visualizer_heading);
    visualizer_panel.append(&visualizer_area);
    now_playing_details.append(&visualizer_panel);

    now_playing_hero.append(&now_playing_artwork_frame);
    now_playing_hero.append(&now_playing_details);
    now_playing_sections.append(&now_playing_hero);

    let lyrics_panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
    lyrics_panel.add_css_class("card");
    lyrics_panel.add_css_class("now-playing-glass-card");
    lyrics_panel.add_css_class("now-playing-lyrics-panel");
    lyrics_panel.set_hexpand(true);
    lyrics_panel.set_halign(gtk::Align::Fill);
    lyrics_panel.set_vexpand(true);
    lyrics_panel.set_margin_top(0);
    lyrics_panel.set_margin_bottom(2);
    let lyrics_heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let lyrics_title = gtk::Label::new(Some("LYRICS"));
    lyrics_title.set_xalign(0.0);
    lyrics_title.add_css_class("caption");
    lyrics_title.add_css_class("accent");
    let lyrics_status = gtk::Label::new(Some("No track selected"));
    lyrics_status.set_xalign(1.0);
    lyrics_status.set_hexpand(true);
    lyrics_status.add_css_class("dimmed");
    lyrics_status.add_css_class("caption");
    lyrics_heading.set_margin_top(10);
    lyrics_heading.set_margin_start(14);
    lyrics_heading.set_margin_end(14);
    lyrics_heading.append(&lyrics_title);
    lyrics_heading.append(&lyrics_status);

    let lyrics_list = gtk::ListBox::new();
    lyrics_list.set_selection_mode(gtk::SelectionMode::None);
    lyrics_list.set_show_separators(false);
    let lyrics_scroll = gtk::ScrolledWindow::new();
    lyrics_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    lyrics_scroll.set_size_request(-1, 150);
    lyrics_scroll.set_vexpand(true);
    lyrics_scroll.set_margin_start(14);
    lyrics_scroll.set_margin_end(14);
    lyrics_scroll.set_margin_bottom(8);
    lyrics_scroll.set_child(Some(&lyrics_list));
    let lyrics_empty = gtk::Label::new(Some(
        "Synchronized lyrics from this folder or LRCLIB will appear here when available.",
    ));
    configure_wrapped_label(&lyrics_empty);
    lyrics_empty.set_justify(gtk::Justification::Center);
    lyrics_empty.set_halign(gtk::Align::Fill);
    lyrics_empty.set_valign(gtk::Align::Center);
    lyrics_empty.set_margin_top(16);
    lyrics_empty.set_margin_bottom(16);
    lyrics_empty.add_css_class("dimmed");
    let lyrics_content = gtk::Stack::new();
    lyrics_content.set_hexpand(true);
    lyrics_content.set_vexpand(true);
    lyrics_content.set_transition_type(gtk::StackTransitionType::Crossfade);
    lyrics_content.set_transition_duration(160);
    let lyrics_fade_mask = LyricsFadeMask::new(&lyrics_scroll);
    lyrics_content.add_named(&lyrics_fade_mask, Some("lyrics"));
    lyrics_content.add_named(&lyrics_empty, Some("empty"));
    lyrics_content.set_visible_child_name("empty");
    lyrics_panel.append(&lyrics_heading);
    lyrics_panel.append(&lyrics_content);
    now_playing_sections.append(&lyrics_panel);
    now_playing_page.append(&now_playing_sections);

    let now_playing_clamp = adw::Clamp::new();
    now_playing_clamp.set_maximum_size(PAGE_CONTENT_MAXIMUM_WIDTH);
    now_playing_clamp.set_tightening_threshold(PAGE_CONTENT_TIGHTENING_THRESHOLD);
    now_playing_clamp.set_hexpand(true);
    now_playing_clamp.set_halign(gtk::Align::Fill);
    now_playing_clamp.set_vexpand(true);
    now_playing_clamp.set_child(Some(&now_playing_page));
    let now_playing_scroll = gtk::ScrolledWindow::new();
    now_playing_scroll.set_hexpand(true);
    now_playing_scroll.set_vexpand(true);
    now_playing_scroll.set_policy(gtk::PolicyType::Never, now_playing_page_scroll_policy());
    now_playing_scroll.set_child(Some(&now_playing_clamp));
    let now_playing_backdrop = gtk::Box::new(gtk::Orientation::Vertical, 0);
    now_playing_backdrop.set_hexpand(true);
    now_playing_backdrop.set_vexpand(true);

    let now_playing_overlay = gtk::Overlay::new();
    now_playing_overlay.set_child(Some(&now_playing_backdrop));
    now_playing_overlay.add_overlay(&now_playing_background);
    now_playing_overlay.set_measure_overlay(&now_playing_background, false);
    now_playing_overlay.set_clip_overlay(&now_playing_background, true);
    let now_playing_background_shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
    now_playing_background_shade.set_hexpand(true);
    now_playing_background_shade.set_vexpand(true);
    now_playing_background_shade.set_can_target(false);
    now_playing_background_shade.set_visible(now_playing_background.is_visible());
    now_playing_background_shade.add_css_class("now-playing-background-shade");
    let shade_for_background = now_playing_background_shade.downgrade();
    now_playing_background.connect_visible_notify(move |background| {
        if let Some(shade) = shade_for_background.upgrade() {
            shade.set_visible(background.is_visible());
        }
    });
    now_playing_overlay.add_overlay(&now_playing_background_shade);
    now_playing_overlay.set_measure_overlay(&now_playing_background_shade, false);
    now_playing_overlay.set_clip_overlay(&now_playing_background_shade, true);
    now_playing_overlay.add_overlay(&now_playing_scroll);
    now_playing_overlay.set_measure_overlay(&now_playing_scroll, true);
    now_playing_overlay.set_clip_overlay(&now_playing_scroll, true);

    let now_playing_css = gtk::CssProvider::new();
    now_playing_css.load_from_string(
        r#"
            .feedback-pill {
                padding: 3px 6px;
                border-radius: 9999px;
                font-weight: 600;
            }

            .feedback-pill-neutral {
                background-color: alpha(@theme_fg_color, 0.08);
            }

            .feedback-dialog-section {
                margin-top: 10px;
                margin-bottom: 4px;
                padding-bottom: 5px;
                border-bottom: 1px solid alpha(@theme_fg_color, 0.12);
                font-weight: 700;
                letter-spacing: 0.06em;
                color: @theme_unfocused_fg_color;
            }

            .feedback-dialog-row {
                padding: 3px 0;
            }

            .feedback-dialog-key,
            .feedback-dialog-note {
                color: @theme_unfocused_fg_color;
            }

            .feedback-dialog-value {
                font-weight: 600;
            }

            .now-playing-artwork-picture {
                border-radius: 10px;
            }

            .track-row {
                padding: 2px 12px;
                border-radius: 9px;
            }

            .track-leading-play-button,
            .track-leading-play-button:hover,
            .track-leading-play-button:active {
                min-width: 20px;
                min-height: 20px;
                padding: 0;
                background-color: transparent;
                background-image: none;
                border-color: transparent;
                box-shadow: none;
            }

            .playback-active-track {
                background-color: alpha(@accent_bg_color, 0.10);
                border-radius: 9px;
            }

            @keyframes neyva-equalizer-one {
                0% { min-height: 5px; opacity: 0.60; }
                16% { min-height: 10px; opacity: 0.92; }
                38% { min-height: 7px; opacity: 0.76; }
                61% { min-height: 15px; opacity: 1; }
                82% { min-height: 9px; opacity: 0.84; }
                100% { min-height: 5px; opacity: 0.60; }
            }

            @keyframes neyva-equalizer-two {
                0% { min-height: 12px; opacity: 0.92; }
                21% { min-height: 7px; opacity: 0.74; }
                44% { min-height: 15px; opacity: 1; }
                68% { min-height: 9px; opacity: 0.84; }
                87% { min-height: 13px; opacity: 0.96; }
                100% { min-height: 12px; opacity: 0.92; }
            }

            @keyframes neyva-equalizer-three {
                0% { min-height: 8px; opacity: 0.80; }
                18% { min-height: 14px; opacity: 1; }
                43% { min-height: 6px; opacity: 0.68; }
                64% { min-height: 11px; opacity: 0.91; }
                82% { min-height: 5px; opacity: 0.64; }
                100% { min-height: 8px; opacity: 0.80; }
            }

            .track-equalizer-bar {
                min-width: 3px;
                min-height: 4px;
                background-color: @accent_bg_color;
                border-radius: 2px;
            }

            .track-equalizer-bar-one {
                min-height: 6px;
            }

            .track-equalizer-bar-two {
                min-height: 12px;
            }

            .track-equalizer-bar-three {
                min-height: 8px;
            }

            .track-playing .track-equalizer-bar-one {
                animation: neyva-equalizer-one 860ms ease-in-out infinite;
            }

            .track-playing .track-equalizer-bar-two {
                animation: neyva-equalizer-two 1130ms ease-in-out infinite;
                animation-delay: 190ms;
            }

            .track-playing .track-equalizer-bar-three {
                animation: neyva-equalizer-three 970ms cubic-bezier(0.4, 0, 0.6, 1) infinite;
                animation-delay: 370ms;
            }

            .now-playing-lyrics-panel list,
            .now-playing-lyrics-panel row {
                background-color: transparent;
            }

            .now-playing-link-hover {
                color: @accent_color;
            }

            .now-playing-lyrics-panel label.lyrics-active-accent {
                color: @accent_color;
            }

            .artist-artwork-frame {
                border-radius: 9999px;
                background-color: alpha(@card_bg_color, 0.85);
            }

            .artist-artwork-picture {
                border-radius: 9999px;
            }
        "#,
    );
    let files_browser_css = gtk::CssProvider::new();
    files_browser_css.load_from_string(
        r#"
            .files-browser-toolbar {
                background-color: @theme_bg_color;
                border-bottom: 1px solid alpha(@theme_fg_color, 0.15);
                border-top-left-radius: 11px;
                border-top-right-radius: 11px;
                padding: 8px 10px;
            }

            .files-browser-location {
                background-color: @card_bg_color;
                border: 1px solid alpha(@theme_fg_color, 0.15);
                border-radius: 8px;
                padding: 2px 4px;
            }

            .files-browser-sidebar,
            .files-browser-sidebar-scroll {
                background-color: @theme_bg_color;
            }

            .files-browser-sidebar-scroll {
                border-right: 1px solid alpha(@theme_fg_color, 0.15);
            }

            .files-browser-statusbar {
                background-color: alpha(@theme_fg_color, 0.06);
                border-top: 1px solid alpha(@theme_fg_color, 0.13);
                border-bottom-left-radius: 10px;
                border-bottom-right-radius: 10px;
            }

            .files-browser-list {
                background-color: transparent;
                border-radius: 0;
            }

            .files-browser-list > row {
                border-radius: 0;
            }

            .files-browser-list > row:not(:selected) {
                background-color: transparent;
            }

            .files-browser-list > row:not(:selected):hover > .files-browser-row {
                background-color: alpha(@theme_fg_color, 0.08);
                border-radius: 8px;
            }

            .files-browser-list > row:not(:selected) > .files-browser-row.playback-active-track {
                background-color: alpha(@accent_bg_color, 0.10);
                border-radius: 9px;
            }

        "#,
    );
    let collection_grid_css = gtk::CssProvider::new();
    collection_grid_css.load_from_string(&collection_grid_css_text());
    let settings_css = gtk::CssProvider::new();
    settings_css.load_from_string(
        r#"
            .compact-settings-group {
                margin-top: -4px;
            }
        "#,
    );
    let context_menu_css = gtk::CssProvider::new();
    context_menu_css.load_from_string(
        r#"
            .neyva-context-menu button.model,
            .neyva-context-menu label {
                font-weight: 400;
            }
        "#,
    );
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &collection_grid_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &settings_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &context_menu_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &now_playing_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &files_browser_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    apply_now_playing_theme_styles();

    let settings_page = adw::PreferencesPage::new();
    settings_page.set_title("Settings");

    let appearance_group = adw::PreferencesGroup::new();
    appearance_group.set_title("Appearance");
    let appearance_model = gtk::StringList::new(&["Follow system", "Light", "Dark"]);
    let appearance_selector = adw::ComboRow::new();
    appearance_selector.set_title("Color scheme");
    appearance_selector.set_subtitle("Use your desktop preference or choose Light or Dark.");
    appearance_selector.set_model(Some(&appearance_model));
    appearance_selector.set_selected(match config.appearance.color_scheme {
        ColorScheme::System => 0,
        ColorScheme::Light => 1,
        ColorScheme::Dark => 2,
    });
    appearance_group.add(&appearance_selector);

    let accent_color_row = adw::ActionRow::new();
    configure_action_row_text(&accent_color_row);
    accent_color_row.set_title("Accent color");
    accent_color_row.set_subtitle("Choose Neyva's accent color or follow your desktop.");
    let accent_color_swatches = gtk::FlowBox::new();
    accent_color_swatches.set_selection_mode(gtk::SelectionMode::None);
    accent_color_swatches.set_min_children_per_line(2);
    accent_color_swatches.set_max_children_per_line(5);
    accent_color_swatches.set_row_spacing(6);
    accent_color_swatches.set_column_spacing(6);
    accent_color_swatches.set_halign(gtk::Align::End);

    if let Some(display) = gtk::gdk::Display::default() {
        let swatch_css = gtk::CssProvider::new();
        swatch_css.load_from_string(accent_swatch_css());
        gtk::style_context_add_provider_for_display(
            &display,
            &swatch_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let accent_swatch_definitions = [
        (AccentColorPreference::System, "System", "system"),
        (AccentColorPreference::Blue, "Blue", "blue"),
        (AccentColorPreference::Teal, "Teal", "teal"),
        (AccentColorPreference::Green, "Green", "green"),
        (AccentColorPreference::Yellow, "Yellow", "yellow"),
        (AccentColorPreference::Orange, "Orange", "orange"),
        (AccentColorPreference::Red, "Red", "red"),
        (AccentColorPreference::Pink, "Pink", "pink"),
        (AccentColorPreference::Purple, "Purple", "purple"),
        (AccentColorPreference::Slate, "Slate", "slate"),
    ];
    let mut accent_swatch_buttons = Vec::new();
    let mut first_accent_swatch: Option<gtk::ToggleButton> = None;
    let selected_accent_swatch = Rc::new(RefCell::new(None::<gtk::ToggleButton>));
    for (preference, label, css_name) in accent_swatch_definitions {
        let button = gtk::ToggleButton::new();
        if let Some(first) = first_accent_swatch.as_ref() {
            button.set_group(Some(first));
        } else {
            first_accent_swatch = Some(button.clone());
        }
        button.add_css_class("accent-swatch");
        button.add_css_class(&format!("accent-swatch-{css_name}"));
        button.set_tooltip_text(Some(label));
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_pixel_size(14);
        check.set_visible(preference == config.appearance.accent_color);
        button.set_child(Some(&check));
        button.set_size_request(30, 30);
        button.set_halign(gtk::Align::Center);
        button.set_valign(gtk::Align::Center);
        button.set_hexpand(false);
        button.set_vexpand(false);
        let check_for_toggle = check.clone();
        button.connect_toggled(move |button| {
            check_for_toggle.set_visible(button.is_active());
        });
        let is_selected = preference == config.appearance.accent_color;
        button.set_active(is_selected);
        if is_selected {
            *selected_accent_swatch.borrow_mut() = Some(button.clone());
        }
        accent_color_swatches.append(&button);
        accent_swatch_buttons.push((button, preference));
    }
    accent_color_row.add_suffix(&accent_color_swatches);
    appearance_group.add(&accent_color_row);

    let remember_window_size_row = adw::SwitchRow::new();
    configure_action_row_text(&remember_window_size_row);
    remember_window_size_row.set_title("Remember window size");
    remember_window_size_row.set_subtitle("Restore the last normal window size when Neyva opens.");
    remember_window_size_row.set_active(config.window.remember_size);
    appearance_group.add(&remember_window_size_row);
    settings_page.add(&appearance_group);

    let remember_size_config = Rc::clone(&config_state);
    let remember_size_path = config_path.clone();
    let remember_size_window = window.clone();
    remember_window_size_row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let mut config = remember_size_config.borrow_mut();
        let previous = config.window.clone();
        if previous.remember_size == enabled {
            return;
        }

        config.window.remember_size = enabled;
        if enabled && !remember_size_window.is_maximized() && !remember_size_window.is_fullscreen()
        {
            let width = remember_size_window.width();
            let height = remember_size_window.height();
            if (WINDOW_MINIMUM_WIDTH..=8192).contains(&width)
                && (WINDOW_MINIMUM_HEIGHT..=8192).contains(&height)
            {
                config.window.width = Some(width);
                config.window.height = Some(height);
            }
        }

        if let Err(error) = config.save(&remember_size_path) {
            config.window = previous.clone();
            drop(config);
            row.set_active(previous.remember_size);
            tracing::warn!(%error, "Could not save the window size preference");
        }
    });

    let background_group = adw::PreferencesGroup::new();
    background_group.set_title("Background");
    background_group.set_description(Some(
        "Choose how Neyva starts and what stays active after the window closes.",
    ));

    let keep_running_row = adw::SwitchRow::new();
    configure_action_row_text(&keep_running_row);
    keep_running_row.set_title("Keep running in background");
    keep_running_row
        .set_subtitle("Keep playback and media controls active after closing the window.");
    keep_running_row.set_active(config.background.keep_running);
    background_group.add(&keep_running_row);

    let start_in_background_row = adw::SwitchRow::new();
    configure_action_row_text(&start_in_background_row);
    start_in_background_row.set_title("Start in background");
    start_in_background_row
        .set_subtitle("Start without opening the window. Activate Neyva to show it.");
    start_in_background_row.set_active(config.background.start_in_background);
    start_in_background_row.set_sensitive(config.background.keep_running);
    background_group.add(&start_in_background_row);

    let show_tray_icon_row = adw::SwitchRow::new();
    configure_action_row_text(&show_tray_icon_row);
    show_tray_icon_row.set_title("Show system tray icon");
    show_tray_icon_row
        .set_subtitle("Show Neyva in the system tray when a compatible tray host is available.");
    show_tray_icon_row.set_active(config.background.show_tray_icon);
    background_group.add(&show_tray_icon_row);

    let notifications_group = adw::PreferencesGroup::new();
    notifications_group.set_title("Notifications");
    notifications_group.set_description(Some(
        "Choose which playback events trigger a desktop notification.",
    ));

    let notifications_enabled_row = adw::SwitchRow::new();
    configure_action_row_text(&notifications_enabled_row);
    notifications_enabled_row.set_title("Enable playback notifications");
    notifications_enabled_row.set_subtitle("Enable the notification options below.");
    notifications_enabled_row.set_active(config.background.notifications_enabled);
    notifications_group.add(&notifications_enabled_row);

    let now_playing_row = adw::SwitchRow::new();
    configure_action_row_text(&now_playing_row);
    now_playing_row.set_title("Now Playing");
    now_playing_row.set_subtitle("Notify when playback starts or the track changes.");
    now_playing_row.set_active(config.background.now_playing);
    now_playing_row.set_sensitive(config.background.notifications_enabled);
    notifications_group.add(&now_playing_row);

    let playback_finished_row = adw::SwitchRow::new();
    configure_action_row_text(&playback_finished_row);
    playback_finished_row.set_title("Playback Finished");
    playback_finished_row.set_subtitle("Notify when the playback queue finishes.");
    playback_finished_row.set_active(config.background.playback_finished);
    playback_finished_row.set_sensitive(config.background.notifications_enabled);
    notifications_group.add(&playback_finished_row);

    let playback_group = adw::PreferencesGroup::new();
    playback_group.add_css_class("compact-settings-group");
    playback_group.set_title("Playback");
    let skip_trailing_silence_row = adw::SwitchRow::new();
    configure_action_row_text(&skip_trailing_silence_row);
    skip_trailing_silence_row.set_title("Skip trailing silence");
    skip_trailing_silence_row.set_subtitle("Skip detected silence at the end of each track.");
    skip_trailing_silence_row.set_active(config.playback.skip_trailing_silence);
    playback_group.add(&skip_trailing_silence_row);

    let hide_playback_volume_row = adw::SwitchRow::new();
    configure_action_row_text(&hide_playback_volume_row);
    hide_playback_volume_row.set_title("Hide playback volume control");
    hide_playback_volume_row.set_subtitle("Hide the volume button in the playback dock.");
    hide_playback_volume_row.set_active(config.playback.hide_playback_volume);
    playback_group.add(&hide_playback_volume_row);

    let shortcuts_group = adw::PreferencesGroup::new();
    shortcuts_group.set_title("Global Shortcuts");
    shortcuts_group.set_description(Some(
        "Control playback or quit Neyva system-wide. Your desktop manages key assignments.",
    ));
    let global_shortcuts_enabled_row = adw::SwitchRow::new();
    configure_action_row_text(&global_shortcuts_enabled_row);
    global_shortcuts_enabled_row.set_title("Enable global shortcuts");
    global_shortcuts_enabled_row.set_subtitle("Register these shortcuts with your desktop.");
    global_shortcuts_enabled_row.set_active(config.global_shortcuts.enabled);
    shortcuts_group.add(&global_shortcuts_enabled_row);

    for (title, suggested) in [
        ("Play", "Suggested: Media Play"),
        ("Pause", "Suggested: Media Pause"),
        ("Stop", "Suggested: Media Stop"),
        ("Next track", "Suggested: Media Next"),
        ("Previous track", "Suggested: Media Previous"),
        ("Quit Neyva", "Suggested: Ctrl + Alt + Q"),
    ] {
        let row = adw::ActionRow::new();
        configure_action_row_text(&row);
        row.set_title(title);
        row.set_subtitle(suggested);
        row.set_sensitive(config.global_shortcuts.enabled);
        shortcuts_group.add(&row);
    }

    let configure_shortcuts_row = adw::ActionRow::new();
    configure_action_row_text(&configure_shortcuts_row);
    configure_shortcuts_row.set_title("Customize shortcuts");
    configure_shortcuts_row.set_subtitle("Open the desktop shortcut editor.");
    let configure_shortcuts_button = gtk::Button::with_label("Configure");
    configure_shortcuts_button.add_css_class("flat");
    configure_shortcuts_button.set_sensitive(config.global_shortcuts.enabled);
    configure_shortcuts_row.add_suffix(&configure_shortcuts_button);
    shortcuts_group.add(&configure_shortcuts_row);

    let audio_group = adw::PreferencesGroup::new();
    audio_group.set_title("Audio Output");
    audio_group.set_description(Some(
        "Choose the audio backend and output device used by Neyva.",
    ));

    let backend_names: Vec<&str> = if cfg!(feature = "alsa-direct") {
        vec!["PipeWire", "ALSA Direct"]
    } else {
        vec!["PipeWire"]
    };
    let audio_backend_model = gtk::StringList::new(&backend_names);
    let audio_backend_selector = adw::ComboRow::new();
    audio_backend_selector.set_title("Output backend");
    audio_backend_selector.set_subtitle(if cfg!(feature = "alsa-direct") {
        "PipeWire uses the desktop audio graph. ALSA Direct supports hardware PCM in Native PCM mode and may fall back to PipeWire."
    } else {
        "PipeWire uses the desktop audio graph."
    });
    audio_backend_selector.set_factory(Some(&audio_backend_factory()));
    audio_backend_selector.set_model(Some(&audio_backend_model));
    audio_backend_selector.set_selected(match config.audio.backend {
        AudioBackendKind::PipeWire => 0,
        AudioBackendKind::AlsaDirect if cfg!(feature = "alsa-direct") => 1,
        AudioBackendKind::AlsaDirect => 0,
    });
    audio_group.add(&audio_backend_selector);

    let discovered_audio_devices =
        Rc::new(RefCell::new(Vec::<crate::audio::AudioOutputDevice>::new()));
    let output_device_values = Rc::new(RefCell::new(Vec::new()));
    let output_device_sync = Rc::new(Cell::new(false));
    let output_device_selector = adw::ComboRow::new();
    output_device_selector.set_title("Output device");
    output_device_selector
        .set_subtitle("Follow your desktop's default output or pin Neyva to a specific device.");
    populate_audio_output_selector(
        &output_device_selector,
        &discovered_audio_devices.borrow(),
        config.audio.device.as_deref(),
        &output_device_values,
        &output_device_sync,
    );
    audio_group.add(&output_device_selector);

    let refresh_audio_devices_row = adw::ActionRow::new();
    configure_action_row_text(&refresh_audio_devices_row);
    refresh_audio_devices_row.set_title("Available output devices");
    refresh_audio_devices_row
        .set_subtitle("Refresh the list after connecting or removing audio hardware.");
    let refresh_audio_devices_button = gtk::Button::with_label("Refresh");
    refresh_audio_devices_button.add_css_class("flat");
    refresh_audio_devices_row.add_suffix(&refresh_audio_devices_button);
    audio_group.add(&refresh_audio_devices_row);

    let native_pcm_switch = adw::SwitchRow::new();
    configure_action_row_text(&native_pcm_switch);
    native_pcm_switch.set_title("Native PCM / No DSP");
    native_pcm_switch.set_subtitle(
        "Bypasses Neyva's software DSP and volume. ALSA Direct may block other audio apps.",
    );
    native_pcm_switch.set_active(config.audio.native_pcm);
    native_pcm_switch.set_sensitive(true);
    audio_group.add(&native_pcm_switch);

    let hardware_volume_row = adw::ActionRow::new();
    configure_action_row_text(&hardware_volume_row);
    hardware_volume_row.set_title("ALSA mixer volume");
    hardware_volume_row.set_subtitle("Reports ALSA mixer playback-volume availability and use.");
    let hardware_volume_status_label = gtk::Label::new(Some("Idle"));
    hardware_volume_status_label.set_halign(gtk::Align::End);
    hardware_volume_status_label.set_width_chars(1);
    hardware_volume_status_label.set_max_width_chars(18);
    hardware_volume_status_label.set_valign(gtk::Align::Center);
    hardware_volume_status_label.set_single_line_mode(true);
    hardware_volume_status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    hardware_volume_status_label.add_css_class("caption");
    hardware_volume_status_label.add_css_class("dimmed");
    configure_label_overflow_tooltip(&hardware_volume_status_label);
    hardware_volume_row.add_suffix(&hardware_volume_status_label);
    audio_group.add(&hardware_volume_row);

    let audio_volume_row = adw::ActionRow::new();
    configure_action_row_text(&audio_volume_row);
    audio_volume_row.set_title("Playback volume");
    audio_volume_row
        .set_subtitle("Adjusts playback volume immediately. Unavailable in Native PCM mode.");
    let audio_preferences_volume =
        gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    audio_preferences_volume.set_digits(0);
    audio_preferences_volume.set_draw_value(true);
    audio_preferences_volume.set_size_request(190, -1);
    audio_preferences_volume.set_value(if config.audio.native_pcm {
        100.0
    } else {
        config.audio.volume as f64 * 100.0
    });
    audio_preferences_volume.set_sensitive(!config.audio.native_pcm);
    audio_preferences_volume.set_tooltip_text(Some("Playback volume"));
    audio_volume_row.add_suffix(&audio_preferences_volume);
    audio_group.add(&audio_volume_row);

    let audio_settings_status = adw::ActionRow::new();
    configure_action_row_text(&audio_settings_status);
    audio_settings_status.set_title("Settings status");
    audio_settings_status.set_subtitle(
        "Restart Neyva after changing the backend, device or Native PCM mode. Volume changes apply immediately.",
    );
    audio_group.add(&audio_settings_status);

    let storage_group = adw::PreferencesGroup::new();
    storage_group.set_title("Maintenance");
    storage_group.set_description(Some(
        "Manage temporary cached data or restore Neyva's preferences.",
    ));

    let clear_cache_row = adw::ActionRow::new();
    configure_action_row_text(&clear_cache_row);
    clear_cache_row.set_title("Clear cache");
    clear_cache_row.set_subtitle("Remove downloaded artwork and temporary metadata.");
    let clear_cache_button = gtk::Button::with_label("Clear Cache");
    configure_destructive_settings_button(&clear_cache_button);
    clear_cache_row.add_suffix(&clear_cache_button);
    storage_group.add(&clear_cache_row);

    let reset_settings_row = adw::ActionRow::new();
    configure_action_row_text(&reset_settings_row);
    reset_settings_row.set_title("Restore default settings");
    reset_settings_row.set_subtitle(
        "Restore Neyva's preferences without removing your music library or playlists.",
    );
    let reset_settings_button = gtk::Button::with_label("Restore Defaults");
    configure_destructive_settings_button(&reset_settings_button);
    reset_settings_row.add_suffix(&reset_settings_button);
    storage_group.add(&reset_settings_row);

    let reset_settings_application = application.downgrade();
    let reset_settings_path = config_path.clone();
    let reset_settings_config = Rc::clone(&config_state);
    let reset_settings_window = window.downgrade();
    let reset_button_for_response = reset_settings_button.downgrade();
    let reset_row_for_response = reset_settings_row.downgrade();
    reset_settings_button.connect_clicked(move |_| {
        let dialog = adw::AlertDialog::new(
            Some("Restore default settings?"),
            Some("Restore Neyva's preferences to their defaults? Your music library and playlists will be kept."),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("reset", "Restore Defaults");
        dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let application = reset_settings_application.clone();
        let path = reset_settings_path.clone();
        let config_state = Rc::clone(&reset_settings_config);
        let Some(window) = reset_settings_window.upgrade() else {
            return;
        };
        let window_weak = window.downgrade();
        let reset_button = reset_button_for_response.clone();
        let reset_row = reset_row_for_response.clone();
        dialog.connect_response(None, move |_, response| {
            if response != "reset" {
                return;
            }
            let (Some(reset_button), Some(reset_row)) =
                (reset_button.upgrade(), reset_row.upgrade())
            else {
                return;
            };

            let current = match AppConfig::load_or_create(&path) {
                Ok(config) => config,
                Err(error) => {
                    tracing::warn!(%error, "Could not load settings before resetting them");
                    let error_dialog = adw::AlertDialog::new(
                        Some("Could not reset settings"),
                        Some(&format!("Could not read the current settings: {error:#}")),
                    );
                    error_dialog.add_response("ok", "OK");
                    error_dialog.set_close_response("ok");
                    if let Some(window) = window_weak.upgrade() {
                        error_dialog.present(Some(&window));
                    }
                    return;
                }
            };
            let defaults = current.reset_to_defaults();
            if let Err(error) = defaults.save(&path) {
                tracing::warn!(%error, "Could not restore default settings");
                reset_row.set_subtitle("Could not save the default settings. Check the application log.");
                let error_dialog = adw::AlertDialog::new(
                    Some("Could not reset settings"),
                    Some(&format!("Could not save the default settings: {error:#}")),
                );
                error_dialog.add_response("ok", "OK");
                error_dialog.set_close_response("ok");
                if let Some(window) = window_weak.upgrade() {
                    error_dialog.present(Some(&window));
                }
                return;
            }

            *config_state.borrow_mut() = defaults;
            reset_button.set_sensitive(false);
            tracing::info!("Application settings restored to defaults");
            let Some(application) = application.upgrade() else {
                return;
            };
            if let Err(error) = crate::app::restart(&application) {
                tracing::error!(%error, "Settings were reset, but Neyva could not restart");
                reset_button.set_sensitive(true);
                reset_row.set_subtitle("Defaults saved. Restart Neyva to apply the changes.");
                let error_dialog = adw::AlertDialog::new(
                    Some("Settings reset, restart required"),
                    Some(&format!(
                        "The default settings were saved, but Neyva could not restart automatically: {error:#}. Please restart Neyva manually to apply them."
                    )),
                );
                error_dialog.add_response("ok", "OK");
                error_dialog.set_close_response("ok");
                if let Some(window) = window_weak.upgrade() {
                    error_dialog.present(Some(&window));
                }
            }
        });
        dialog.present(Some(&window));
    });

    let library_group = adw::PreferencesGroup::new();
    library_group.set_title("Music Library");
    library_group.set_description(Some(
        "Scan music folders recursively and keep the library up to date as files change. Add folders from the Files context menu.",
    ));
    let auto_save_metadata_row = adw::SwitchRow::new();
    configure_action_row_text(&auto_save_metadata_row);
    auto_save_metadata_row.set_title("Save online metadata to audio files");
    auto_save_metadata_row.set_subtitle(
        "Save online artwork, lyrics and missing tags to supported audio files. Existing files are modified; synchronized lyrics may replace embedded plain lyrics.",
    );
    auto_save_metadata_row.set_active(config.library.auto_save_online_metadata);

    let library_folders_row = adw::ActionRow::new();
    configure_action_row_text(&library_folders_row);
    library_folders_row.set_title("Music folders");
    library_folders_row.set_subtitle(&music_folder_summary(&config.library.music_folders));
    let manage_music_folders = gtk::Button::with_label("Manage");
    manage_music_folders.add_css_class("flat");
    manage_music_folders.set_valign(gtk::Align::Center);
    library_folders_row.add_suffix(&manage_music_folders);
    library_group.add(&library_folders_row);

    let library_folders_list = gtk::ListBox::new();
    library_folders_list.set_selection_mode(gtk::SelectionMode::None);
    library_folders_list.set_show_separators(true);
    library_folders_list.add_css_class("boxed-list");
    let remove_music_folder_callback: RemoveMusicFolderSlot = Rc::new(RefCell::new(None));
    rebuild_music_folder_rows(
        &library_folders_list,
        &config.library.music_folders,
        &remove_music_folder_callback,
    );

    let library_folders_dialog = adw::Dialog::new();
    library_folders_dialog.set_title("Music Folders");
    library_folders_dialog.set_content_width(560);
    let folder_dialog_content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    folder_dialog_content.set_margin_top(20);
    folder_dialog_content.set_margin_bottom(20);
    folder_dialog_content.set_margin_start(20);
    folder_dialog_content.set_margin_end(20);
    let folder_dialog_description = gtk::Label::new(Some(
        "Folders currently included in your Neyva Music Library.",
    ));
    folder_dialog_description.set_xalign(0.0);
    configure_wrapped_label(&folder_dialog_description);
    folder_dialog_description.add_css_class("dimmed");
    folder_dialog_content.append(&folder_dialog_description);

    let folder_dialog_scroll = gtk::ScrolledWindow::new();
    folder_dialog_scroll.set_hexpand(true);
    folder_dialog_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    folder_dialog_scroll.set_propagate_natural_height(true);
    folder_dialog_scroll.set_min_content_height(120);
    folder_dialog_scroll.set_max_content_height(420);
    folder_dialog_scroll.set_child(Some(&library_folders_list));
    folder_dialog_content.append(&folder_dialog_scroll);

    let folder_dialog_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    folder_dialog_actions.set_halign(gtk::Align::End);
    let close_folder_dialog = gtk::Button::with_label("Close");
    let folder_dialog_for_close = library_folders_dialog.downgrade();
    close_folder_dialog.connect_clicked(move |_| {
        if let Some(dialog) = folder_dialog_for_close.upgrade() {
            dialog.close();
        }
    });
    folder_dialog_actions.append(&close_folder_dialog);
    folder_dialog_content.append(&folder_dialog_actions);
    library_folders_dialog.set_child(Some(&folder_dialog_content));

    let folder_dialog_for_manage = library_folders_dialog.clone();
    let folder_dialog_window = window.clone();
    manage_music_folders.connect_clicked(move |_| {
        folder_dialog_for_manage.present(Some(&folder_dialog_window));
    });

    library_group.add(&auto_save_metadata_row);

    let auto_save_metadata_config = Rc::clone(&config_state);
    let auto_save_metadata_path = config_path.clone();
    let auto_save_metadata_loader = Rc::clone(&artwork_loader);
    auto_save_metadata_row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let mut config = auto_save_metadata_config.borrow_mut();
        let previous = config.library.auto_save_online_metadata;
        if previous == enabled {
            return;
        }
        config.library.auto_save_online_metadata = enabled;
        if let Err(error) = config.save(&auto_save_metadata_path) {
            config.library.auto_save_online_metadata = previous;
            drop(config);
            row.set_active(previous);
            tracing::warn!(%error, "Could not save the online metadata preference");
            return;
        }
        drop(config);
        auto_save_metadata_loader
            .borrow_mut()
            .set_auto_save_metadata(enabled);
    });

    let clear_library_row = adw::ActionRow::new();
    configure_action_row_text(&clear_library_row);
    clear_library_row.set_title("Clear entire library");
    clear_library_row.set_subtitle(
        "Remove indexed tracks and music folders from Neyva. Original audio files stay on disk.",
    );
    let clear_library_button = gtk::Button::with_label("Clear Library");
    configure_destructive_settings_button(&clear_library_button);
    clear_library_row.add_suffix(&clear_library_button);
    library_group.add(&clear_library_row);

    let trailing_silence_config = Rc::clone(&config_state);
    let trailing_silence_path = config_path.clone();
    let trailing_silence_engine = Rc::clone(&audio_engine);
    skip_trailing_silence_row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let mut config = trailing_silence_config.borrow_mut();
        let previous = config.playback.skip_trailing_silence;
        if previous == enabled {
            return;
        }
        config.playback.skip_trailing_silence = enabled;
        if let Err(error) = config.save(&trailing_silence_path) {
            config.playback.skip_trailing_silence = previous;
            drop(config);
            row.set_active(previous);
            tracing::warn!(%error, "Could not save the trailing silence preference");
            return;
        }
        drop(config);
        trailing_silence_engine.set_skip_trailing_silence(enabled);
    });

    let notification_preferences_rows = [now_playing_row.clone(), playback_finished_row.clone()];
    let notification_preferences = notification_preferences_rows.clone();
    notifications_enabled_row.connect_active_notify(move |row| {
        for preference in &notification_preferences {
            preference.set_sensitive(row.is_active());
        }
    });

    let background_preferences = [
        (keep_running_row.clone(), 0_u8),
        (start_in_background_row.clone(), 5_u8),
        (show_tray_icon_row.clone(), 1_u8),
        (notifications_enabled_row.clone(), 2_u8),
        (now_playing_row.clone(), 3_u8),
        (playback_finished_row.clone(), 4_u8),
    ];
    for (row, preference) in background_preferences {
        let config = Rc::clone(&config_state);
        let path = config_path.clone();
        let start_row = start_in_background_row.clone();
        let app = application.downgrade();
        row.connect_active_notify(move |row| {
            let enabled = row.is_active();
            let mut config = config.borrow_mut();
            let previous = match preference {
                0 => config.background.keep_running,
                1 => config.background.show_tray_icon,
                2 => config.background.notifications_enabled,
                3 => config.background.now_playing,
                4 => config.background.playback_finished,
                _ => config.background.start_in_background,
            };
            if previous == enabled {
                return;
            }
            let previous_start = config.background.start_in_background;
            match preference {
                0 => {
                    config.background.keep_running = enabled;
                    if !enabled {
                        config.background.start_in_background = false;
                    }
                }
                1 => config.background.show_tray_icon = enabled,
                2 => config.background.notifications_enabled = enabled,
                3 => config.background.now_playing = enabled,
                4 => config.background.playback_finished = enabled,
                _ => config.background.start_in_background = enabled,
            }
            if let Err(error) = config.save(&path) {
                match preference {
                    0 => config.background.keep_running = previous,
                    1 => config.background.show_tray_icon = previous,
                    2 => config.background.notifications_enabled = previous,
                    3 => config.background.now_playing = previous,
                    4 => config.background.playback_finished = previous,
                    _ => config.background.start_in_background = previous,
                }
                config.background.start_in_background = previous_start;
                drop(config);
                row.set_active(previous);
                if preference == 0 {
                    start_row.set_sensitive(previous);
                }
                tracing::warn!(%error, "Could not save a background or notification preference");
                return;
            }
            drop(config);
            if preference == 0 {
                start_row.set_sensitive(enabled);
                if !enabled {
                    start_row.set_active(false);
                }
                if let Some(app) = app.upgrade() {
                    app.activate_action("set-keep-running", Some(&enabled.to_variant()));
                }
            }
        });
    }

    let global_shortcuts_config = Rc::clone(&config_state);
    let global_shortcuts_path = config_path.clone();
    let global_shortcuts_application = application.downgrade();
    let configure_shortcuts_button_for_sensitivity = configure_shortcuts_button.clone();
    global_shortcuts_enabled_row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let mut config = global_shortcuts_config.borrow_mut();
        let previous = config.global_shortcuts.enabled;
        if previous == enabled {
            return;
        }
        config.global_shortcuts.enabled = enabled;
        if let Err(error) = config.save(&global_shortcuts_path) {
            config.global_shortcuts.enabled = previous;
            drop(config);
            row.set_active(previous);
            tracing::warn!(%error, "Could not save global shortcut preferences");
            return;
        }
        drop(config);
        configure_shortcuts_button_for_sensitivity.set_sensitive(enabled);
        if let Some(application) = global_shortcuts_application.upgrade() {
            application.activate_action(
                if enabled {
                    "enable-global-shortcuts"
                } else {
                    "disable-global-shortcuts"
                },
                None,
            );
        }
    });

    let configure_shortcuts_application = application.downgrade();
    configure_shortcuts_button.connect_clicked(move |_| {
        if let Some(application) = configure_shortcuts_application.upgrade() {
            application.activate_action("configure-global-shortcuts", None);
        }
    });

    let sync_config = Rc::clone(&config_state);
    let sync_config_path = config_file.to_path_buf();
    let sync_keep_running_row = keep_running_row.clone();
    let sync_show_tray_icon_row = show_tray_icon_row.clone();
    let sync_notifications_row = notifications_enabled_row.clone();
    let sync_skip_trailing_silence_row = skip_trailing_silence_row.clone();
    let sync_hide_playback_volume_row = hide_playback_volume_row.clone();
    let sync_trailing_silence_engine = Rc::clone(&audio_engine);
    let sync_now_playing_row = now_playing_row.clone();
    let sync_playback_finished_row = playback_finished_row.clone();
    let sync_start_in_background_row = start_in_background_row.clone();
    let sync_global_shortcuts_row = global_shortcuts_enabled_row.clone();
    let sync_configure_shortcuts_button = configure_shortcuts_button.clone();
    window.connect_map(move |_| {
        if let Ok(latest) = crate::config::AppConfig::load_or_create(&sync_config_path) {
            sync_config.borrow_mut().background = latest.background.clone();
            sync_config.borrow_mut().global_shortcuts = latest.global_shortcuts.clone();
            sync_config.borrow_mut().playback = latest.playback.clone();
            sync_trailing_silence_engine
                .set_skip_trailing_silence(latest.playback.skip_trailing_silence);
            sync_keep_running_row.set_active(latest.background.keep_running);
            sync_start_in_background_row.set_active(latest.background.start_in_background);
            sync_start_in_background_row.set_sensitive(latest.background.keep_running);
            sync_global_shortcuts_row.set_active(latest.global_shortcuts.enabled);
            sync_configure_shortcuts_button.set_sensitive(latest.global_shortcuts.enabled);
            sync_show_tray_icon_row.set_active(latest.background.show_tray_icon);
            sync_notifications_row.set_active(latest.background.notifications_enabled);
            sync_now_playing_row.set_active(latest.background.now_playing);
            sync_playback_finished_row.set_active(latest.background.playback_finished);
            sync_skip_trailing_silence_row.set_active(latest.playback.skip_trailing_silence);
            sync_hide_playback_volume_row.set_active(latest.playback.hide_playback_volume);
            sync_now_playing_row.set_sensitive(latest.background.notifications_enabled);
            sync_playback_finished_row.set_sensitive(latest.background.notifications_enabled);
        }
    });

    let save_window_size: Rc<dyn Fn()> = {
        let window = window.clone();
        let config_state = Rc::clone(&config_state);
        let config_path = config_file.to_path_buf();
        Rc::new(move || {
            if window.is_maximized() || window.is_fullscreen() {
                return;
            }

            let width = window.width();
            let height = window.height();
            if !(WINDOW_MINIMUM_WIDTH..=8192).contains(&width)
                || !(WINDOW_MINIMUM_HEIGHT..=8192).contains(&height)
            {
                return;
            }

            let mut config = match AppConfig::load_or_create(&config_path) {
                Ok(config) => config,
                Err(error) => {
                    tracing::warn!(%error, "Could not load settings before saving the window size");
                    return;
                }
            };
            if !config.window.remember_size
                || (config.window.width == Some(width) && config.window.height == Some(height))
            {
                return;
            }

            config.window.width = Some(width);
            config.window.height = Some(height);
            if let Err(error) = config.save(&config_path) {
                tracing::warn!(%error, "Could not save the window size");
                return;
            }
            config_state.borrow_mut().window = config.window;
        })
    };

    let close_config = Rc::clone(&config_state);
    let close_config_path = config_file.to_path_buf();
    let save_window_size_before_close = Rc::clone(&save_window_size);
    window.connect_close_request(move |window| {
        save_window_size_before_close();
        let keep_running = crate::config::AppConfig::load_or_create(&close_config_path)
            .map(|config| config.background.keep_running)
            .unwrap_or_else(|_| close_config.borrow().background.keep_running);
        if keep_running {
            window.set_visible(false);
            gtk::glib::Propagation::Stop
        } else {
            gtk::glib::Propagation::Proceed
        }
    });

    let save_window_size_on_shutdown = Rc::clone(&save_window_size);
    application.connect_shutdown(move |_| save_window_size_on_shutdown());

    settings_page.add(&library_group);
    settings_page.add(&playback_group);
    settings_page.add(&audio_group);
    settings_page.add(&notifications_group);
    settings_page.add(&shortcuts_group);
    settings_page.add(&background_group);
    settings_page.add(&storage_group);

    let refresh_devices_selector = output_device_selector.clone();
    let refresh_devices_button = refresh_audio_devices_button.clone();
    let refresh_devices_values = Rc::clone(&output_device_values);
    let refresh_devices_sync = Rc::clone(&output_device_sync);
    let refresh_devices_list = Rc::clone(&discovered_audio_devices);
    let refresh_devices_config = Rc::clone(&config_state);
    refresh_audio_devices_button.connect_clicked(move |_| {
        refresh_audio_output_devices_async(
            &refresh_devices_selector,
            &refresh_devices_button,
            &refresh_devices_list,
            &refresh_devices_values,
            &refresh_devices_sync,
            &refresh_devices_config,
        );
    });
    refresh_audio_output_devices_async(
        &output_device_selector,
        &refresh_audio_devices_button,
        &discovered_audio_devices,
        &output_device_values,
        &output_device_sync,
        &config_state,
    );

    let audio_backend_config = Rc::clone(&config_state);
    let audio_backend_path = config_path.clone();
    let audio_backend_application = application.downgrade();
    let audio_backend_window = window.downgrade();
    let audio_backend_baseline = Rc::clone(&audio_restart_baseline);
    let audio_backend_status = audio_settings_status.clone();
    let output_device_for_backend = output_device_selector.clone();
    let output_device_values_for_backend = Rc::clone(&output_device_values);
    let output_device_sync_for_backend = Rc::clone(&output_device_sync);
    let output_devices_for_backend = Rc::clone(&discovered_audio_devices);
    let native_pcm_for_backend = native_pcm_switch.clone();
    let native_pcm_sync = Rc::new(Cell::new(false));
    let native_pcm_sync_for_backend = Rc::clone(&native_pcm_sync);
    audio_backend_selector.connect_selected_notify(move |selector| {
        let backend = if selector.selected() == 1 {
            AudioBackendKind::AlsaDirect
        } else {
            AudioBackendKind::PipeWire
        };
        let previous_backend = audio_backend_config.borrow().audio.backend;
        if backend == previous_backend {
            return;
        }

        let saved = update_audio_preference(
            &audio_backend_config,
            &audio_backend_path,
            &audio_backend_status,
            audio_backend_baseline.as_ref(),
            |audio| {
                audio.backend = backend;
                match backend {
                    AudioBackendKind::PipeWire => {
                        if audio
                            .device
                            .as_deref()
                            .is_some_and(|device| device.starts_with("hw:"))
                        {
                            audio.device = None;
                        } else if let Some(device) = audio.device.as_deref()
                            && !device.starts_with("sink:")
                        {
                            audio.device = Some(format!("sink:{device}"));
                        }
                    }
                    AudioBackendKind::AlsaDirect => {
                        if let Some(device) = audio.device.as_deref()
                            && !device.starts_with("hw:")
                            && !device.starts_with("sink:")
                        {
                            audio.device = Some(format!("sink:{device}"));
                        }
                        if audio.mixer_control.trim().is_empty() {
                            audio.mixer_control = "Master".to_owned();
                        }
                    }
                }
            },
        );

        if !saved {
            selector.set_selected(match previous_backend {
                AudioBackendKind::PipeWire => 0,
                AudioBackendKind::AlsaDirect => 1,
            });
            return;
        }

        let config = audio_backend_config.borrow();
        populate_audio_output_selector(
            &output_device_for_backend,
            &output_devices_for_backend.borrow(),
            config.audio.device.as_deref(),
            &output_device_values_for_backend,
            &output_device_sync_for_backend,
        );
        native_pcm_sync_for_backend.set(true);
        native_pcm_for_backend.set_active(config.audio.native_pcm);
        native_pcm_sync_for_backend.set(false);
        native_pcm_for_backend.set_sensitive(true);
        drop(config);
        prompt_audio_restart_if_needed(
            &audio_backend_application,
            &audio_backend_window,
            &audio_backend_config,
            audio_backend_baseline.as_ref(),
        );
    });

    let native_pcm_config = Rc::clone(&config_state);
    let native_pcm_path = config_path.clone();
    let native_pcm_application = application.downgrade();
    let native_pcm_window = window.downgrade();
    let native_pcm_baseline = Rc::clone(&audio_restart_baseline);
    let native_pcm_status = audio_settings_status.clone();
    let native_pcm_switch_for_sync = native_pcm_switch.clone();
    let native_pcm_preferences_volume = audio_preferences_volume.clone();
    let native_pcm_sync_for_change = Rc::clone(&native_pcm_sync);
    native_pcm_switch.connect_active_notify(move |switch| {
        if native_pcm_sync_for_change.get() {
            return;
        }
        let enabled = switch.is_active();
        let previous = native_pcm_config.borrow().audio.native_pcm;
        if previous == enabled {
            return;
        }
        if !update_audio_preference(
            &native_pcm_config,
            &native_pcm_path,
            &native_pcm_status,
            native_pcm_baseline.as_ref(),
            |audio| audio.native_pcm = enabled,
        ) {
            native_pcm_sync_for_change.set(true);
            native_pcm_switch_for_sync.set_active(previous);
            native_pcm_sync_for_change.set(false);
        } else {
            native_pcm_preferences_volume.set_sensitive(!enabled);
            let saved_volume = native_pcm_config.borrow().audio.volume as f64;
            native_pcm_preferences_volume.set_value(if enabled {
                100.0
            } else {
                saved_volume * 100.0
            });
            prompt_audio_restart_if_needed(
                &native_pcm_application,
                &native_pcm_window,
                &native_pcm_config,
                native_pcm_baseline.as_ref(),
            );
        }
    });

    let output_device_config = Rc::clone(&config_state);
    let output_device_path = config_path.clone();
    let output_device_application = application.downgrade();
    let output_device_window = window.downgrade();
    let output_device_baseline = Rc::clone(&audio_restart_baseline);
    let output_device_status = audio_settings_status.clone();
    let output_device_values_for_change = Rc::clone(&output_device_values);
    let output_device_sync_for_change = Rc::clone(&output_device_sync);
    output_device_selector.connect_selected_notify(move |selector| {
        if output_device_sync_for_change.get() {
            return;
        }
        let selected = selector.selected() as usize;
        let Some(device) = output_device_values_for_change
            .borrow()
            .get(selected)
            .cloned()
        else {
            return;
        };
        let previous = output_device_config.borrow().audio.device.clone();
        if previous == device {
            return;
        }
        if !update_audio_preference(
            &output_device_config,
            &output_device_path,
            &output_device_status,
            output_device_baseline.as_ref(),
            |audio| audio.device = device,
        ) {
            let previous = output_device_config.borrow().audio.device.clone();
            let index = output_device_values_for_change
                .borrow()
                .iter()
                .position(|value| value == &previous)
                .unwrap_or(0);
            output_device_sync_for_change.set(true);
            selector.set_selected(index as u32);
            output_device_sync_for_change.set(false);
        } else {
            prompt_audio_restart_if_needed(
                &output_device_application,
                &output_device_window,
                &output_device_config,
                output_device_baseline.as_ref(),
            );
        }
    });

    let settings_scroll = gtk::ScrolledWindow::new();
    settings_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    settings_scroll.set_child(Some(&settings_page));

    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &now_playing_overlay,
        "now-playing",
        "Now Playing",
        "media-playback-start-symbolic",
    );
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &queue_page,
        "queue",
        "Queue",
        "view-list-symbolic",
    );
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &track_page,
        "tracks",
        "Tracks",
        "audio-x-generic-symbolic",
    );

    let album_navigation_stack = gtk::Stack::new();
    album_navigation_stack.set_vhomogeneous(false);
    album_navigation_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    album_navigation_stack.set_transition_duration(150);
    album_navigation_stack.add_named(&album_page, Some("items"));
    album_navigation_stack.add_named(&album_detail_page, Some("detail"));
    album_navigation_stack.set_visible_child_name("items");
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &album_navigation_stack,
        "albums",
        "Albums",
        "media-optical-symbolic",
    );

    let artist_navigation_stack = gtk::Stack::new();
    artist_navigation_stack.set_vhomogeneous(false);
    artist_navigation_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    artist_navigation_stack.set_transition_duration(150);
    artist_navigation_stack.add_named(&artist_page, Some("items"));
    artist_navigation_stack.add_named(&artist_detail_page, Some("detail"));
    artist_navigation_stack.set_visible_child_name("items");
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &artist_navigation_stack,
        "artists",
        "Artists",
        "system-users-symbolic",
    );

    let genre_navigation_stack = gtk::Stack::new();
    genre_navigation_stack.set_vhomogeneous(false);
    genre_navigation_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    genre_navigation_stack.set_transition_duration(150);
    genre_navigation_stack.add_named(&genre_page, Some("items"));
    genre_navigation_stack.add_named(&genre_detail_page, Some("detail"));
    genre_navigation_stack.set_visible_child_name("items");
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &genre_navigation_stack,
        "genres",
        "Genres",
        "view-grid-symbolic",
    );
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &favorites_page,
        "favorites",
        "Favorites",
        "starred-symbolic",
    );

    let playlist_navigation_stack = gtk::Stack::new();
    playlist_navigation_stack.set_vhomogeneous(false);
    playlist_navigation_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    playlist_navigation_stack.set_transition_duration(150);
    playlist_navigation_stack.add_named(&playlist_clamp, Some("playlists"));
    playlist_navigation_stack.add_named(&playlist_detail_clamp, Some("playlist-detail"));
    playlist_navigation_stack.set_visible_child_name("playlists");
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &playlist_navigation_stack,
        "playlists",
        "Playlists",
        "user-bookmarks-symbolic",
    );
    add_stack_page_with_icon(
        &stack,
        &sidebar_section,
        &files_clamp,
        "files",
        "Files",
        "folder-symbolic",
    );
    stack.set_visible_child_name("now-playing");
    let content_stack = gtk::Stack::new();
    content_stack.set_hexpand(true);
    content_stack.set_vexpand(true);
    content_stack.set_hhomogeneous(false);
    content_stack.set_vhomogeneous(false);
    content_stack.set_transition_type(gtk::StackTransitionType::None);
    content_stack.add_named(&stack, Some("library"));
    content_stack.add_named(&settings_scroll, Some("settings"));
    content_stack.add_named(&search_results_scroll, Some("search"));

    let sidebar_scroll = gtk::ScrolledWindow::new();
    sidebar_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    sidebar_scroll.set_child(Some(&sidebar_navigation));

    let split = adw::OverlaySplitView::new();
    split.set_sidebar(Some(&sidebar_scroll));
    split.set_content(Some(&content_stack));
    split.set_sidebar_width_fraction(MAIN_NAV_SIDEBAR_WIDTH_FRACTION);
    split.set_min_sidebar_width(MAIN_NAV_SIDEBAR_MIN_WIDTH);
    split.set_max_sidebar_width(MAIN_NAV_SIDEBAR_MAX_WIDTH);
    split.set_hexpand(true);
    split.set_vexpand(true);

    let sidebar_scroll_for_split = sidebar_scroll.clone();
    split.connect_collapsed_notify(move |split| {
        if split.is_collapsed() {
            sidebar_scroll_for_split.add_css_class("sidebar-pane");
        } else {
            sidebar_scroll_for_split.remove_css_class("sidebar-pane");
        }
    });

    let content_for_back = content_stack.clone();
    back_button.connect_clicked(move |button| {
        if content_for_back.visible_child_name().as_deref() == Some("settings") {
            content_for_back.set_visible_child_name("library");
            button.set_visible(false);
        }
    });

    let split_for_navigation = split.clone();
    let content_for_navigation = content_stack.clone();
    let stack_for_navigation = stack.clone();
    sidebar_navigation.connect_activated(move |_, index| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let Some(page_name) = LIBRARY_PAGE_NAMES.get(index) else {
            return;
        };
        stack_for_navigation.set_visible_child_name(page_name);
        content_for_navigation.set_visible_child_name("library");
        if split_for_navigation.is_collapsed() {
            split_for_navigation.set_show_sidebar(false);
        }
    });

    let sidebar_for_page = sidebar_navigation.clone();
    let queue_view_for_navigation = queue_view.clone();
    let queue_content_for_navigation = content_stack.downgrade();
    let playback_for_navigation = playback_highlight.clone();
    stack.connect_visible_child_notify(move |stack| {
        let Some(page_name) = stack.visible_child_name() else {
            return;
        };
        let Some(index) = library_page_index(page_name.as_str()) else {
            return;
        };
        sidebar_for_page.set_selected(index as u32);
        if page_name.as_str() == "queue"
            && let Some(content_stack) = queue_content_for_navigation.upgrade()
        {
            scroll_queue_if_active(
                &queue_view_for_navigation,
                stack,
                &content_stack,
                &playback_for_navigation,
            );
        }
    });

    sidebar_navigation.set_selected(0);

    let sidebar_button_for_split = sidebar_button.clone();
    split.connect_show_sidebar_notify(move |split| {
        let visible = split.shows_sidebar();
        if sidebar_button_for_split.is_active() != visible {
            sidebar_button_for_split.set_active(visible);
        }
        sidebar_button_for_split.set_tooltip_text(Some(if visible {
            "Hide sidebar"
        } else {
            "Show sidebar"
        }));
    });

    let split_for_button = split.clone();
    sidebar_button.connect_toggled(move |button| {
        if split_for_button.is_collapsed() {
            split_for_button.set_show_sidebar(button.is_active());
        }
    });

    let back_button_for_settings = back_button.clone();
    let queue_library_stack = stack.downgrade();
    let queue_view_for_content = queue_view.clone();
    let playback_for_content = playback_highlight.clone();
    content_stack.connect_visible_child_notify(move |content| {
        let page = content.visible_child_name();
        back_button_for_settings.set_visible(page.as_deref() == Some("settings"));
        if page.as_deref() == Some("library")
            && let Some(library_stack) = queue_library_stack.upgrade()
        {
            scroll_queue_if_active(
                &queue_view_for_content,
                &library_stack,
                content,
                &playback_for_content,
            );
        }
    });

    let player = gtk::Box::new(gtk::Orientation::Vertical, 8);
    player.set_margin_top(8);
    player.set_margin_bottom(8);
    player.set_margin_start(16);
    player.set_margin_end(16);

    let player_row = gtk::CenterBox::new();
    player_row.set_valign(gtk::Align::Center);
    player_row.set_hexpand(true);

    let track_info = gtk::Box::new(gtk::Orientation::Vertical, 3);
    attach_context_menu_gesture(
        &track_info,
        &Rc::downgrade(&context_menu_slot),
        ContextMenuTarget::CurrentTrack,
    );
    track_info.set_size_request(204, -1);
    track_info.set_hexpand(false);
    let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    title_row.set_hexpand(true);
    let player_title = gtk::Label::new(Some(""));
    player_title.set_xalign(0.0);
    player_title.set_hexpand(true);
    player_title.set_single_line_mode(true);
    player_title.set_max_width_chars(24);
    player_title.add_css_class("heading");
    player_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(&player_title);
    let favorite_placeholder = gtk::Image::from_icon_name("starred-symbolic");
    favorite_placeholder.set_pixel_size(16);
    favorite_placeholder.set_opacity(0.0);
    favorite_placeholder.set_size_request(22, 22);
    favorite_placeholder.set_valign(gtk::Align::Center);
    title_row.append(&player_title);
    title_row.append(&favorite_placeholder);
    let player_artist = gtk::Label::new(Some(""));
    player_artist.set_xalign(0.0);
    player_artist.set_single_line_mode(true);
    player_artist.set_max_width_chars(28);
    player_artist.set_hexpand(true);
    player_artist.set_halign(gtk::Align::Fill);
    player_artist.add_css_class("dimmed");
    player_artist.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(&player_artist);
    track_info.append(&title_row);
    track_info.append(&player_artist);

    let output_info = gtk::Box::new(gtk::Orientation::Vertical, 2);
    output_info.set_size_request(204, -1);
    output_info.set_halign(gtk::Align::End);
    output_info.set_valign(gtk::Align::Center);
    output_info.set_hexpand(false);
    let output_status = gtk::Label::new(Some(""));
    output_status.add_css_class("caption");
    output_status.add_css_class("feedback-pill");
    output_status.add_css_class("playback-status-badge");
    configure_playback_capsule(&output_status);
    set_feedback_badge_class(&output_status, "feedback-pill-neutral");
    let output_status_dialog_content = attach_feedback_dialog(
        &output_status,
        &window,
        "Playback Output",
        "Playback details",
    );

    let audio_format = gtk::Label::new(Some(""));
    audio_format.add_css_class("caption");
    audio_format.add_css_class("dimmed");
    audio_format.add_css_class("feedback-pill");
    audio_format.add_css_class("source-quality-badge");
    configure_playback_capsule(&audio_format);
    set_source_quality_badge_class(&audio_format, None);
    let audio_format_dialog_content =
        attach_feedback_dialog(&audio_format, &window, "Source Analysis", "Source details");

    output_info.append(&output_status);
    output_info.append(&audio_format);

    let (waveform, waveform_display) = create_waveform_seekbar();
    let waveform_generation = Arc::new(AtomicU64::new(0));
    let (waveform_sender, waveform_receiver) =
        std::sync::mpsc::channel::<(u64, PathBuf, Vec<f32>)>();
    let now_playing_generation = Arc::new(AtomicU64::new(0));
    let (now_playing_sender, now_playing_receiver) =
        std::sync::mpsc::channel::<(u64, PathBuf, NowPlayingInfo)>();
    let lyrics_view = Rc::new(RefCell::new(LyricsViewState::default()));

    let shuffle_button = icon_toggle_button("media-playlist-shuffle-symbolic", "Shuffle");
    let previous_button = gtk::Button::from_icon_name("media-skip-backward-symbolic");
    previous_button.add_css_class("flat");
    previous_button.add_css_class("circular");
    previous_button.set_tooltip_text(Some("Previous track"));

    let play_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play_button.add_css_class("suggested-action");
    play_button.add_css_class("playback-primary-control");
    play_button.add_css_class("circular");
    set_play_button_state(&play_button, false);

    let next_button = gtk::Button::from_icon_name("media-skip-forward-symbolic");
    next_button.add_css_class("flat");
    next_button.add_css_class("circular");
    next_button.set_tooltip_text(Some("Next track"));
    let repeat_button = icon_toggle_button("media-playlist-repeat-symbolic", "Repeat off");

    let playback_controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    playback_controls.set_size_request(208, -1);
    playback_controls.set_halign(gtk::Align::Center);
    playback_controls.set_valign(gtk::Align::Center);
    playback_controls.append(&shuffle_button);
    playback_controls.append(&previous_button);
    playback_controls.append(&play_button);
    playback_controls.append(&next_button);
    playback_controls.append(&repeat_button);

    let volume_icon = gtk::Image::from_icon_name(volume_icon_name(if config.audio.native_pcm {
        1.0
    } else {
        config.audio.volume as f64
    }));
    volume_icon.set_pixel_size(16);
    let volume_button = gtk::MenuButton::new();
    volume_button.set_child(Some(&volume_icon));
    volume_button.set_direction(gtk::ArrowType::Up);
    volume_button.add_css_class("flat");
    volume_button.add_css_class("circular");
    volume_button.set_tooltip_text(Some("Playback volume"));
    volume_button.set_visible(!config.playback.hide_playback_volume);

    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
    volume.set_draw_value(false);
    volume.set_hexpand(true);
    volume.set_value(if config.audio.native_pcm {
        1.0
    } else {
        config.audio.volume as f64
    });
    volume.set_sensitive(!config.audio.native_pcm);
    volume.set_size_request(160, -1);
    volume.set_tooltip_text(Some("Playback volume"));

    let native_pcm_player_volume = volume.clone();
    let native_pcm_player_icon = volume_icon.clone();
    let native_pcm_volume_config = Rc::clone(&config_state);
    native_pcm_switch.connect_active_notify(move |switch| {
        let enabled = switch.is_active();
        native_pcm_player_volume.set_sensitive(!enabled);
        let saved_volume = native_pcm_volume_config.borrow().audio.volume as f64;
        let value = if enabled { 1.0 } else { saved_volume };
        native_pcm_player_volume.set_value(value);
        native_pcm_player_icon.set_icon_name(Some(volume_icon_name(value)));
    });

    let volume_popover_content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    volume_popover_content.set_margin_start(12);
    volume_popover_content.set_margin_end(12);
    volume_popover_content.set_margin_top(8);
    volume_popover_content.set_margin_bottom(8);
    volume_popover_content.append(&volume);
    let volume_popover = gtk::Popover::new();
    volume_popover.set_position(gtk::PositionType::Top);
    volume_popover.set_child(Some(&volume_popover_content));
    volume_button.set_popover(Some(&volume_popover));

    let playback_volume_config = Rc::clone(&config_state);
    let playback_volume_path = config_path.clone();
    let playback_volume_button = volume_button.clone();
    hide_playback_volume_row.connect_active_notify(move |row| {
        let enabled = row.is_active();
        let mut config = playback_volume_config.borrow_mut();
        let previous = config.playback.hide_playback_volume;
        if previous == enabled {
            playback_volume_button.set_visible(!enabled);
            return;
        }
        config.playback.hide_playback_volume = enabled;
        if let Err(error) = config.save(&playback_volume_path) {
            config.playback.hide_playback_volume = previous;
            drop(config);
            row.set_active(previous);
            tracing::warn!(%error, "Could not save the playback volume visibility preference");
            return;
        }
        drop(config);
        playback_volume_button.set_visible(!enabled);
    });

    let navigation_condition = adw::BreakpointCondition::parse("max-width: 1060sp")?;
    let navigation_breakpoint = adw::Breakpoint::new(navigation_condition);
    navigation_breakpoint.add_setters(&[(&split, "collapsed", true)]);
    navigation_breakpoint.add_setters(&[(&sidebar_button, "visible", true)]);
    window.add_breakpoint(navigation_breakpoint);

    let compact_condition = adw::BreakpointCondition::parse("max-width: 840sp")?;
    let compact_breakpoint = adw::Breakpoint::new(compact_condition);
    compact_breakpoint.add_setters(&[(&split, "collapsed", true)]);
    compact_breakpoint.add_setters(&[(&sidebar_button, "visible", true)]);
    compact_breakpoint.add_setters(&[(&search_entry, "width-request", 160)]);
    compact_breakpoint.add_setters(&[(&track_info, "width-request", 142)]);
    compact_breakpoint.add_setters(&[(&output_info, "width-request", 142)]);
    compact_breakpoint.add_setters(&[(
        &now_playing_hero,
        "orientation",
        gtk::Orientation::Vertical,
    )]);
    compact_breakpoint.add_setters(&[(
        &now_playing_hero,
        "spacing",
        now_playing_hero_spacing(true),
    )]);
    compact_breakpoint.add_setters(&[(
        &now_playing_sections,
        "spacing",
        now_playing_content_spacing(true),
    )]);
    compact_breakpoint.add_setters(&[(&now_playing_page, "spacing", 12)]);
    compact_breakpoint.add_setters(&[(&now_playing_artwork_frame, "width-request", 200)]);
    compact_breakpoint.add_setters(&[(&now_playing_artwork_frame, "height-request", 200)]);
    compact_breakpoint.add_setters(&[(&now_playing_artwork_frame, "halign", gtk::Align::Center)]);
    compact_breakpoint.add_setters(&[(&lyrics_scroll, "height-request", 120)]);
    window.add_breakpoint(compact_breakpoint);

    configure_collection_grid_resize_updates(
        &window,
        &split,
        &stack,
        &content_stack,
        collection_grid_views,
    );

    player_row.set_start_widget(Some(&track_info));
    player_row.set_center_widget(Some(&playback_controls));
    player_row.set_end_widget(Some(&output_info));

    let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let elapsed_label = gtk::Label::new(Some("00:00:00:00"));
    elapsed_label.set_width_chars(11);
    elapsed_label.set_max_width_chars(11);
    elapsed_label.set_single_line_mode(true);
    elapsed_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(&elapsed_label);
    elapsed_label.set_xalign(0.5);
    elapsed_label.add_css_class("monospace");
    elapsed_label.add_css_class("dimmed");
    waveform.set_hexpand(true);
    let duration_label = gtk::Label::new(Some(""));
    duration_label.set_width_chars(11);
    duration_label.set_max_width_chars(11);
    duration_label.set_single_line_mode(true);
    duration_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    configure_label_overflow_tooltip(&duration_label);
    duration_label.set_xalign(0.5);
    duration_label.add_css_class("monospace");
    duration_label.add_css_class("dimmed");
    seek_row.append(&elapsed_label);
    seek_row.append(&waveform);
    seek_row.append(&duration_label);
    seek_row.append(&volume_button);

    player.append(&player_row);
    player.append(&seek_row);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&split);

    toolbar_view.set_bottom_bar_style(adw::ToolbarStyle::Raised);
    toolbar_view.add_bottom_bar(&player);

    let toast_overlay = adw::ToastOverlay::new();
    let toast_manager = ToastManager::new(&toast_overlay);

    let tracks_query: TrackListQuery = {
        let worker = Rc::clone(&database_worker);
        Rc::new(move || {
            worker.submit(|database| {
                load_all_track_pages(|limit, cursor| database.search_tracks_page("", limit, cursor))
            })
        })
    };
    connect_collection_playback_actions(
        &tracks_play_all,
        &tracks_shuffle,
        tracks_query,
        Rc::clone(&audio_engine),
        toast_manager.clone(),
        "your library",
    );

    let favorites_query = collection_track_query(
        Rc::clone(&database_worker),
        Rc::clone(&favorites_id),
        |database, playlist_id, limit, cursor| {
            database.playlist_tracks_keyset_page(playlist_id, limit, cursor)
        },
    );
    connect_collection_playback_actions(
        &favorites_play_all,
        &favorites_shuffle,
        Rc::clone(&favorites_query),
        Rc::clone(&audio_engine),
        toast_manager.clone(),
        "Favorites",
    );

    let album_tracks_query = collection_track_query(
        Rc::clone(&database_worker),
        Rc::clone(&album_detail_id),
        |database, album_id, limit, cursor| database.tracks_by_album_page(album_id, limit, cursor),
    );
    connect_filtered_track_playback(
        &album_detail_view,
        Rc::clone(&album_detail_state),
        Rc::clone(&audio_engine),
        Rc::clone(&album_tracks_query),
    );
    connect_collection_playback_actions(
        &album_detail_play_all,
        &album_detail_shuffle,
        album_tracks_query,
        Rc::clone(&audio_engine),
        toast_manager.clone(),
        "this album",
    );

    let artist_tracks_query = collection_track_query(
        Rc::clone(&database_worker),
        Rc::clone(&artist_detail_id),
        |database, artist_id, limit, cursor| {
            database.tracks_by_artist_page(artist_id, limit, cursor)
        },
    );
    connect_filtered_track_playback(
        &artist_detail_view,
        Rc::clone(&artist_detail_state),
        Rc::clone(&audio_engine),
        Rc::clone(&artist_tracks_query),
    );
    connect_collection_playback_actions(
        &artist_detail_play_all,
        &artist_detail_shuffle,
        artist_tracks_query,
        Rc::clone(&audio_engine),
        toast_manager.clone(),
        "this artist",
    );

    let genre_tracks_query = collection_track_query(
        Rc::clone(&database_worker),
        Rc::clone(&genre_detail_id),
        |database, genre_id, limit, cursor| database.tracks_by_genre_page(genre_id, limit, cursor),
    );
    connect_filtered_track_playback(
        &genre_detail_view,
        Rc::clone(&genre_detail_state),
        Rc::clone(&audio_engine),
        Rc::clone(&genre_tracks_query),
    );
    connect_collection_playback_actions(
        &genre_detail_play_all,
        &genre_detail_shuffle,
        genre_tracks_query,
        Rc::clone(&audio_engine),
        toast_manager.clone(),
        "this genre",
    );

    toast_overlay.set_child(Some(&content));
    toolbar_view.set_content(Some(&toast_overlay));
    window.set_content(Some(&toolbar_view));

    attach_track_selection_clear(&toolbar_view, &track_selections);
    attach_track_selection_clear(&header_bar, &track_selections);
    attach_track_selection_clear(&split, &track_selections);
    attach_track_selection_clear(&sidebar_navigation, &track_selections);
    attach_track_selection_clear(&stack, &track_selections);
    attach_track_selection_clear(&content_stack, &track_selections);
    attach_track_selection_clear(&content, &track_selections);
    attach_track_selection_clear(&player, &track_selections);
    attach_track_selection_clear(&seek_row, &track_selections);

    let background_context_slot = Rc::downgrade(&context_menu_slot);
    let background_keyboard_slot = background_context_slot.clone();
    attach_context_menu_keyboard_bubble(&stack, &background_keyboard_slot, || {
        Some(ContextMenuTarget::Background)
    });
    let background_gesture = gtk::GestureClick::new();
    background_gesture.set_button(3);
    background_gesture.set_propagation_phase(gtk::PropagationPhase::Bubble);
    background_gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(anchor) = gesture.widget() else {
            return;
        };
        if let Some(handler) = background_context_slot
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            handler(ContextMenuTarget::Background, anchor, x, y);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    stack.add_controller(background_gesture);

    let mode_update_guard = Rc::new(Cell::new(false));
    let pending_shuffle = Rc::new(Cell::new(None::<(bool, Instant)>));
    let pending_repeat = Rc::new(Cell::new(None::<(RepeatMode, Instant)>));
    let repeat_mode_state = Rc::new(Cell::new(RepeatMode::Off));
    if let Ok(snapshot) = audio_engine.snapshot() {
        shuffle_button.set_active(snapshot.shuffle);
        repeat_mode_state.set(snapshot.repeat_mode);
    }
    set_repeat_button_mode(&repeat_button, repeat_mode_state.get());

    let shuffle_engine = Rc::clone(&audio_engine);
    let shuffle_guard = Rc::clone(&mode_update_guard);
    let shuffle_pending = Rc::clone(&pending_shuffle);
    shuffle_button.connect_toggled(move |button| {
        if shuffle_guard.get() {
            return;
        }
        let enabled = button.is_active();
        match shuffle_engine.set_shuffle(enabled) {
            Ok(()) => shuffle_pending.set(Some((enabled, Instant::now()))),
            Err(error) => tracing::warn!(%error, "Could not change shuffle mode"),
        }
    });

    let repeat_engine = Rc::clone(&audio_engine);
    let repeat_pending = Rc::clone(&pending_repeat);
    let repeat_mode_for_click = Rc::clone(&repeat_mode_state);
    repeat_button.connect_clicked(move |button| {
        let previous_mode = repeat_mode_for_click.get();
        let next_mode = previous_mode.next();
        repeat_mode_for_click.set(next_mode);
        set_repeat_button_mode(button, next_mode);
        match repeat_engine.set_repeat_mode(next_mode) {
            Ok(()) => repeat_pending.set(Some((next_mode, Instant::now()))),
            Err(error) => {
                repeat_mode_for_click.set(previous_mode);
                set_repeat_button_mode(button, previous_mode);
                tracing::warn!(%error, "Could not change repeat mode");
            }
        }
    });

    let waveform_for_accent = waveform.downgrade();
    let visualizer_for_accent = visualizer_area.downgrade();
    let style_manager = adw::StyleManager::default();
    if style_manager.find_property("accent-color-rgba").is_some() {
        style_manager.connect_notify_local(Some("accent-color-rgba"), move |_, _| {
            if let Some(waveform) = waveform_for_accent.upgrade() {
                waveform.queue_draw();
            }
            if let Some(visualizer) = visualizer_for_accent.upgrade() {
                visualizer.queue_draw();
            }
        });
    }

    let play_action = gtk::gio::SimpleAction::new("play-pause", None);
    let play_button_for_action = play_button.clone();
    play_action.connect_activate(move |_, _| play_button_for_action.emit_clicked());
    window.add_action(&play_action);

    let search_focus_controller = gtk::GestureClick::new();
    search_focus_controller.set_button(1);
    search_focus_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let window_for_search_focus = window.downgrade();
    let search_widget_for_click_away = search_entry.clone().upcast::<gtk::Widget>();
    search_focus_controller.connect_pressed(move |_, _, x, y| {
        let Some(window) = window_for_search_focus.upgrade() else {
            return;
        };

        let clicked_inside_search =
            window
                .pick(x, y, gtk::PickFlags::DEFAULT)
                .is_some_and(|widget| {
                    widget == search_widget_for_click_away
                        || widget.is_ancestor(&search_widget_for_click_away)
                });
        if clicked_inside_search {
            return;
        }

        let search_has_focus = gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|widget| {
            widget == search_widget_for_click_away
                || widget.is_ancestor(&search_widget_for_click_away)
        });
        if search_has_focus {
            gtk::prelude::GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
        }
    });
    window.add_controller(search_focus_controller);

    let playback_key_controller = gtk::EventControllerKey::new();
    playback_key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let window_for_playback_key = window.downgrade();
    let search_entry_for_playback_key = search_entry.clone();
    let play_button_for_playback_key = play_button.clone();
    playback_key_controller.connect_key_pressed(move |_, key, _, _| {
        if key != gtk::gdk::Key::space {
            return gtk::glib::Propagation::Proceed;
        }

        let Some(window) = window_for_playback_key.upgrade() else {
            return gtk::glib::Propagation::Proceed;
        };
        let focused_is_text_input =
            gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|widget| {
                widget.is::<gtk::Editable>()
                    || widget.is::<gtk::TextView>()
                    || widget.is_ancestor(&search_entry_for_playback_key)
            });
        if !playback_space_shortcut_allowed(focused_is_text_input) {
            return gtk::glib::Propagation::Proceed;
        }

        play_button_for_playback_key.emit_clicked();
        gtk::glib::Propagation::Stop
    });
    window.add_controller(playback_key_controller);

    let preferences_action = gtk::gio::SimpleAction::new("preferences", None);
    let preferences_content = content_stack.clone();
    let preferences_split = split.clone();
    preferences_action.connect_activate(move |_, _| {
        preferences_content.set_visible_child_name("settings");
        if preferences_split.is_collapsed() {
            preferences_split.set_show_sidebar(false);
        }
    });
    window.add_action(&preferences_action);

    let search_action = gtk::gio::SimpleAction::new("focus-search", None);
    let search_entry_for_action = search_entry.clone();
    search_action.connect_activate(move |_, _| {
        search_entry_for_action.grab_focus();
    });
    window.add_action(&search_action);
    application.set_accels_for_action("win.focus-search", &["<Ctrl>f"]);

    let about_action = gtk::gio::SimpleAction::new("about", None);
    let window_for_about = window.downgrade();
    about_action.connect_activate(move |_, _| {
        let Some(window) = window_for_about.upgrade() else {
            return;
        };
        let about = adw::AboutDialog::new();
        about.set_application_name("Neyva");
        about.set_application_icon("io.github.rekt0ro.Neyva");
        about.set_version(env!("CARGO_PKG_VERSION"));
        about.set_website("https://github.com/rekt0ro/Neyva");
        if !set_about_github_link_title(about.upcast_ref()) {
            tracing::warn!("Could not label the About dialog website row as GitHub");
        }
        about.set_issue_url("https://github.com/rekt0ro/Neyva/issues");
        about.set_license_type(gtk::License::Gpl30Only);
        about.present(Some(&window));
    });
    window.add_action(&about_action);

    let track_state = Rc::new(RefCell::new(TrackPageState::default()));
    if let Err(error) = refresh_tracks(&database_worker, &track_model, &track_state, "", false) {
        tracing::warn!(%error, "Could not schedule the initial music library query");
        toast_manager.add_toast(adw::Toast::new("Couldn't load Library"));
    }
    album_pager.refresh();
    artist_pager.refresh();
    genre_pager.refresh();
    if let Err(error) = refresh_playlists(&database_worker, &playlist_model) {
        tracing::warn!(%error, "Could not schedule the playlist query");
    }

    let favorites_worker_for_init = Rc::clone(&database_worker);
    let favorites_id_for_init = Rc::clone(&favorites_id);
    let favorites_pager_for_init = favorites_pager.clone();
    let favorites_receiver = favorites_worker_for_init
        .submit(|database| database.get_or_create_playlist(FAVORITES_PLAYLIST))?;
    receive_result(favorites_receiver, move |result| match result {
        Ok(playlist_id) => {
            favorites_id_for_init.set(Some(playlist_id));
            favorites_pager_for_init.refresh();
        }
        Err(error) => tracing::warn!(%error, "Could not initialize favorites"),
    });

    let search_suppressed = Rc::new(Cell::new(false));
    let navigation_controller = AppNavigationController::new(
        content_stack.clone(),
        stack.clone(),
        split.clone(),
        search_entry.clone(),
        Rc::clone(&search_suppressed),
        [
            NavigationCollection {
                kind: NavigationCollectionKind::Album,
                stack: album_navigation_stack.clone(),
                id: Rc::clone(&album_detail_id),
                collection_model: album_model.clone(),
                detail_pager: Some(album_detail_pager.clone()),
                playlist_pager: None,
                title: album_detail_title.clone(),
                subtitle: album_detail_subtitle.clone(),
                items_name: "items",
                detail_name: "detail",
            },
            NavigationCollection {
                kind: NavigationCollectionKind::Artist,
                stack: artist_navigation_stack.clone(),
                id: Rc::clone(&artist_detail_id),
                collection_model: artist_model.clone(),
                detail_pager: Some(artist_detail_pager.clone()),
                playlist_pager: None,
                title: artist_detail_title.clone(),
                subtitle: artist_detail_subtitle.clone(),
                items_name: "items",
                detail_name: "detail",
            },
            NavigationCollection {
                kind: NavigationCollectionKind::Genre,
                stack: genre_navigation_stack.clone(),
                id: Rc::clone(&genre_detail_id),
                collection_model: genre_model.clone(),
                detail_pager: Some(genre_detail_pager.clone()),
                playlist_pager: None,
                title: genre_detail_title.clone(),
                subtitle: genre_detail_subtitle.clone(),
                items_name: "items",
                detail_name: "detail",
            },
            NavigationCollection {
                kind: NavigationCollectionKind::Playlist,
                stack: playlist_navigation_stack.clone(),
                id: Rc::clone(&playlist_detail_id),
                collection_model: playlist_model.clone(),
                detail_pager: None,
                playlist_pager: Some(playlist_detail_pager.clone()),
                title: playlist_detail_title.clone(),
                subtitle: playlist_detail_subtitle.clone(),
                items_name: "playlists",
                detail_name: "playlist-detail",
            },
        ],
    );
    navigation_controller.watch();
    attach_app_mouse_navigation(&window, Rc::clone(&navigation_controller));

    let search_generation = Rc::new(Cell::new(0_u64));
    let search_debounce = Rc::new(RefCell::new(None::<gtk::glib::SourceId>));
    let search_worker = Rc::clone(&database_worker);
    let search_model = track_model.clone();
    let search_state = Rc::clone(&track_state);
    let search_stack = stack.clone();
    let search_guard = Rc::clone(&search_suppressed);
    let search_content_stack = content_stack.clone();
    let search_tracks_rows_for_query = search_tracks_rows.clone();
    let search_artists_rows_for_query = search_artists_rows.clone();
    let search_albums_rows_for_query = search_albums_rows.clone();
    let search_genres_rows_for_query = search_genres_rows.clone();
    let search_playlists_rows_for_query = search_playlists_rows.clone();
    let search_tracks_see_all_for_query = search_tracks_see_all.clone();
    let search_artists_see_all_for_query = search_artists_see_all.clone();
    let search_albums_see_all_for_query = search_albums_see_all.clone();
    let search_genres_see_all_for_query = search_genres_see_all.clone();
    let search_playlists_see_all_for_query = search_playlists_see_all.clone();
    let search_tracks_remaining_for_query = Rc::clone(&search_tracks_remaining_results);
    let search_artists_remaining_for_query = Rc::clone(&search_artists_remaining_results);
    let search_albums_remaining_for_query = Rc::clone(&search_albums_remaining_results);
    let search_genres_remaining_for_query = Rc::clone(&search_genres_remaining_results);
    let search_playlists_remaining_for_query = Rc::clone(&search_playlists_remaining_results);
    let search_tracks_section_for_query = search_tracks_section.clone();
    let search_artists_section_for_query = search_artists_section.clone();
    let search_albums_section_for_query = search_albums_section.clone();
    let search_genres_section_for_query = search_genres_section.clone();
    let search_playlists_section_for_query = search_playlists_section.clone();
    let search_status_for_query = search_results_status.clone();
    let search_database_worker = Rc::clone(&database_worker);
    let search_audio_engine = Rc::clone(&audio_engine);
    let search_main_stack = stack.clone();
    let search_root_stack = content_stack.clone();

    let search_artist_detail_pager = artist_detail_pager.clone();
    let search_artist_detail_title = artist_detail_title.clone();
    let search_artist_detail_subtitle = artist_detail_subtitle.clone();
    let search_artist_navigation_stack = artist_navigation_stack.clone();

    let search_album_detail_pager = album_detail_pager.clone();
    let search_album_detail_title = album_detail_title.clone();
    let search_album_detail_subtitle = album_detail_subtitle.clone();
    let search_album_navigation_stack = album_navigation_stack.clone();

    let search_genre_detail_pager = genre_detail_pager.clone();
    let search_genre_detail_title = genre_detail_title.clone();
    let search_genre_detail_subtitle = genre_detail_subtitle.clone();
    let search_genre_navigation_stack = genre_navigation_stack.clone();

    let search_playlist_detail_pager = playlist_detail_pager.clone();
    let search_playlist_detail_id = Rc::clone(&playlist_detail_id);
    let search_playlist_detail_title = playlist_detail_title.clone();
    let search_playlist_detail_subtitle = playlist_detail_subtitle.clone();
    let search_playlist_navigation_stack = playlist_navigation_stack.clone();

    let search_generation_for_query = Rc::clone(&search_generation);
    let search_debounce_for_query = Rc::clone(&search_debounce);
    let search_guard_for_query = Rc::clone(&search_suppressed);
    let search_entry_for_query = search_entry.clone();

    search_entry.connect_search_changed(move |entry| {
        if search_guard.replace(false) && entry.text().is_empty() {
            return;
        }

        let generation = search_generation_for_query.get().wrapping_add(1);
        search_generation_for_query.set(generation);
        if let Some(source) = search_debounce_for_query.borrow_mut().take() {
            source.remove();
        }

        let raw_query = entry.text().to_string();
        if raw_query.trim().is_empty() {
            search_content_stack.set_visible_child_name("library");
            search_stack.set_visible_child_name("tracks");
            if let Err(error) =
                refresh_tracks(&search_worker, &search_model, &search_state, "", false)
            {
                tracing::warn!(%error, "Could not schedule the all-tracks query");
            }
            return;
        }

        search_content_stack.set_visible_child_name("search");
        for list in [
            &search_tracks_rows_for_query,
            &search_artists_rows_for_query,
            &search_albums_rows_for_query,
            &search_genres_rows_for_query,
            &search_playlists_rows_for_query,
        ] {
            clear_list_box(list);
        }
        for remaining in [
            &search_tracks_remaining_for_query,
            &search_artists_remaining_for_query,
            &search_albums_remaining_for_query,
            &search_genres_remaining_for_query,
            &search_playlists_remaining_for_query,
        ] {
            remaining.borrow_mut().clear();
        }
        for see_all in [
            &search_tracks_see_all_for_query,
            &search_artists_see_all_for_query,
            &search_albums_see_all_for_query,
            &search_genres_see_all_for_query,
            &search_playlists_see_all_for_query,
        ] {
            see_all.set_visible(false);
        }
        search_tracks_section_for_query.set_visible(false);
        search_artists_section_for_query.set_visible(false);
        search_albums_section_for_query.set_visible(false);
        search_genres_section_for_query.set_visible(false);
        search_playlists_section_for_query.set_visible(false);

        let query = effective_track_search_query(&raw_query).to_owned();
        if query.is_empty() {
            search_status_for_query.set_text("Type at least three characters to search.");
            return;
        }

        search_status_for_query.set_text("Searching your library…");
        let worker = Rc::clone(&search_database_worker);
        let result_generation = Rc::clone(&search_generation_for_query);
        let status = search_status_for_query.clone();
        let tracks_rows = search_tracks_rows_for_query.clone();
        let artists_rows = search_artists_rows_for_query.clone();
        let albums_rows = search_albums_rows_for_query.clone();
        let genres_rows = search_genres_rows_for_query.clone();
        let playlists_rows = search_playlists_rows_for_query.clone();
        let tracks_see_all = search_tracks_see_all_for_query.clone();
        let artists_see_all = search_artists_see_all_for_query.clone();
        let albums_see_all = search_albums_see_all_for_query.clone();
        let genres_see_all = search_genres_see_all_for_query.clone();
        let playlists_see_all = search_playlists_see_all_for_query.clone();
        let tracks_remaining = Rc::clone(&search_tracks_remaining_for_query);
        let artists_remaining = Rc::clone(&search_artists_remaining_for_query);
        let albums_remaining = Rc::clone(&search_albums_remaining_for_query);
        let genres_remaining = Rc::clone(&search_genres_remaining_for_query);
        let playlists_remaining = Rc::clone(&search_playlists_remaining_for_query);
        let tracks_section = search_tracks_section_for_query.clone();
        let artists_section = search_artists_section_for_query.clone();
        let albums_section = search_albums_section_for_query.clone();
        let genres_section = search_genres_section_for_query.clone();
        let playlists_section = search_playlists_section_for_query.clone();

        let search_audio_engine_for_timer = Rc::clone(&search_audio_engine);
        let search_database_worker_for_timer = Rc::clone(&search_database_worker);
        let search_artist_detail_pager_for_timer = search_artist_detail_pager.clone();
        let search_artist_detail_title_for_timer = search_artist_detail_title.clone();
        let search_artist_detail_subtitle_for_timer = search_artist_detail_subtitle.clone();
        let search_artist_navigation_stack_for_timer = search_artist_navigation_stack.clone();
        let search_album_detail_pager_for_timer = search_album_detail_pager.clone();
        let search_album_detail_title_for_timer = search_album_detail_title.clone();
        let search_album_detail_subtitle_for_timer = search_album_detail_subtitle.clone();
        let search_album_navigation_stack_for_timer = search_album_navigation_stack.clone();
        let search_genre_detail_pager_for_timer = search_genre_detail_pager.clone();
        let search_genre_detail_title_for_timer = search_genre_detail_title.clone();
        let search_genre_detail_subtitle_for_timer = search_genre_detail_subtitle.clone();
        let search_genre_navigation_stack_for_timer = search_genre_navigation_stack.clone();
        let search_playlist_detail_pager_for_timer = search_playlist_detail_pager.clone();
        let search_playlist_detail_id_for_timer = Rc::clone(&search_playlist_detail_id);
        let search_playlist_detail_title_for_timer = search_playlist_detail_title.clone();
        let search_playlist_detail_subtitle_for_timer = search_playlist_detail_subtitle.clone();
        let search_playlist_navigation_stack_for_timer = search_playlist_navigation_stack.clone();
        let search_main_stack_for_timer = search_main_stack.clone();
        let search_root_stack_for_timer = search_root_stack.clone();
        let search_entry_for_query_for_timer = search_entry_for_query.clone();
        let search_guard_for_query_for_timer = Rc::clone(&search_guard_for_query);
        let search_generation_for_query_for_timer = Rc::clone(&search_generation_for_query);
        let search_debounce_for_query_for_timer = Rc::clone(&search_debounce_for_query);
        let debounce_slot_for_timer = Rc::clone(&search_debounce_for_query);
        let source = gtk::glib::timeout_add_local_once(Duration::from_millis(220), move || {
            debounce_slot_for_timer.borrow_mut().take();
            let playback_query = query.clone();
            let receiver = match worker.submit(move |database| database.search_library(&query, 10))
            {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(%error, "Could not schedule unified library search");
                    if result_generation.get() == generation {
                        status.set_text("Search is busy. Try again shortly.");
                    }
                    return;
                }
            };
            receive_result(receiver, move |result| {
                if result_generation.get() != generation {
                    return;
                }
                match result {
                    Ok(results) => {
                        clear_list_box(&tracks_rows);
                        clear_list_box(&artists_rows);
                        clear_list_box(&albums_rows);
                        clear_list_box(&genres_rows);
                        clear_list_box(&playlists_rows);

                        for (index, track) in results.tracks.into_iter().enumerate() {
                            let title = track.title.clone();
                            let artist = track.artist.as_deref().unwrap_or("Unknown artist");
                            let album = track.album.as_deref().unwrap_or("Unknown album");
                            let button =
                                search_result_button(&title, &format!("{artist} · {album}"));
                            let selected_path = track.file_path.clone();
                            let playback_worker = Rc::clone(&search_audio_engine_for_timer);
                            let query_worker = Rc::clone(&search_database_worker_for_timer);
                            let selected_query = playback_query.clone();
                            button.connect_clicked(move |_| {
                                let selected_query = selected_query.clone();
                                let selected_path = selected_path.clone();
                                let receiver = match query_worker.submit(move |database| {
                                    database.search_tracks(&selected_query, QUEUE_LIMIT, 0)
                                }) {
                                    Ok(receiver) => receiver,
                                    Err(error) => {
                                        tracing::warn!(%error, "Could not prepare search playback");
                                        return;
                                    }
                                };
                                let engine = Rc::clone(&playback_worker);
                                receive_result(receiver, move |result| match result {
                                    Ok(tracks) => start_track_queue(&engine, selected_path, tracks),
                                    Err(error) => {
                                        tracing::warn!(
                                            %error,
                                            "Could not load search results for playback"
                                        )
                                    }
                                });
                            });
                            append_search_result(
                                &tracks_rows,
                                &tracks_see_all,
                                &tracks_remaining,
                                index,
                                &button,
                            );
                        }

                        for (index, artist) in results.artists.into_iter().enumerate() {
                            let button = search_result_button(
                                &artist.name,
                                &format_track_count(artist.track_count),
                            );
                            let pager = search_artist_detail_pager_for_timer.clone();
                            let title = search_artist_detail_title_for_timer.clone();
                            let subtitle = search_artist_detail_subtitle_for_timer.clone();
                            let navigation = search_artist_navigation_stack_for_timer.clone();
                            let main_stack = search_main_stack_for_timer.clone();
                            let root_stack = search_root_stack_for_timer.clone();
                            let entry = search_entry_for_query_for_timer.clone();
                            let guard = Rc::clone(&search_guard_for_query_for_timer);
                            let generation = Rc::clone(&search_generation_for_query_for_timer);
                            let debounce = Rc::clone(&search_debounce_for_query_for_timer);
                            let id = artist.id;
                            let name = artist.name.clone();
                            let count = artist.track_count;
                            button.connect_clicked(move |_| {
                                pager.entity_id.set(Some(id));
                                title.set_text(&name);
                                set_track_count_subtitle(&subtitle, count);
                                if let Err(error) = pager.refresh() {
                                    tracing::warn!(
                                        %error,
                                        id,
                                        "Could not schedule artist search result"
                                    );
                                    return;
                                }
                                clear_search_after_selection(
                                    &entry,
                                    &guard,
                                    &generation,
                                    &debounce,
                                );
                                root_stack.set_visible_child_name("library");
                                main_stack.set_visible_child_name("artists");
                                navigation.set_visible_child_name("detail");
                            });
                            append_search_result(
                                &artists_rows,
                                &artists_see_all,
                                &artists_remaining,
                                index,
                                &button,
                            );
                        }

                        for (index, album) in results.albums.into_iter().enumerate() {
                            let button = search_result_button(
                                &album.name,
                                &format!(
                                    "{} · {}",
                                    album.artist,
                                    format_track_count(album.track_count)
                                ),
                            );
                            let pager = search_album_detail_pager_for_timer.clone();
                            let title = search_album_detail_title_for_timer.clone();
                            let subtitle = search_album_detail_subtitle_for_timer.clone();
                            let navigation = search_album_navigation_stack_for_timer.clone();
                            let main_stack = search_main_stack_for_timer.clone();
                            let root_stack = search_root_stack_for_timer.clone();
                            let entry = search_entry_for_query_for_timer.clone();
                            let guard = Rc::clone(&search_guard_for_query_for_timer);
                            let generation = Rc::clone(&search_generation_for_query_for_timer);
                            let debounce = Rc::clone(&search_debounce_for_query_for_timer);
                            let id = album.id;
                            let name = album.name.clone();
                            let artist = album.artist.clone();
                            let track_count = album.track_count;
                            button.connect_clicked(move |_| {
                                pager.entity_id.set(Some(id));
                                title.set_text(&name);
                                set_optional_subtitle(
                                    &subtitle,
                                    &format_album_detail_subtitle(&artist, track_count),
                                );
                                if let Err(error) = pager.refresh() {
                                    tracing::warn!(
                                        %error,
                                        id,
                                        "Could not schedule album search result"
                                    );
                                    return;
                                }
                                clear_search_after_selection(
                                    &entry,
                                    &guard,
                                    &generation,
                                    &debounce,
                                );
                                root_stack.set_visible_child_name("library");
                                main_stack.set_visible_child_name("albums");
                                navigation.set_visible_child_name("detail");
                            });
                            append_search_result(
                                &albums_rows,
                                &albums_see_all,
                                &albums_remaining,
                                index,
                                &button,
                            );
                        }

                        for (index, genre) in results.genres.into_iter().enumerate() {
                            let button = search_result_button(
                                &genre.name,
                                &format_track_count(genre.track_count),
                            );
                            let pager = search_genre_detail_pager_for_timer.clone();
                            let title = search_genre_detail_title_for_timer.clone();
                            let subtitle = search_genre_detail_subtitle_for_timer.clone();
                            let navigation = search_genre_navigation_stack_for_timer.clone();
                            let main_stack = search_main_stack_for_timer.clone();
                            let root_stack = search_root_stack_for_timer.clone();
                            let entry = search_entry_for_query_for_timer.clone();
                            let guard = Rc::clone(&search_guard_for_query_for_timer);
                            let generation = Rc::clone(&search_generation_for_query_for_timer);
                            let debounce = Rc::clone(&search_debounce_for_query_for_timer);
                            let id = genre.id;
                            let name = genre.name.clone();
                            let count = genre.track_count;
                            button.connect_clicked(move |_| {
                                pager.entity_id.set(Some(id));
                                title.set_text(&name);
                                set_track_count_subtitle(&subtitle, count);
                                if let Err(error) = pager.refresh() {
                                    tracing::warn!(
                                        %error,
                                        id,
                                        "Could not schedule genre search result"
                                    );
                                    return;
                                }
                                clear_search_after_selection(
                                    &entry,
                                    &guard,
                                    &generation,
                                    &debounce,
                                );
                                root_stack.set_visible_child_name("library");
                                main_stack.set_visible_child_name("genres");
                                navigation.set_visible_child_name("detail");
                            });
                            append_search_result(
                                &genres_rows,
                                &genres_see_all,
                                &genres_remaining,
                                index,
                                &button,
                            );
                        }

                        for (index, playlist) in results.playlists.into_iter().enumerate() {
                            let button = search_result_button(
                                &playlist.name,
                                &format_track_count(playlist.track_count),
                            );
                            let pager = search_playlist_detail_pager_for_timer.clone();
                            let entity_id = Rc::clone(&search_playlist_detail_id_for_timer);
                            let title = search_playlist_detail_title_for_timer.clone();
                            let subtitle = search_playlist_detail_subtitle_for_timer.clone();
                            let navigation = search_playlist_navigation_stack_for_timer.clone();
                            let root_stack = search_root_stack_for_timer.clone();
                            let entry = search_entry_for_query_for_timer.clone();
                            let guard = Rc::clone(&search_guard_for_query_for_timer);
                            let generation = Rc::clone(&search_generation_for_query_for_timer);
                            let debounce = Rc::clone(&search_debounce_for_query_for_timer);
                            let id = playlist.id;
                            let name = playlist.name.clone();
                            let count = playlist.track_count;
                            button.connect_clicked(move |_| {
                                entity_id.set(Some(id));
                                title.set_text(&name);
                                set_track_count_subtitle(&subtitle, count);
                                pager.refresh();
                                clear_search_after_selection(
                                    &entry,
                                    &guard,
                                    &generation,
                                    &debounce,
                                );
                                root_stack.set_visible_child_name("library");
                                navigation.set_visible_child_name("playlist-detail");
                            });
                            append_search_result(
                                &playlists_rows,
                                &playlists_see_all,
                                &playlists_remaining,
                                index,
                                &button,
                            );
                        }

                        tracks_section.set_visible(tracks_rows.row_at_index(0).is_some());
                        artists_section.set_visible(artists_rows.row_at_index(0).is_some());
                        albums_section.set_visible(albums_rows.row_at_index(0).is_some());
                        genres_section.set_visible(genres_rows.row_at_index(0).is_some());
                        playlists_section.set_visible(playlists_rows.row_at_index(0).is_some());

                        let total = [
                            tracks_rows.row_at_index(0).is_some(),
                            artists_rows.row_at_index(0).is_some(),
                            albums_rows.row_at_index(0).is_some(),
                            genres_rows.row_at_index(0).is_some(),
                            playlists_rows.row_at_index(0).is_some(),
                        ]
                        .into_iter()
                        .filter(|present| *present)
                        .count();
                        status.set_text(if total == 0 {
                            "No matching tracks or collections were found."
                        } else {
                            "Search results are grouped by category. Select See all to expand a section."
                        });
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Could not search the music library");
                        status.set_text("Search failed. Try again.");
                    }
                }
            });
        });
        *search_debounce_for_query.borrow_mut() = Some(source);
    });

    let track_worker = Rc::clone(&database_worker);
    let track_state_for_activate = Rc::clone(&track_state);
    let track_engine = Rc::clone(&audio_engine);
    track_view.connect_activate(move |_, position| {
        let track_id = track_state_for_activate
            .borrow()
            .tracks
            .get(position as usize)
            .map(|track| track.id);
        if let Some(track_id) = track_id {
            play_track_page_selection(
                &track_worker,
                &track_state_for_activate,
                &track_engine,
                track_id,
            );
        }
    });

    let album_grid_model = album_model.clone();
    let album_detail_pager_for_open = album_detail_pager.clone();
    let album_detail_id_for_open = Rc::clone(&album_detail_id);
    let album_detail_title_for_open = album_detail_title.clone();
    let album_detail_subtitle_for_open = album_detail_subtitle.clone();
    let album_stack_for_open = album_navigation_stack.clone();
    let album_search = search_entry.clone();
    let album_search_guard = Rc::clone(&search_suppressed);
    let album_detail_toasts = toast_manager.clone();
    album_grid.connect_activate(move |_, position| {
        let Some(value) = album_grid_model.string(position) else {
            return;
        };
        let mut fields = value.splitn(5, '\t');
        let Some(album_id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            return;
        };
        let album_name = fields.next().unwrap_or("Album");
        let artist_name = fields.next().unwrap_or("Unknown artist");
        let track_count = fields
            .next()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or_default();
        album_detail_id_for_open.set(Some(album_id));
        album_detail_title_for_open.set_text(album_name);
        set_optional_subtitle(
            &album_detail_subtitle_for_open,
            &format_album_detail_subtitle(artist_name, track_count),
        );
        let stack = album_stack_for_open.clone();
        let search = album_search.clone();
        let search_guard = Rc::clone(&album_search_guard);
        let toasts = album_detail_toasts.clone();
        if let Err(error) = album_detail_pager_for_open.refresh_with_completion(move |loaded| {
            if !loaded {
                toasts.add_toast(adw::Toast::new("Couldn't load album tracks"));
                return;
            }
            if !search.text().is_empty() {
                search_guard.set(true);
                search.set_text("");
            }
            stack.set_visible_child_name("detail");
        }) {
            tracing::warn!(%error, album_id, "Could not schedule album detail query");
        }
    });

    let artist_grid_model = artist_model.clone();
    let artist_detail_pager_for_open = artist_detail_pager.clone();
    let artist_detail_id_for_open = Rc::clone(&artist_detail_id);
    let artist_detail_title_for_open = artist_detail_title.clone();
    let artist_detail_subtitle_for_open = artist_detail_subtitle.clone();
    let artist_stack_for_open = artist_navigation_stack.clone();
    let artist_search = search_entry.clone();
    let artist_search_guard = Rc::clone(&search_suppressed);
    let artist_detail_toasts = toast_manager.clone();
    artist_grid.connect_activate(move |_, position| {
        let Some(value) = artist_grid_model.string(position) else {
            return;
        };
        let mut fields = value.splitn(3, '\t');
        let Some(artist_id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            return;
        };
        let artist_name = fields.next().unwrap_or("Artist");
        let track_count = fields.next().unwrap_or_default();
        artist_detail_id_for_open.set(Some(artist_id));
        artist_detail_title_for_open.set_text(artist_name);
        set_optional_subtitle(&artist_detail_subtitle_for_open, track_count);
        let stack = artist_stack_for_open.clone();
        let search = artist_search.clone();
        let search_guard = Rc::clone(&artist_search_guard);
        let toasts = artist_detail_toasts.clone();
        if let Err(error) = artist_detail_pager_for_open.refresh_with_completion(move |loaded| {
            if !loaded {
                toasts.add_toast(adw::Toast::new("Couldn't load artist tracks"));
                return;
            }
            if !search.text().is_empty() {
                search_guard.set(true);
                search.set_text("");
            }
            stack.set_visible_child_name("detail");
        }) {
            tracing::warn!(%error, artist_id, "Could not schedule artist detail query");
        }
    });

    let artist_link_navigation = Rc::downgrade(&navigation_controller);
    let artist_link = now_playing_artist.clone();
    let artist_link_target = Rc::new(RefCell::new(None::<LibraryEntity>));
    let artist_link_detail_pager = artist_detail_pager.clone();
    let artist_link_detail_title = artist_detail_title.clone();
    let artist_link_detail_subtitle = artist_detail_subtitle.clone();
    let artist_link_stack = artist_navigation_stack.clone();
    let artist_link_main_stack = stack.clone();
    let artist_link_search = search_entry.clone();
    let artist_link_search_guard = Rc::clone(&search_suppressed);
    let artist_activate_target = Rc::clone(&artist_link_target);
    artist_link.connect_activate_link(move |_, uri| {
        if let Some(artist) = artist_activate_target.borrow().clone()
            && now_playing_link_target_matches(uri, "artist", artist.id)
        {
            let artist_id = artist.id;
            artist_link_detail_pager.entity_id.set(Some(artist_id));
            artist_link_detail_title.set_text(&artist.name);
            set_track_count_subtitle(&artist_link_detail_subtitle, artist.track_count);
            if let Err(error) = artist_link_detail_pager.refresh() {
                tracing::warn!(%error, artist_id, "Could not schedule Now Playing artist detail query");
                return gtk::glib::Propagation::Stop;
            }
            if !artist_link_search.text().is_empty() {
                artist_link_search_guard.set(true);
                artist_link_search.set_text("");
            }
            artist_link_stack.set_visible_child_name("detail");
            artist_link_main_stack.set_visible_child_name("artists");
            if let Some(navigation) = artist_link_navigation.upgrade() {
                navigation.schedule_record();
            }
        }
        gtk::glib::Propagation::Stop
    });
    let artist_motion_target = Rc::clone(&artist_link_target);
    let artist_motion = gtk::EventControllerMotion::new();
    let artist_cursor = artist_link.clone();
    artist_motion.connect_enter(move |_, x, y| {
        let enabled = artist_cursor.has_css_class("now-playing-link-enabled")
            && artist_motion_target.borrow().is_some();
        set_now_playing_link_hover(&artist_cursor, enabled, x, y);
    });
    let artist_motion_target = Rc::clone(&artist_link_target);
    let artist_cursor = artist_link.clone();
    artist_motion.connect_motion(move |_, x, y| {
        let enabled = artist_cursor.has_css_class("now-playing-link-enabled")
            && artist_motion_target.borrow().is_some();
        set_now_playing_link_hover(&artist_cursor, enabled, x, y);
    });
    let artist_cursor = artist_link.clone();
    artist_motion.connect_leave(move |_| {
        artist_cursor.set_cursor_from_name(None);
        artist_cursor.remove_css_class("now-playing-link-hover");
    });
    artist_link.add_controller(artist_motion);

    let album_link_navigation = Rc::downgrade(&navigation_controller);
    let album_link = now_playing_album.clone();
    let album_link_target = Rc::new(RefCell::new(None::<(i64, String, i64)>));
    let album_link_detail_pager = album_detail_pager.clone();
    let album_link_detail_title = album_detail_title.clone();
    let album_link_detail_subtitle = album_detail_subtitle.clone();
    let album_link_stack = album_navigation_stack.clone();
    let album_link_main_stack = stack.clone();
    let album_link_search = search_entry.clone();
    let album_link_search_guard = Rc::clone(&search_suppressed);
    let album_activate_target = Rc::clone(&album_link_target);
    let album_activate_label = album_link.clone();
    album_link.connect_activate_link(move |_, uri| {
        if let Some((album_id, album_artist, track_count)) = album_activate_target.borrow().clone()
            && now_playing_link_target_matches(uri, "album", album_id)
        {
            let name = album_activate_label.text().to_string();
            album_link_detail_pager.entity_id.set(Some(album_id));
            album_link_detail_title.set_text(name.as_str());
            set_optional_subtitle(
                &album_link_detail_subtitle,
                &format_album_detail_subtitle(&album_artist, track_count),
            );
            if let Err(error) = album_link_detail_pager.refresh() {
                tracing::warn!(%error, album_id, "Could not schedule Now Playing album detail query");
                return gtk::glib::Propagation::Stop;
            }
            if !album_link_search.text().is_empty() {
                album_link_search_guard.set(true);
                album_link_search.set_text("");
            }
            album_link_stack.set_visible_child_name("detail");
            album_link_main_stack.set_visible_child_name("albums");
            if let Some(navigation) = album_link_navigation.upgrade() {
                navigation.schedule_record();
            }
        }
        gtk::glib::Propagation::Stop
    });
    let album_motion_target = Rc::clone(&album_link_target);
    let album_motion = gtk::EventControllerMotion::new();
    let album_cursor = album_link.clone();
    album_motion.connect_enter(move |_, x, y| {
        let enabled = album_cursor.has_css_class("now-playing-link-enabled")
            && album_motion_target.borrow().is_some();
        set_now_playing_link_hover(&album_cursor, enabled, x, y);
    });
    let album_motion_target = Rc::clone(&album_link_target);
    let album_cursor = album_link.clone();
    album_motion.connect_motion(move |_, x, y| {
        let enabled = album_cursor.has_css_class("now-playing-link-enabled")
            && album_motion_target.borrow().is_some();
        set_now_playing_link_hover(&album_cursor, enabled, x, y);
    });
    let album_cursor = album_link.clone();
    album_motion.connect_leave(move |_| {
        album_cursor.set_cursor_from_name(None);
        album_cursor.remove_css_class("now-playing-link-hover");
    });
    album_link.add_controller(album_motion);

    let genre_grid_model = genre_model.clone();
    let genre_detail_pager_for_open = genre_detail_pager.clone();
    let genre_detail_id_for_open = Rc::clone(&genre_detail_id);
    let genre_detail_title_for_open = genre_detail_title.clone();
    let genre_detail_subtitle_for_open = genre_detail_subtitle.clone();
    let genre_stack_for_open = genre_navigation_stack.clone();
    let genre_search = search_entry.clone();
    let genre_search_guard = Rc::clone(&search_suppressed);
    let genre_detail_toasts = toast_manager.clone();
    genre_grid.connect_activate(move |_, position| {
        let Some(value) = genre_grid_model.string(position) else {
            return;
        };
        let mut fields = value.splitn(3, '\t');
        let Some(genre_id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            return;
        };
        let genre_name = fields.next().unwrap_or("Genre");
        let track_count = fields.next().unwrap_or_default();
        genre_detail_id_for_open.set(Some(genre_id));
        genre_detail_title_for_open.set_text(genre_name);
        set_optional_subtitle(&genre_detail_subtitle_for_open, track_count);
        let stack = genre_stack_for_open.clone();
        let search = genre_search.clone();
        let search_guard = Rc::clone(&genre_search_guard);
        let toasts = genre_detail_toasts.clone();
        if let Err(error) = genre_detail_pager_for_open.refresh_with_completion(move |loaded| {
            if !loaded {
                toasts.add_toast(adw::Toast::new("Couldn't load genre tracks"));
                return;
            }
            if !search.text().is_empty() {
                search_guard.set(true);
                search.set_text("");
            }
            stack.set_visible_child_name("detail");
        }) {
            tracing::warn!(%error, genre_id, "Could not schedule genre detail query");
        }
    });

    let album_back_stack = album_navigation_stack.clone();
    album_detail_back.connect_clicked(move |_| {
        album_back_stack.set_visible_child_name("items");
    });
    let artist_back_stack = artist_navigation_stack.clone();
    artist_detail_back.connect_clicked(move |_| {
        artist_back_stack.set_visible_child_name("items");
    });
    let genre_back_stack = genre_navigation_stack.clone();
    genre_detail_back.connect_clicked(move |_| {
        genre_back_stack.set_visible_child_name("items");
    });

    let playlist_list_model = playlist_model.clone();
    let playlist_detail_pager_for_open = playlist_detail_pager.clone();
    let playlist_detail_id_for_open = Rc::clone(&playlist_detail_id);
    let playlist_detail_title_for_open = playlist_detail_title.clone();
    let playlist_detail_subtitle_for_open = playlist_detail_subtitle.clone();
    let playlist_stack_for_open = playlist_navigation_stack.clone();
    let playlist_search = search_entry.clone();
    let playlist_search_guard = Rc::clone(&search_suppressed);
    let playlist_detail_toasts = toast_manager.clone();
    playlist_grid.connect_activate(move |_, position| {
        let Some(value) = playlist_list_model.string(position) else {
            return;
        };
        let mut fields = value.splitn(3, '\t');
        let Some(playlist_id) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            return;
        };
        let name = fields.next().unwrap_or("Playlist");
        playlist_detail_id_for_open.set(Some(playlist_id));
        playlist_detail_title_for_open.set_text(name);
        set_track_count_subtitle(
            &playlist_detail_subtitle_for_open,
            playlist_summary_track_count(&playlist_list_model, playlist_id).unwrap_or_default(),
        );
        let stack = playlist_stack_for_open.clone();
        let search = playlist_search.clone();
        let search_guard = Rc::clone(&playlist_search_guard);
        let toasts = playlist_detail_toasts.clone();
        if let Err(error) = playlist_detail_pager_for_open.refresh_with_completion(move |loaded| {
            if !loaded {
                toasts.add_toast(adw::Toast::new("Couldn't load playlist"));
                return;
            }
            if !search.text().is_empty() {
                search_guard.set(true);
                search.set_text("");
            }
            stack.set_visible_child_name("playlist-detail");
        }) {
            tracing::warn!(%error, playlist_id, "Could not schedule playlist detail query");
        }
    });

    let detail_stack_for_back = playlist_navigation_stack.clone();
    playlist_detail_back.connect_clicked(move |_| {
        detail_stack_for_back.set_visible_child_name("playlists");
    });

    let playlist_tracks_query = collection_track_query(
        Rc::clone(&database_worker),
        Rc::clone(&playlist_detail_id),
        |database, playlist_id, limit, cursor| {
            database.playlist_tracks_keyset_page(playlist_id, limit, cursor)
        },
    );
    let play_all_query = Rc::clone(&playlist_tracks_query);
    let play_all_id = Rc::clone(&playlist_detail_id);
    let play_all_engine = Rc::clone(&audio_engine);
    let play_all_toasts = toast_manager.clone();
    playlist_detail_play_all.connect_clicked(move |_| {
        let Some(playlist_id) = play_all_id.get() else {
            return;
        };
        let receiver = match play_all_query() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule playlist playback");
                play_all_toasts.add_toast(adw::Toast::new("Couldn't play playlist"));
                return;
            }
        };
        let engine = Rc::clone(&play_all_engine);
        let toasts = play_all_toasts.clone();
        receive_result(receiver, move |result| match result {
            Ok(tracks) if tracks.is_empty() => {
                toasts.add_toast(adw::Toast::new("Playlist is empty"));
            }
            Ok(tracks) => {
                let queue = tracks
                    .into_iter()
                    .map(|track| path_from_database_key(&track.file_path))
                    .collect::<Vec<_>>();
                if let Err(error) = engine
                    .set_shuffle(false)
                    .and_then(|()| engine.set_playlist_queue_at(queue, 0))
                    .and_then(|()| engine.play())
                {
                    tracing::warn!(%error, "Could not play playlist");
                    toasts.add_toast(adw::Toast::new("Couldn't play playlist"));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not load playlist for playback");
                toasts.add_toast(adw::Toast::new("Couldn't play playlist"));
            }
        });
    });

    let shuffle_query = Rc::clone(&playlist_tracks_query);
    let shuffle_id = Rc::clone(&playlist_detail_id);
    let shuffle_engine = Rc::clone(&audio_engine);
    let shuffle_toasts = toast_manager.clone();
    playlist_detail_shuffle.connect_clicked(move |_| {
        let Some(playlist_id) = shuffle_id.get() else {
            return;
        };
        let receiver = match shuffle_query() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule playlist shuffle");
                shuffle_toasts.add_toast(adw::Toast::new("Couldn't shuffle playlist"));
                return;
            }
        };
        let engine = Rc::clone(&shuffle_engine);
        let toasts = shuffle_toasts.clone();
        receive_result(receiver, move |result| match result {
            Ok(tracks) if tracks.is_empty() => {
                toasts.add_toast(adw::Toast::new("Playlist is empty"));
            }
            Ok(tracks) => {
                let queue = tracks
                    .into_iter()
                    .map(|track| path_from_database_key(&track.file_path))
                    .collect::<Vec<_>>();
                if let Err(error) = engine
                    .set_shuffle(true)
                    .and_then(|()| engine.set_playlist_queue_at(queue, 0))
                    .and_then(|()| engine.play())
                {
                    tracing::warn!(%error, "Could not shuffle playlist");
                    toasts.add_toast(adw::Toast::new("Couldn't shuffle playlist"));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not load playlist for shuffle");
                toasts.add_toast(adw::Toast::new("Couldn't shuffle playlist"));
            }
        });
    });

    let detail_track_query = Rc::clone(&playlist_tracks_query);
    let detail_track_id = Rc::clone(&playlist_detail_id);
    let detail_track_engine = Rc::clone(&audio_engine);
    playlist_detail_view.connect_activate(move |_, position| {
        let Some(playlist_id) = detail_track_id.get() else {
            return;
        };
        let receiver = match detail_track_query() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, playlist_id, "Could not schedule playlist track playback");
                return;
            }
        };
        let engine = Rc::clone(&detail_track_engine);
        receive_result(receiver, move |result| match result {
            Ok(tracks) => {
                let selected = position as usize;
                if selected >= tracks.len() {
                    return;
                }
                let queue = tracks
                    .into_iter()
                    .map(|track| path_from_database_key(&track.file_path))
                    .collect::<Vec<_>>();
                if let Err(error) = engine
                    .set_queue_at(queue, selected)
                    .and_then(|()| engine.play())
                {
                    tracing::warn!(%error, "Could not play selected playlist track");
                }
            }
            Err(error) => tracing::warn!(%error, playlist_id, "Could not load playlist tracks"),
        });
    });

    let queue_engine = Rc::clone(&audio_engine);
    queue_view.connect_activate(move |_, position| {
        let snapshot = match queue_engine.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "Could not read the playback queue");
                return;
            }
        };
        let selected = position as usize;
        if selected >= snapshot.queue_tracks.len() {
            return;
        }
        let queue = snapshot.queue_tracks.as_ref().clone();
        if let Err(error) = queue_engine
            .set_queue_at(queue, selected)
            .and_then(|()| queue_engine.play())
        {
            tracing::warn!(%error, "Could not play the selected queue entry");
        }
    });

    let favorites_query_for_view = Rc::clone(&favorites_query);
    let favorites_engine_for_view = Rc::clone(&audio_engine);
    favorites_view.connect_activate(move |_, position| {
        let receiver = match favorites_query_for_view() {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, "Could not schedule favorites query");
                return;
            }
        };
        let engine = Rc::clone(&favorites_engine_for_view);
        receive_result(receiver, move |result| match result {
            Ok(tracks) => {
                let selected = position as usize;
                if selected >= tracks.len() {
                    return;
                }
                let queue = tracks
                    .into_iter()
                    .map(|track| path_from_database_key(&track.file_path))
                    .collect::<Vec<_>>();
                if let Err(error) = engine
                    .set_queue_at(queue, selected)
                    .and_then(|()| engine.play())
                {
                    tracing::warn!(%error, "Could not play the selected favorite");
                }
            }
            Err(error) => tracing::warn!(%error, "Could not load favorite tracks"),
        });
    });

    let pagination_worker = Rc::clone(&database_worker);
    let pagination_model = track_model.clone();
    let pagination_state = Rc::clone(&track_state);
    if let Some(track_scroll) = track_view.parent().and_downcast::<gtk::ScrolledWindow>() {
        let adjustment = track_scroll.vadjustment();
        adjustment.connect_value_changed(move |adjustment| {
            let remaining = adjustment.upper() - adjustment.value() - adjustment.page_size();
            if remaining < 180.0
                && let Err(error) = refresh_tracks(
                    &pagination_worker,
                    &pagination_model,
                    &pagination_state,
                    "",
                    true,
                )
            {
                tracing::warn!(%error, "Could not schedule the next track page");
            }
        });
    }

    let theme_config = Rc::clone(&config_state);
    let theme_path = config_path.clone();
    appearance_selector.connect_selected_notify(move |selector| {
        let scheme = match selector.selected() {
            1 => ColorScheme::Light,
            2 => ColorScheme::Dark,
            _ => ColorScheme::System,
        };
        let mut config = theme_config.borrow_mut();
        let previous = config.appearance.color_scheme;
        if previous == scheme {
            return;
        }
        config.appearance.color_scheme = scheme;
        if let Err(error) = config.save(&theme_path) {
            config.appearance.color_scheme = previous;
            drop(config);
            selector.set_selected(match previous {
                ColorScheme::System => 0,
                ColorScheme::Light => 1,
                ColorScheme::Dark => 2,
            });
            tracing::warn!(%error, "Could not save the appearance preference");
            return;
        }
        drop(config);
        apply_color_scheme(scheme);
    });

    let accent_config = Rc::clone(&config_state);
    let accent_path = config_path.clone();
    let accent_waveform = waveform.downgrade();
    let accent_visualizer = visualizer_area.downgrade();
    let playback_highlight_for_accent = playback_highlight.clone();
    let playback_highlight_views_for_accent = Rc::clone(&playback_highlight_views);
    let files_visible_rows_for_accent = Rc::clone(&files_visible_rows);
    let selected_accent_for_callback = Rc::clone(&selected_accent_swatch);
    for (button, preference) in accent_swatch_buttons {
        let config = Rc::clone(&accent_config);
        let path = accent_path.clone();
        let waveform = accent_waveform.clone();
        let visualizer = accent_visualizer.clone();
        let playback_highlight = playback_highlight_for_accent.clone();
        let playback_highlight_views = Rc::clone(&playback_highlight_views_for_accent);
        let files_visible_rows = Rc::clone(&files_visible_rows_for_accent);
        let selected = Rc::clone(&selected_accent_for_callback);
        button.connect_toggled(move |button| {
            if !button.is_active() {
                return;
            }
            let mut config = config.borrow_mut();
            let previous = config.appearance.accent_color;
            if previous == preference {
                *selected.borrow_mut() = Some(button.clone());
                return;
            }
            config.appearance.accent_color = preference;
            if let Err(error) = config.save(&path) {
                config.appearance.accent_color = previous;
                drop(config);
                if let Some(previous_button) = selected.borrow().clone() {
                    previous_button.set_active(true);
                }
                button.set_active(false);
                tracing::warn!(%error, "Could not save the accent color");
                return;
            }
            drop(config);
            *selected.borrow_mut() = Some(button.clone());
            apply_accent_color(preference);
            refresh_playback_highlight_views(
                &playback_highlight_views,
                playback_highlight.track_id.get(),
                playback_highlight.queue_index.get(),
                playback_highlight.playing.get(),
                playback_highlight.paused.get(),
            );
            refresh_playback_accent_styles(&playback_highlight_views, &files_visible_rows);
            if let Some(waveform) = waveform.upgrade() {
                waveform.queue_draw();
            }
            if let Some(visualizer) = visualizer.upgrade() {
                visualizer.queue_draw();
            }
        });
    }

    let files_current_location = Rc::new(RefCell::new(None::<PathBuf>));
    let files_home_directory =
        directories::BaseDirs::new().map(|directories| directories.home_dir().to_path_buf());
    files_home_button.set_sensitive(files_home_directory.is_some());
    let files_refresh_slot = Rc::clone(&files_refresh_slot);
    let files_refresh_weak = Rc::downgrade(&files_refresh_slot);
    let files_model_refresh = files_model.clone();
    let files_selection_refresh = files_selection.clone();
    let files_more_button_refresh = files_more_button.downgrade();
    let files_entries_refresh = Rc::clone(&files_entries);
    let files_duration_sender_refresh = Rc::clone(&files_duration_sender);
    let files_duration_labels_refresh = Rc::clone(&files_duration_labels);
    let files_duration_cache_refresh = Rc::clone(&files_duration_cache);
    let files_duration_requests_refresh = Rc::clone(&files_duration_requests);
    let files_duration_cancel_refresh = Rc::clone(&files_duration_cancel);
    let files_scan_cancel_refresh = Rc::clone(&files_scan_cancel);
    let files_scan_generation_refresh = Rc::clone(&files_scan_generation);
    let files_append_page_slot_refresh = Rc::clone(&files_append_page_slot);
    let files_status_base_refresh = Rc::clone(&files_status_base);
    let files_status_update_refresh = Rc::clone(&update_files_status);
    let files_parent_refresh = files_parent_button.downgrade();
    let files_back_refresh = files_back_button.downgrade();
    let files_forward_refresh = files_forward_button.downgrade();
    let files_location_state = Rc::clone(&files_current_location);
    let files_config_refresh = Rc::clone(&config_state);
    let files_devices_context_slot = Rc::downgrade(&context_menu_slot);
    let files_back_history = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let files_forward_history = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let files_history_navigation = Rc::new(Cell::new(false));
    let files_back_history_refresh = Rc::clone(&files_back_history);
    let files_forward_history_refresh = Rc::clone(&files_forward_history);
    let files_history_navigation_refresh = Rc::clone(&files_history_navigation);
    let files_home_directory_for_refresh = files_home_directory.clone();

    let render_breadcrumbs: Rc<dyn Fn(i32)> = {
        let breadcrumbs = files_breadcrumbs.downgrade();
        let location_state = Rc::clone(&files_current_location);
        let home_directory = files_home_directory.clone();
        let refresh_weak = files_refresh_weak.clone();
        let pending_width = Rc::new(Cell::new(0_i32));
        let render_scheduled = Rc::new(Cell::new(false));
        Rc::new(move |width| {
            pending_width.set(width);
            if render_scheduled.replace(true) {
                return;
            }

            let breadcrumbs = breadcrumbs.clone();
            let location_state = Rc::clone(&location_state);
            let home_directory = home_directory.clone();
            let refresh_weak = refresh_weak.clone();
            let pending_width = Rc::clone(&pending_width);
            let render_scheduled = Rc::clone(&render_scheduled);
            gtk::glib::idle_add_local_once(move || {
                render_scheduled.set(false);
                let Some(breadcrumbs) = breadcrumbs.upgrade() else {
                    return;
                };
                while let Some(child) = breadcrumbs.first_child() {
                    breadcrumbs.remove(&child);
                }

                let location = location_state.borrow().clone();
                if let Some(location) = location.as_ref() {
                    let mut ancestors = location
                        .ancestors()
                        .map(Path::to_path_buf)
                        .collect::<Vec<_>>();
                    ancestors.reverse();
                    if let Some(home) = home_directory
                        .as_ref()
                        .filter(|home| location.starts_with(home))
                        && let Some(home_index) =
                            ancestors.iter().position(|ancestor| ancestor == home)
                    {
                        ancestors.drain(..home_index);
                    }

                    let width = pending_width.get();
                    let available_width = if width > 0 { width as usize } else { 384 };
                    let visible_segments = (available_width / 128).max(1);
                    let first_visible = ancestors.len().saturating_sub(visible_segments);
                    if first_visible > 0 {
                        let hidden_path = ancestors[..first_visible]
                            .iter()
                            .map(|ancestor| ancestor.display().to_string())
                            .collect::<Vec<_>>()
                            .join(" › ");
                        let ellipsis = gtk::Label::new(Some("…"));
                        ellipsis.add_css_class("dimmed");
                        ellipsis.set_tooltip_text(Some(&hidden_path));
                        ellipsis.set_margin_start(4);
                        ellipsis.set_margin_end(4);
                        breadcrumbs.append(&ellipsis);
                    }

                    for (index, ancestor) in ancestors.iter().enumerate().skip(first_visible) {
                        if index > first_visible || first_visible > 0 {
                            let separator = gtk::Image::from_icon_name("pan-end-symbolic");
                            separator.set_pixel_size(12);
                            separator.add_css_class("dimmed");
                            breadcrumbs.append(&separator);
                        }

                        let label = if ancestor == Path::new("/") {
                            "Computer".to_owned()
                        } else if home_directory.as_ref() == Some(ancestor) {
                            "Home".to_owned()
                        } else {
                            ancestor
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| ancestor.display().to_string())
                        };
                        let breadcrumb = gtk::Button::new();
                        breadcrumb.add_css_class("flat");
                        let breadcrumb_label = gtk::Label::new(Some(&label));
                        breadcrumb_label.set_max_width_chars(14);
                        configure_ellipsized_label(&breadcrumb_label);
                        breadcrumb.set_child(Some(&breadcrumb_label));
                        if index + 1 == ancestors.len() {
                            breadcrumb.add_css_class("heading");
                            breadcrumb.set_sensitive(false);
                        } else {
                            let refresh_weak = refresh_weak.clone();
                            let open_path = ancestor.clone();
                            breadcrumb.connect_clicked(move |_| {
                                let refresh = refresh_weak
                                    .upgrade()
                                    .and_then(|slot| slot.borrow().as_ref().cloned());
                                if let Some(refresh) = refresh {
                                    refresh(Some(open_path.clone()));
                                }
                            });
                        }
                        breadcrumbs.append(&breadcrumb);
                    }
                } else {
                    let title = gtk::Label::new(Some("Music Library"));
                    title.add_css_class("heading");
                    breadcrumbs.append(&title);
                }
            });
        })
    };
    let render_breadcrumbs_on_resize = Rc::clone(&render_breadcrumbs);
    files_breadcrumbs_size_probe.connect_resize(move |_, width, _| {
        render_breadcrumbs_on_resize(width);
    });

    let refresh_files: Rc<dyn Fn(Option<PathBuf>)> = Rc::new(move |location| {
        let location = location.or_else(|| files_home_directory_for_refresh.clone());
        let (Some(files_parent_refresh), Some(files_more_button_refresh)) = (
            files_parent_refresh.upgrade(),
            files_more_button_refresh.upgrade(),
        ) else {
            return;
        };

        let previous_location = files_location_state.borrow().clone();
        if previous_location != location && !files_history_navigation_refresh.get() {
            if let Some(previous) = previous_location {
                files_back_history_refresh.borrow_mut().push(previous);
            }
            files_forward_history_refresh.borrow_mut().clear();
        }
        *files_location_state.borrow_mut() = location.clone();

        files_parent_refresh
            .set_sensitive(location.as_ref().and_then(|path| path.parent()).is_some());
        if let Some(button) = files_back_refresh.upgrade() {
            button.set_sensitive(!files_back_history_refresh.borrow().is_empty());
        }
        if let Some(button) = files_forward_refresh.upgrade() {
            button.set_sensitive(!files_forward_history_refresh.borrow().is_empty());
        }

        render_breadcrumbs(files_breadcrumbs_size_probe.width());

        files_selection_refresh.unselect_all();
        files_model_refresh.remove_all();
        files_entries_refresh.borrow_mut().clear();
        files_more_button_refresh.set_visible(false);
        files_append_page_slot_refresh.borrow_mut().take();
        files_duration_labels_refresh.borrow_mut().take();
        files_duration_cache_refresh.borrow_mut().clear();
        files_duration_requests_refresh.borrow_mut().clear();

        if let Some(cancelled) = files_duration_cancel_refresh.borrow_mut().take() {
            cancelled.store(true, Ordering::Release);
        }
        files_duration_sender_refresh.borrow_mut().take();

        if let Some(cancelled) = files_scan_cancel_refresh.borrow_mut().take() {
            cancelled.store(true, Ordering::Release);
        }
        let generation = files_scan_generation_refresh.get().wrapping_add(1);
        files_scan_generation_refresh.set(generation);
        let scan_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *files_scan_cancel_refresh.borrow_mut() = Some(Arc::clone(&scan_cancelled));

        *files_status_base_refresh.borrow_mut() = "Loading folder contents…".to_owned();
        files_status_update_refresh();

        let music_folders = if location.is_none() {
            files_config_refresh.borrow().library.music_folders.clone()
        } else {
            Vec::new()
        };
        let scan_location = location.clone();
        let scan_cancelled_worker = Arc::clone(&scan_cancelled);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let scan_worker = std::thread::Builder::new()
            .name("neyva-files-scan".to_owned())
            .spawn(move || {
                let result =
                    read_files_directory(scan_location, music_folders, &scan_cancelled_worker)
                        .map_err(|error| format!("{error:#}"));
                let _ = sender.send(result);
            });

        if let Err(error) = scan_worker {
            if files_scan_generation_refresh.get() == generation {
                files_scan_cancel_refresh.borrow_mut().take();
                *files_status_base_refresh.borrow_mut() =
                    format!("Could not start folder scan: {error}");
                files_status_update_refresh();
            }
            return;
        }

        let files_scan_generation_callback = Rc::clone(&files_scan_generation_refresh);
        let files_scan_cancel_callback = Rc::clone(&files_scan_cancel_refresh);
        let files_status_base_callback = Rc::clone(&files_status_base_refresh);
        let files_status_update_callback = Rc::clone(&files_status_update_refresh);
        let files_entries_callback = Rc::clone(&files_entries_refresh);
        let files_duration_sender_callback = Rc::clone(&files_duration_sender_refresh);
        let files_duration_labels_callback = Rc::clone(&files_duration_labels_refresh);
        let files_duration_cache_callback = Rc::clone(&files_duration_cache_refresh);
        let files_duration_requests_callback = Rc::clone(&files_duration_requests_refresh);
        let files_duration_cancel_callback = Rc::clone(&files_duration_cancel_refresh);
        let files_append_page_slot_callback = Rc::clone(&files_append_page_slot_refresh);
        let files_model_callback = files_model_refresh.clone();

        receive_result(receiver, move |result| {
            if files_scan_generation_callback.get() != generation {
                return;
            }
            files_scan_cancel_callback.borrow_mut().take();

            let entries = match result {
                Ok(entries) => entries,
                Err(error) => {
                    *files_status_base_callback.borrow_mut() =
                        format!("Could not read this folder: {error}");
                    files_status_update_callback();
                    tracing::warn!(%error, "Could not scan Files directory");
                    return;
                }
            };

            if entries.is_empty() {
                *files_status_base_callback.borrow_mut() = if location.is_none() {
                    "No music folders added.".to_owned()
                } else {
                    "No supported audio files in this folder.".to_owned()
                };
                files_status_update_callback();
                return;
            }

            let folder_count = entries
                .iter()
                .filter(|(_, is_directory)| *is_directory)
                .count();
            let audio_count = entries.len().saturating_sub(folder_count);
            let entries_len = entries.len();
            *files_entries_callback.borrow_mut() = entries;

            let (duration_sender, duration_receiver, duration_cancelled) =
                match start_duration_lookup_worker() {
                    Ok(worker) => worker,
                    Err(error) => {
                        tracing::warn!(%error, "Could not start Files duration lookup");
                        let (task_sender, task_receiver) = std::sync::mpsc::channel::<PathBuf>();
                        drop(task_receiver);
                        let (result_sender, result_receiver) =
                            std::sync::mpsc::channel::<DurationLookupResult>();
                        drop(result_sender);
                        (
                            task_sender,
                            result_receiver,
                            Arc::new(std::sync::atomic::AtomicBool::new(true)),
                        )
                    }
                };
            *files_duration_sender_callback.borrow_mut() = Some(duration_sender.clone());
            *files_duration_cancel_callback.borrow_mut() = Some(duration_cancelled);

            let duration_labels: FilesDurationLabels = Rc::new(RefCell::new(HashMap::new()));
            *files_duration_labels_callback.borrow_mut() = Some(Rc::clone(&duration_labels));
            let duration_labels_for_results = Rc::clone(&duration_labels);
            let duration_cache_for_results = Rc::clone(&files_duration_cache_callback);
            let duration_requests_for_results = Rc::clone(&files_duration_requests_callback);
            let scan_generation_for_results = Rc::clone(&files_scan_generation_callback);
            receive_stream(duration_receiver, move |(path, duration)| {
                if scan_generation_for_results.get() != generation {
                    return;
                }
                duration_requests_for_results.borrow_mut().remove(&path);
                duration_cache_for_results
                    .borrow_mut()
                    .insert(path.clone(), duration);
                let label = duration_labels_for_results
                    .borrow_mut()
                    .remove(&path)
                    .and_then(|label| label.upgrade());
                if let Some(label) = label {
                    label.set_text(
                        &duration
                            .map(format_duration)
                            .unwrap_or_else(|| "--:--".to_owned()),
                    );
                }
            });

            let next_index = Rc::new(Cell::new(0_usize));
            let append_page: Rc<dyn Fn()> = {
                let next_index = Rc::clone(&next_index);
                let model = files_model_callback.clone();
                let all_entries = Rc::clone(&files_entries_callback);
                let more_button = files_more_button_refresh.downgrade();
                let status_base = Rc::clone(&files_status_base_callback);
                let status_update = Rc::clone(&files_status_update_callback);
                let append_slot_state = Rc::downgrade(&files_append_page_slot_callback);
                Rc::new(move || {
                    let start = next_index.get();
                    let all_entries_ref = all_entries.borrow();
                    let end = append_files_page(
                        all_entries_ref.as_slice(),
                        start,
                        FILES_PAGE_SIZE,
                        &model,
                    );
                    drop(all_entries_ref);
                    if end <= start {
                        return;
                    }
                    next_index.set(end);

                    let remaining = entries_len.saturating_sub(end);
                    if remaining == 0 {
                        if let Some(more_button) = more_button.upgrade() {
                            more_button.set_visible(false);
                        }
                        if let Some(append_slot_state) = append_slot_state.upgrade() {
                            append_slot_state.borrow_mut().take();
                        }
                        *status_base.borrow_mut() =
                            format!("{folder_count} folders  ·  {audio_count} audio files");
                    } else {
                        if let Some(more_button) = more_button.upgrade() {
                            more_button.set_label(&format!(
                                "Load next {} ({end}/{})",
                                remaining.min(FILES_PAGE_SIZE),
                                entries_len
                            ));
                            more_button.set_visible(true);
                        }
                        let summary =
                            format!("{folder_count} folders  ·  {audio_count} audio files");
                        *status_base.borrow_mut() =
                            format!("{summary}  ·  showing {end}/{entries_len}");
                    }
                    status_update();
                })
            };

            *files_append_page_slot_callback.borrow_mut() = Some(Rc::clone(&append_page));
            append_page();
        });
    });

    *files_refresh_slot.borrow_mut() = Some(Rc::clone(&refresh_files));
    refresh_files(files_home_directory.clone());

    let back_history = Rc::clone(&files_back_history);
    let forward_history = Rc::clone(&files_forward_history);
    let history_navigation = Rc::clone(&files_history_navigation);
    let location_state = Rc::clone(&files_current_location);
    let refresh_slot = Rc::clone(&files_refresh_slot);
    files_back_button.connect_clicked(move |_| {
        let target = back_history.borrow_mut().pop();
        if let Some(target) = target {
            if let Some(current) = location_state.borrow().clone() {
                forward_history.borrow_mut().push(current);
            }
            history_navigation.set(true);
            if let Some(refresh) = refresh_slot.borrow().as_ref().cloned() {
                refresh(Some(target));
            }
            history_navigation.set(false);
        }
    });

    let back_history = Rc::clone(&files_back_history);
    let forward_history = Rc::clone(&files_forward_history);
    let history_navigation = Rc::clone(&files_history_navigation);
    let location_state = Rc::clone(&files_current_location);
    let refresh_slot = Rc::clone(&files_refresh_slot);
    files_forward_button.connect_clicked(move |_| {
        let target = forward_history.borrow_mut().pop();
        if let Some(target) = target {
            if let Some(current) = location_state.borrow().clone() {
                back_history.borrow_mut().push(current);
            }
            history_navigation.set(true);
            if let Some(refresh) = refresh_slot.borrow().as_ref().cloned() {
                refresh(Some(target));
            }
            history_navigation.set(false);
        }
    });

    attach_files_mouse_priority_navigation(
        &files_clamp,
        &content_stack,
        &stack,
        &files_back_button,
        &files_forward_button,
    );

    let parent_refresh = Rc::clone(&files_refresh_slot);
    let parent_location = Rc::clone(&files_current_location);
    files_parent_button.connect_clicked(move |_| {
        let parent = parent_location
            .borrow()
            .as_ref()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        if let Some(parent) = parent
            && let Some(refresh) = parent_refresh.borrow().as_ref().cloned()
        {
            refresh(Some(parent));
        }
    });

    let home_refresh = Rc::clone(&files_refresh_slot);
    let home_location = files_home_directory.clone();
    files_home_button.connect_clicked(move |_| {
        if let (Some(home), Some(refresh)) = (
            home_location.as_ref(),
            home_refresh.borrow().as_ref().cloned(),
        ) {
            refresh(Some(home.clone()));
        }
    });

    let computer_refresh = Rc::clone(&files_refresh_slot);
    files_computer_button.connect_clicked(move |_| {
        if let Some(refresh) = computer_refresh.borrow().as_ref().cloned() {
            refresh(Some(PathBuf::from("/")));
        }
    });

    let refresh_button_slot = Rc::clone(&files_refresh_slot);
    let refresh_button_location = Rc::clone(&files_current_location);
    let files_devices_refresh_slot: FilesDevicesRefreshSlot = Rc::new(RefCell::new(None));
    let files_devices_refresh_weak = Rc::downgrade(&files_devices_refresh_slot);
    let files_devices_list_weak = files_devices_list.downgrade();
    let files_mount_window = window.downgrade();
    let files_mount_toasts = toast_manager.clone();
    let files_mount_refresh = Rc::downgrade(&files_refresh_slot);
    let refresh_devices: Rc<dyn Fn()> = Rc::new(move || {
        let Some(list) = files_devices_list_weak.upgrade() else {
            return;
        };
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }

        let monitor = gtk::gio::VolumeMonitor::get();
        let mut volumes = monitor.volumes();
        volumes.sort_by_key(|volume| volume.name().to_string().to_lowercase());

        let mut visible_count = 0;
        let mut mounted_paths = std::collections::HashSet::new();
        for volume in volumes {
            let mount = volume.get_mount();
            let mount_path = mount.as_ref().and_then(|mount| mount.root().path());
            if let Some(path) = mount_path.as_ref() {
                mounted_paths.insert(path.clone());
            }
            if mount_path.is_none() && !volume.can_mount() {
                continue;
            }
            visible_count += 1;

            let button = gtk::Button::new();
            button.add_css_class("flat");
            button.set_halign(gtk::Align::Fill);
            button.set_hexpand(true);
            let volume_name = volume.name();

            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_hexpand(true);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let volume_icon = volume.symbolic_icon();
            let icon_name =
                crate::icons::bundled_icon_name(&volume_icon, "drive-harddisk-symbolic");
            let icon = gtk::Image::from_icon_name(icon_name);
            icon.set_pixel_size(18);
            let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
            details.set_hexpand(true);
            let name = gtk::Label::new(Some(volume_name.as_str()));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_halign(gtk::Align::Fill);
            name.set_single_line_mode(true);
            name.set_width_chars(1);
            name.set_max_width_chars(18);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            configure_label_overflow_tooltip(&name);
            let subtitle = gtk::Label::new(Some(
                mount_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "Not mounted".to_owned())
                    .as_str(),
            ));
            subtitle.set_xalign(0.0);
            subtitle.set_hexpand(true);
            subtitle.set_halign(gtk::Align::Fill);
            subtitle.set_single_line_mode(true);
            subtitle.set_width_chars(1);
            subtitle.set_max_width_chars(22);
            subtitle.add_css_class("dimmed");
            subtitle.add_css_class("caption");
            subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            configure_label_overflow_tooltip(&subtitle);
            details.append(&name);
            details.append(&subtitle);
            row.append(&icon);
            row.append(&details);
            button.set_child(Some(&row));

            let selected_volume = volume.clone();
            let mounted_path = mount_path.clone();
            let mount_window = files_mount_window.clone();
            let context_slot = files_devices_context_slot.clone();
            let context_target = ContextMenuTarget::StorageDevice {
                volume: Some(volume.clone()),
                mount: mount.clone(),
                path: mounted_path.clone(),
            };
            let keyboard_target = context_target.clone();
            attach_context_menu_keyboard(&button, &context_slot, move || {
                Some(keyboard_target.clone())
            });
            let context_gesture = gtk::GestureClick::new();
            context_gesture.set_button(3);
            context_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            context_gesture.connect_pressed(move |gesture, _, x, y| {
                let Some(anchor) = gesture.widget() else {
                    return;
                };
                if let Some(handler) = context_slot
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                {
                    handler(context_target.clone(), anchor, x, y);
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            button.add_controller(context_gesture);
            let mount_toasts = files_mount_toasts.clone();
            let refresh_weak = files_mount_refresh.clone();
            let devices_weak = files_devices_refresh_weak.clone();
            button.connect_clicked(move |_| {
                if let Some(path) = mounted_path.clone() {
                    if let Some(refresh) = refresh_weak
                        .upgrade()
                        .and_then(|slot| slot.borrow().as_ref().cloned())
                    {
                        refresh(Some(path));
                    }
                    return;
                }

                let Some(mount_window) = mount_window.upgrade() else {
                    return;
                };
                let operation = gtk::MountOperation::new(Some(&mount_window));
                let mounted_volume = selected_volume.clone();
                let selected_volume_for_mount = selected_volume.clone();
                let mount_toasts = mount_toasts.clone();
                let refresh_weak = refresh_weak.clone();
                let devices_weak = devices_weak.clone();
                selected_volume_for_mount.mount(
                    gtk::gio::MountMountFlags::NONE,
                    Some(&operation),
                    None::<&gtk::gio::Cancellable>,
                    move |result| {
                        match result {
                            Ok(()) => {
                                if let Some(path) = mounted_volume
                                    .get_mount()
                                    .and_then(|mount| mount.root().path())
                                {
                                    if let Some(refresh) = refresh_weak
                                        .upgrade()
                                        .and_then(|slot| slot.borrow().as_ref().cloned())
                                    {
                                        refresh(Some(path));
                                    }
                                    mount_toasts.add_toast(adw::Toast::new("Drive mounted"));
                                } else {
                                    mount_toasts
                                        .add_toast(adw::Toast::new("Drive has no local folder"));
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "Could not mount storage volume");
                                mount_toasts.add_toast(adw::Toast::new("Couldn't mount drive"));
                            }
                        }
                        if let Some(refresh) = devices_weak
                            .upgrade()
                            .and_then(|slot| slot.borrow().as_ref().cloned())
                        {
                            refresh();
                        }
                    },
                );
            });

            list.append(&button);
        }

        let mut mounts = monitor.mounts();
        mounts.sort_by_key(|mount| mount.name().to_string().to_lowercase());
        for mount in mounts {
            if mount.is_shadowed() {
                continue;
            }
            let root = mount.root();
            let Some(path) = root.path() else {
                continue;
            };
            if path == Path::new("/") || !mounted_paths.insert(path.clone()) {
                continue;
            }
            visible_count += 1;

            let button = gtk::Button::new();
            button.add_css_class("flat");
            button.set_halign(gtk::Align::Fill);
            button.set_hexpand(true);

            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_hexpand(true);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let mount_icon = mount.symbolic_icon();
            let icon_name = crate::icons::bundled_icon_name(&mount_icon, "folder-remote-symbolic");
            let icon = gtk::Image::from_icon_name(icon_name);
            icon.set_pixel_size(18);
            let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
            details.set_hexpand(true);
            let mount_name = mount.name();
            let name = gtk::Label::new(Some(mount_name.as_str()));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_halign(gtk::Align::Fill);
            name.set_single_line_mode(true);
            name.set_width_chars(1);
            name.set_max_width_chars(18);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            configure_label_overflow_tooltip(&name);
            let path_label = gtk::Label::new(Some(path.display().to_string().as_str()));
            path_label.set_xalign(0.0);
            path_label.set_hexpand(true);
            path_label.set_halign(gtk::Align::Fill);
            path_label.set_single_line_mode(true);
            path_label.set_width_chars(1);
            path_label.set_max_width_chars(22);
            path_label.add_css_class("dimmed");
            path_label.add_css_class("caption");
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            configure_label_overflow_tooltip(&path_label);
            details.append(&name);
            details.append(&path_label);
            row.append(&icon);
            row.append(&details);
            button.set_child(Some(&row));

            let context_slot = files_devices_context_slot.clone();
            let context_target = ContextMenuTarget::StorageDevice {
                volume: mount.volume(),
                mount: Some(mount.clone()),
                path: Some(path.clone()),
            };
            let keyboard_target = context_target.clone();
            attach_context_menu_keyboard(&button, &context_slot, move || {
                Some(keyboard_target.clone())
            });
            let context_gesture = gtk::GestureClick::new();
            context_gesture.set_button(3);
            context_gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            context_gesture.connect_pressed(move |gesture, _, x, y| {
                let Some(anchor) = gesture.widget() else {
                    return;
                };
                if let Some(handler) = context_slot
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                {
                    handler(context_target.clone(), anchor, x, y);
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            button.add_controller(context_gesture);

            let refresh_weak = files_mount_refresh.clone();
            let open_path = path.clone();
            button.connect_clicked(move |_| {
                if let Some(refresh) = refresh_weak
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                {
                    refresh(Some(open_path.clone()));
                }
            });

            list.append(&button);
        }

        if visible_count == 0 {
            let empty = gtk::Label::new(Some("No available drives"));
            empty.set_xalign(0.0);
            configure_wrapped_label(&empty);
            empty.add_css_class("dimmed");
            empty.add_css_class("caption");
            empty.set_margin_start(10);
            empty.set_margin_top(4);
            list.append(&empty);
        }
    });
    *files_devices_refresh_slot.borrow_mut() = Some(Rc::clone(&refresh_devices));
    refresh_devices();

    let files_volume_monitor = gtk::gio::VolumeMonitor::get();
    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_mount_added(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    let location_on_unmount = Rc::downgrade(&files_current_location);
    let refresh_files_on_unmount = Rc::downgrade(&files_refresh_slot);
    let home_on_unmount = files_home_directory.clone();
    let back_history_on_unmount = Rc::clone(&files_back_history);
    let forward_history_on_unmount = Rc::clone(&files_forward_history);
    let history_navigation_on_unmount = Rc::clone(&files_history_navigation);
    files_volume_monitor.connect_mount_removed(move |_, mount| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }

        if let Some(root) = mount.root().path() {
            back_history_on_unmount
                .borrow_mut()
                .retain(|path| !path.starts_with(&root));
            forward_history_on_unmount
                .borrow_mut()
                .retain(|path| !path.starts_with(&root));
            let current = location_on_unmount
                .upgrade()
                .and_then(|location| location.borrow().clone());
            if current.is_some_and(|path| path.starts_with(&root))
                && let Some(refresh) = refresh_files_on_unmount
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
            {
                history_navigation_on_unmount.set(true);
                refresh(home_on_unmount.clone());
                history_navigation_on_unmount.set(false);
            }
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_mount_changed(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_drive_connected(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_drive_disconnected(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_volume_added(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_volume_removed(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });

    let refresh_devices_weak = Rc::downgrade(&files_devices_refresh_slot);
    files_volume_monitor.connect_volume_changed(move |_, _| {
        if let Some(refresh) = refresh_devices_weak
            .upgrade()
            .and_then(|slot| slot.borrow().as_ref().cloned())
        {
            refresh();
        }
    });
    let volume_monitor_keepalive = files_volume_monitor.clone();
    let devices_slot_keepalive = Rc::clone(&files_devices_refresh_slot);
    files_refresh_button.connect_clicked(move |_| {
        let refresh = { refresh_button_slot.borrow().as_ref().cloned() };
        let location = { refresh_button_location.borrow().clone() };
        if let Some(refresh) = refresh {
            refresh(location);
        }
        let _ = &volume_monitor_keepalive;
        let _ = &devices_slot_keepalive;
    });

    let remove_window = window.clone();
    let remove_config = Rc::clone(&config_state);
    let remove_config_path = config_path.clone();
    let remove_monitor = Rc::clone(&library_monitor);
    let remove_worker = Rc::clone(&database_worker);
    let remove_tracks = track_model.clone();
    let remove_track_state = Rc::clone(&track_state);
    let remove_albums = album_pager.clone();
    let remove_artists = artist_pager.clone();
    let remove_genres = genre_pager.clone();
    let remove_playlists = playlist_model.clone();
    let remove_favorites = favorites_pager.clone();
    let remove_summary = library_folders_row.clone();
    let remove_rows = library_folders_list.clone();
    let remove_slot = Rc::clone(&remove_music_folder_callback);
    let remove_refresh_slot = Rc::clone(&files_refresh_slot);
    let remove_toasts = toast_manager.clone();

    let remove_action: Rc<dyn Fn(PathBuf)> = Rc::new(move |folder| {
        let config = Rc::clone(&remove_config);
        let config_path = remove_config_path.clone();
        let monitor = Rc::clone(&remove_monitor);
        let worker = Rc::clone(&remove_worker);
        let tracks = remove_tracks.clone();
        let track_state = Rc::clone(&remove_track_state);
        let albums = remove_albums.clone();
        let artists = remove_artists.clone();
        let genres = remove_genres.clone();
        let playlists = remove_playlists.clone();
        let favorites_after = remove_favorites.clone();
        let summary = remove_summary.clone();
        let rows = remove_rows.clone();
        let remove_slot = Rc::clone(&remove_slot);
        let refresh_slot = Rc::clone(&remove_refresh_slot);
        let toasts = remove_toasts.clone();
        let description = "Remove this folder from the Neyva library? Its indexed tracks will disappear from Neyva, but the original music files will not be deleted.";

        confirm_library_action(
            &remove_window,
            "Remove Music Folder",
            description,
            "Remove Folder",
            move || {
                let (previous_folders, folders) = {
                    let mut config = config.borrow_mut();
                    let previous = config.library.music_folders.clone();
                    config.library.music_folders.retain(|path| path != &folder);
                    if config.library.music_folders == previous {
                        return;
                    }
                    if let Err(error) = config.save(&config_path) {
                        config.library.music_folders = previous;
                        tracing::warn!(%error, "Could not save music folder removal");
                        toasts.add_toast(adw::Toast::new("Couldn't remove folder"));
                        return;
                    }
                    (previous, config.library.music_folders.clone())
                };

                summary.set_subtitle(&music_folder_summary(&folders));
                rebuild_music_folder_rows(&rows, &folders, &remove_slot);
                let receiver = match monitor.update_roots(folders.clone()) {
                    Ok(receiver) => receiver,
                    Err(error) => {
                        {
                            let mut config = config.borrow_mut();
                            config.library.music_folders = previous_folders;
                            if let Err(save_error) = config.save(&config_path) {
                                tracing::warn!(%save_error, "Could not restore music folder settings");
                            }
                        }
                        let restored = config.borrow().library.music_folders.clone();
                        summary.set_subtitle(&music_folder_summary(&restored));
                        rebuild_music_folder_rows(&rows, &restored, &remove_slot);
                        tracing::warn!(%error, "Could not update library monitor roots");
                        toasts.add_toast(adw::Toast::new("Couldn't remove folder"));
                        return;
                    }
                };

                let config_after = Rc::clone(&config);
                let path_after = config_path.clone();
                let monitor_after = Rc::clone(&monitor);
                let worker_after = Rc::clone(&worker);
                let tracks_after = tracks.clone();
                let track_state_after = Rc::clone(&track_state);
                let albums_after = albums.clone();
                let artists_after = artists.clone();
                let genres_after = genres.clone();
                let playlists_after = playlists.clone();
                let favorites_after = favorites_after.clone();
                let summary_after = summary.clone();
                let rows_after = rows.clone();
                let remove_slot_after = Rc::clone(&remove_slot);
                let refresh_slot_after = Rc::clone(&refresh_slot);
                let toasts_after = toasts.clone();
                receive_result(receiver, move |result| match result {
                    Ok(removed_tracks) => {
                        let folders = config_after.borrow().library.music_folders.clone();
                        summary_after.set_subtitle(&music_folder_summary(&folders));
                        rebuild_music_folder_rows(&rows_after, &folders, &remove_slot_after);
                        refresh_all_library_views(
                            &worker_after,
                            LibraryViewModels {
                                track_model: &tracks_after,
                                track_state: &track_state_after,
                                album_pager: &albums_after,
                                artist_pager: &artists_after,
                                genre_pager: &genres_after,
                                playlist_model: &playlists_after,
                                favorites_pager: &favorites_after,
                            },
                        );
                        if let Some(refresh) = refresh_slot_after.borrow().as_ref() {
                            refresh(None);
                        }
                        tracing::info!(
                            removed = removed_tracks,
                            "Music folder removed from library"
                        );
                        toasts_after.add_toast(adw::Toast::new(&format!(
                            "Folder removed · {removed_tracks} tracks removed"
                        )));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Could not remove indexed music folder");
                        {
                            let mut config = config_after.borrow_mut();
                            config.library.music_folders = previous_folders;
                            if let Err(save_error) = config.save(&path_after) {
                                tracing::warn!(%save_error, "Could not restore music folder settings");
                            }
                        }
                        let restored = config_after.borrow().library.music_folders.clone();
                        summary_after.set_subtitle(&music_folder_summary(&restored));
                        rebuild_music_folder_rows(&rows_after, &restored, &remove_slot_after);
                        match monitor_after.update_roots(restored) {
                            Ok(_) => {}
                            Err(update_error) => {
                                tracing::warn!(%update_error, "Could not restore library monitor roots");
                            }
                        }
                        if let Some(refresh) = refresh_slot_after.borrow().as_ref() {
                            refresh(None);
                        }
                        refresh_all_library_views(
                            &worker_after,
                            LibraryViewModels {
                                track_model: &tracks_after,
                                track_state: &track_state_after,
                                album_pager: &albums_after,
                                artist_pager: &artists_after,
                                genre_pager: &genres_after,
                                playlist_model: &playlists_after,
                                favorites_pager: &favorites_after,
                            },
                        );
                        toasts_after.add_toast(adw::Toast::new("Couldn't remove indexed tracks"));
                    }
                });
            },
        );
    });
    *remove_music_folder_callback.borrow_mut() = Some(Rc::clone(&remove_action));
    let current_folders = config_state.borrow().library.music_folders.clone();
    rebuild_music_folder_rows(
        &library_folders_list,
        &current_folders,
        &remove_music_folder_callback,
    );

    let navigation_controller_weak = Rc::downgrade(&navigation_controller);
    let navigation_changed: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(navigation) = navigation_controller_weak.upgrade() {
            navigation.schedule_record();
        }
    });
    let page_count_subtitles = LibraryCountSubtitles {
        favorites: find_page_heading_subtitle(&favorites_page)
            .expect("Favorites page should contain a subtitle label"),
        tracks: find_page_heading_subtitle(&track_page)
            .expect("All tracks page should contain a subtitle label"),
        albums: find_page_heading_subtitle(&album_page)
            .expect("Albums page should contain a subtitle label"),
        artists: find_page_heading_subtitle(&artist_page)
            .expect("Artists page should contain a subtitle label"),
        genres: find_page_heading_subtitle(&genre_page)
            .expect("Genres page should contain a subtitle label"),
    };
    let context_services = ContextMenuServices {
        window: window.downgrade(),
        worker: Rc::clone(&database_worker),
        engine: Rc::clone(&audio_engine),
        config_state: Rc::clone(&config_state),
        config_path: config_path.clone(),
        library_monitor: Rc::clone(&library_monitor),
        page_count_subtitles: page_count_subtitles.clone(),
        track_model: track_model.clone(),
        track_state: Rc::clone(&track_state),
        album_model: album_model.clone(),
        artist_model: artist_model.clone(),
        genre_model: genre_model.clone(),
        album_pager: album_pager.clone(),
        artist_pager: artist_pager.clone(),
        genre_pager: genre_pager.clone(),
        playlist_model: playlist_model.clone(),
        playlist_detail_model: playlist_detail_model.clone(),
        playlist_detail_pager: playlist_detail_pager.clone(),
        playlist_detail_id: Rc::clone(&playlist_detail_id),
        playlist_detail_title: playlist_detail_title.downgrade(),
        playlist_navigation_stack: playlist_navigation_stack.downgrade(),
        album_navigation_stack: album_navigation_stack.downgrade(),
        artist_navigation_stack: artist_navigation_stack.downgrade(),
        genre_navigation_stack: genre_navigation_stack.downgrade(),
        album_detail_title: album_detail_title.downgrade(),
        album_detail_subtitle: album_detail_subtitle.downgrade(),
        artist_detail_title: artist_detail_title.downgrade(),
        artist_detail_subtitle: artist_detail_subtitle.downgrade(),
        genre_detail_title: genre_detail_title.downgrade(),
        genre_detail_subtitle: genre_detail_subtitle.downgrade(),
        album_detail_pager: album_detail_pager.clone(),
        artist_detail_pager: artist_detail_pager.clone(),
        genre_detail_pager: genre_detail_pager.clone(),
        favorites_pager: favorites_pager.clone(),
        favorites_id: Rc::clone(&favorites_id),
        files_refresh_slot: Rc::clone(&files_refresh_slot),
        files_current_location: Rc::clone(&files_current_location),
        library_folders_row: library_folders_row.downgrade(),
        library_folders_list: library_folders_list.downgrade(),
        remove_music_folder_callback: Rc::downgrade(&remove_music_folder_callback),
        queue_duration_request: Rc::clone(&queue_duration_request),
        toast_manager: toast_manager.clone(),
        stack: stack.downgrade(),
        content_stack: content_stack.downgrade(),
        split: split.downgrade(),
        lyrics_scroll: lyrics_scroll.downgrade(),
        navigation_changed: Rc::clone(&navigation_changed),
    };
    *track_row_services.borrow_mut() = Some(context_services.clone());
    context_services.refresh_library_views();
    context_services.refresh_files();

    let open_services = context_services.clone();
    *open_files_handler.borrow_mut() = Some(Rc::new(move |paths| {
        open_services.handle_external_files(paths, false);
    }));

    let drop_services = context_services.clone();
    let drop_target = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY,
    );
    drop_target.connect_drop(move |_, value, _, _| {
        let Ok(file_list) = value.get::<gtk::gdk::FileList>() else {
            return false;
        };
        let paths = file_list
            .files()
            .into_iter()
            .filter_map(|file| file.path())
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return false;
        }
        drop_services.handle_external_files(paths, true);
        true
    });
    window.add_controller(drop_target);

    *context_menu_slot.borrow_mut() = Some(Rc::new(move |target, anchor, x, y| {
        context_services.show_target(target, anchor, x, y);
    }));

    let cache_window = window.clone();
    let cache_toasts = toast_manager.clone();
    let cache_row = clear_cache_row.clone();
    let cache_artwork_loader = Rc::clone(&artwork_loader);
    let cache_artist_artwork_loader = Rc::clone(&artist_artwork_loader);
    clear_cache_button.connect_clicked(move |_| {
        let size = match crate::cache::cache_size() {
            Ok(size) => size,
            Err(error) => {
                tracing::warn!(%error, "Could not calculate Neyva cache size");
                cache_toasts.add_toast(adw::Toast::new("Couldn't read cache size"));
                return;
            }
        };
        let description = format!(
            "Remove {} of downloaded artwork and temporary metadata, and reset in-memory caches? Your music files, playlists and settings will remain untouched.",
            format_cache_size(size)
        );
        let row = cache_row.clone();
        let toasts = cache_toasts.clone();
        let artwork_loader = Rc::clone(&cache_artwork_loader);
        let artist_artwork_loader = Rc::clone(&cache_artist_artwork_loader);
        confirm_library_action(
            &cache_window,
            "Clear Cache?",
            &description,
            "Clear Cache",
            move || {
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                let worker = std::thread::Builder::new()
                    .name("neyva-clear-cache".to_owned())
                    .spawn(move || {
                        let result = crate::cache::clear_cache().map_err(|error| format!("{error:#}"));
                        let _ = sender.send(result);
                    });
                if let Err(error) = worker {
                    tracing::warn!(%error, "Could not start cache cleanup");
                    toasts.add_toast(adw::Toast::new("Couldn't clear cache"));
                    return;
                }
                receive_result(receiver, move |result| match result {
                    Ok(bytes_removed) => {
                        artwork_loader.borrow_mut().clear_memory_cache();
                        artist_artwork_loader.borrow_mut().clear_memory_cache();
                        row.set_subtitle(&format!(
                            "Cache cleared · {} freed",
                            format_cache_size(bytes_removed)
                        ));
                        toasts.add_toast(adw::Toast::new(&format!(
                            "Cache cleared · {} freed",
                            format_cache_size(bytes_removed)
                        )));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Could not clear Neyva's cache");
                        row.set_subtitle("Some cached files could not be removed.");
                        toasts.add_toast(adw::Toast::new("Couldn't remove all cache files"));
                    }
                });
            },
        );
    });

    let clear_window = window.clone();
    let clear_config = Rc::clone(&config_state);
    let clear_config_path = config_path.clone();
    let clear_monitor = Rc::clone(&library_monitor);
    let clear_worker = Rc::clone(&database_worker);
    let clear_tracks = track_model.clone();
    let clear_track_state = Rc::clone(&track_state);
    let clear_albums = album_pager.clone();
    let clear_artists = artist_pager.clone();
    let clear_genres = genre_pager.clone();
    let clear_playlists = playlist_model.clone();
    let clear_favorites = favorites_pager.clone();
    let clear_summary = library_folders_row.clone();
    let clear_rows = library_folders_list.clone();
    let clear_remove_slot = Rc::clone(&remove_music_folder_callback);
    let clear_refresh_slot = Rc::clone(&files_refresh_slot);
    let clear_toasts = toast_manager.clone();
    clear_library_button.connect_clicked(move |_| {
        let config = Rc::clone(&clear_config);
        let config_path = clear_config_path.clone();
        let monitor = Rc::clone(&clear_monitor);
        let worker = Rc::clone(&clear_worker);
        let tracks = clear_tracks.clone();
        let track_state = Rc::clone(&clear_track_state);
        let albums = clear_albums.clone();
        let artists = clear_artists.clone();
        let genres = clear_genres.clone();
        let playlists = clear_playlists.clone();
        let favorites_after = clear_favorites.clone();
        let summary = clear_summary.clone();
        let rows = clear_rows.clone();
        let remove_slot = Rc::clone(&clear_remove_slot);
        let refresh_slot = Rc::clone(&clear_refresh_slot);
        let toasts = clear_toasts.clone();

        confirm_library_action(
            &clear_window,
            "Clear Neyva Library",
            "Remove every indexed track and all configured music folders from Neyva? Original music files will stay on disk. Playlist names will remain, but their tracks will be removed.",
            "Clear Library",
            move || {
                let previous_folders = {
                    let mut config = config.borrow_mut();
                    let previous = config.library.music_folders.clone();
                    config.library.music_folders.clear();
                    if let Err(error) = config.save(&config_path) {
                        config.library.music_folders = previous;
                        tracing::warn!(%error, "Could not save library clear");
                        toasts.add_toast(adw::Toast::new("Couldn't clear Library"));
                        return;
                    }
                    previous
                };

                summary.set_subtitle(&music_folder_summary(&[]));
                rebuild_music_folder_rows(&rows, &[], &remove_slot);
                let receiver = match monitor.clear_library() {
                    Ok(receiver) => receiver,
                    Err(error) => {
                        {
                            let mut config = config.borrow_mut();
                            config.library.music_folders = previous_folders;
                            if let Err(save_error) = config.save(&config_path) {
                                tracing::warn!(%save_error, "Could not restore library folders");
                            }
                        }
                        let restored = config.borrow().library.music_folders.clone();
                        summary.set_subtitle(&music_folder_summary(&restored));
                        rebuild_music_folder_rows(&rows, &restored, &remove_slot);
                        tracing::warn!(%error, "Could not clear indexed library");
                        toasts.add_toast(adw::Toast::new("Couldn't clear Library"));
                        return;
                    }
                };

                let config_after = Rc::clone(&config);
                let path_after = config_path.clone();
                let monitor_after = Rc::clone(&monitor);
                let worker_after = Rc::clone(&worker);
                let tracks_after = tracks.clone();
                let track_state_after = Rc::clone(&track_state);
                let albums_after = albums.clone();
                let artists_after = artists.clone();
                let genres_after = genres.clone();
                let playlists_after = playlists.clone();
                let favorites_after = favorites_after.clone();
                let summary_after = summary.clone();
                let rows_after = rows.clone();
                let remove_slot_after = Rc::clone(&remove_slot);
                let refresh_slot_after = Rc::clone(&refresh_slot);
                let toasts_after = toasts.clone();
                receive_result(receiver, move |result| match result {
                    Ok(removed_tracks) => {
                        let folders = config_after.borrow().library.music_folders.clone();
                        summary_after.set_subtitle(&music_folder_summary(&folders));
                        rebuild_music_folder_rows(&rows_after, &folders, &remove_slot_after);
                        refresh_all_library_views(
                            &worker_after,
                            LibraryViewModels {
                                track_model: &tracks_after,
                                track_state: &track_state_after,
                                album_pager: &albums_after,
                                artist_pager: &artists_after,
                                genre_pager: &genres_after,
                                playlist_model: &playlists_after,
                                favorites_pager: &favorites_after,
                            },
                        );
                        if let Some(refresh) = refresh_slot_after.borrow().as_ref() {
                            refresh(None);
                        }
                        toasts_after.add_toast(adw::Toast::new(&format!(
                            "Library cleared · {removed_tracks} tracks removed"
                        )));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Could not clear indexed library");
                        {
                            let mut config = config_after.borrow_mut();
                            config.library.music_folders = previous_folders;
                            if let Err(save_error) = config.save(&path_after) {
                                tracing::warn!(%save_error, "Could not restore library folders");
                            }
                        }
                        let restored = config_after.borrow().library.music_folders.clone();
                        summary_after.set_subtitle(&music_folder_summary(&restored));
                        rebuild_music_folder_rows(&rows_after, &restored, &remove_slot_after);
                        match monitor_after.update_roots(restored) {
                            Ok(_) => {}
                            Err(update_error) => {
                                tracing::warn!(%update_error, "Could not restore library monitor roots");
                            }
                        }
                        if let Some(refresh) = refresh_slot_after.borrow().as_ref() {
                            refresh(None);
                        }
                        refresh_all_library_views(
                            &worker_after,
                            LibraryViewModels {
                                track_model: &tracks_after,
                                track_state: &track_state_after,
                                album_pager: &albums_after,
                                artist_pager: &artists_after,
                                genre_pager: &genres_after,
                                playlist_model: &playlists_after,
                                favorites_pager: &favorites_after,
                            },
                        );
                        toasts_after.add_toast(adw::Toast::new("Couldn't clear Library"));
                    }
                });
            },
        );
    });

    let playlist_window = window.clone();
    let playlist_create_worker = Rc::clone(&database_worker);
    let playlist_model_for_create = playlist_model.clone();
    let playlist_toasts = toast_manager.clone();
    new_playlist.connect_clicked(move |_| {
        let dialog = adw::Dialog::new();
        dialog.set_title("New playlist");
        dialog.set_content_width(380);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
        body.set_margin_top(24);
        body.set_margin_bottom(24);
        body.set_margin_start(24);
        body.set_margin_end(24);

        let entry = gtk::Entry::new();
        entry.set_placeholder_text(Some("Playlist name"));
        entry.set_activates_default(true);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let create = gtk::Button::with_label("Create");
        create.add_css_class("suggested-action");
        actions.append(&cancel);
        actions.append(&create);

        body.append(&entry);
        body.append(&actions);
        dialog.set_child(Some(&body));
        dialog.set_default_widget(Some(&create));
        dialog.set_focus(Some(&entry));

        let dialog_for_cancel = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog_for_cancel.close();
        });

        let worker = Rc::clone(&playlist_create_worker);
        let model = playlist_model_for_create.clone();
        let dialog_window = dialog.clone();
        let toasts = playlist_toasts.clone();
        create.connect_clicked(move |_| {
            let name = entry.text().trim().to_owned();
            if name.is_empty() {
                entry.add_css_class("error");
                return;
            }
            entry.remove_css_class("error");

            let receiver = match worker.submit(move |database| database.create_playlist(&name)) {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(%error, "Could not schedule playlist creation");
                    entry.add_css_class("error");
                    return;
                }
            };
            let worker = Rc::clone(&worker);
            let model = model.clone();
            let dialog_window = dialog_window.clone();
            let toasts = toasts.clone();
            let entry = entry.clone();
            receive_result(receiver, move |result| match result {
                Ok(_) => {
                    tracing::info!(action = "create", changed = true, "Playlist updated");
                    if let Err(error) = refresh_playlists(&worker, &model) {
                        tracing::warn!(%error, "Could not schedule playlist refresh");
                    }
                    dialog_window.close();
                    toasts.add_toast(adw::Toast::new("Playlist created"));
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not create playlist");
                    entry.add_css_class("error");
                }
            });
        });
        dialog.present(Some(&playlist_window));
    });

    let pending_seek = Rc::new(RefCell::new(
        None::<(Option<PathBuf>, Duration, Instant, bool)>,
    ));
    let playback_requested = Rc::new(Cell::new(None::<(PlaybackStatus, Instant)>));

    let playback_engine = Rc::clone(&audio_engine);
    let playback_worker = Rc::clone(&database_worker);
    let playback_toasts = toast_manager.clone();
    let playback_button_feedback = play_button.clone();
    let requested_for_button = Rc::clone(&playback_requested);
    play_button.connect_clicked(move |_| {
        let snapshot = match playback_engine.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "Could not read playback state");
                return;
            }
        };

        let requested_status = requested_for_button
            .get()
            .map_or(snapshot.status, |(status, _)| status);
        let action = if requested_status == PlaybackStatus::Playing {
            "pause"
        } else {
            "play"
        };
        tracing::debug!(
            action,
            queue_len = snapshot.queue_len,
            queue_index = ?snapshot.queue_index,
            current_track = ?snapshot.current_track,
            "Playback dock action requested"
        );

        if requested_status == PlaybackStatus::Playing {
            match playback_engine.pause() {
                Ok(()) => {
                    requested_for_button.set(Some((PlaybackStatus::Paused, Instant::now())));
                    set_play_button_state(&playback_button_feedback, false);
                }
                Err(error) => {
                    requested_for_button.set(None);
                    tracing::warn!(%error, "Playback command failed");
                    playback_toasts.add_toast(adw::Toast::new("Playback failed"));
                }
            }
            return;
        }

        if snapshot.queue_len == 0 {
            let engine = Rc::clone(&playback_engine);
            let toasts = playback_toasts.clone();
            let button = playback_button_feedback.clone();
            let requested = Rc::clone(&requested_for_button);
            let receiver = match playback_worker.submit(|database| database.search_tracks("", 1, 0))
            {
                Ok(receiver) => receiver,
                Err(error) => {
                    tracing::warn!(%error, "Could not schedule the first library track query");
                    playback_toasts.add_toast(adw::Toast::new("Library is busy. Try again."));
                    return;
                }
            };
            requested_for_button.set(Some((PlaybackStatus::Playing, Instant::now())));
            set_play_button_state(&playback_button_feedback, true);
            receive_result(receiver, move |result| match result {
                Ok(mut tracks) => {
                    let Some(track) = tracks.pop() else {
                        requested.set(None);
                        set_play_button_state(&button, false);
                        toasts.add_toast(adw::Toast::new("Library is empty. Add a music folder."));
                        return;
                    };
                    match engine.play_track(path_from_database_key(&track.file_path)) {
                        Ok(()) => {
                            requested.set(Some((PlaybackStatus::Playing, Instant::now())));
                            set_play_button_state(&button, true);
                        }
                        Err(error) => {
                            requested.set(None);
                            set_play_button_state(&button, false);
                            tracing::warn!(%error, "Could not start playback");
                            toasts.add_toast(adw::Toast::new("Playback failed"));
                        }
                    }
                }
                Err(error) => {
                    requested.set(None);
                    set_play_button_state(&button, false);
                    tracing::warn!(%error, "Could not load the first library track");
                    toasts.add_toast(adw::Toast::new("Couldn't read Library"));
                }
            });
            return;
        }

        match playback_engine.play() {
            Ok(()) => {
                requested_for_button.set(Some((PlaybackStatus::Playing, Instant::now())));
                set_play_button_state(&playback_button_feedback, true);
            }
            Err(error) => {
                requested_for_button.set(None);
                tracing::warn!(%error, "Playback command failed");
                playback_toasts.add_toast(adw::Toast::new("Playback failed"));
            }
        }
    });

    let previous_engine = Rc::clone(&audio_engine);
    let previous_pending_seek = Rc::clone(&pending_seek);
    let previous_snapshot_engine = Rc::clone(&audio_engine);
    let previous_toasts = toast_manager.clone();
    previous_button.connect_clicked(move |_| {
        let _ = previous_pending_seek.borrow_mut().take();
        let snapshot = previous_snapshot_engine.snapshot().ok();
        tracing::debug!(
            action = "previous",
            queue_index = ?snapshot.as_ref().and_then(|snapshot| snapshot.queue_index),
            "Playback dock action requested"
        );
        if let Err(error) = previous_engine.previous() {
            tracing::warn!(%error, "Could not move to the previous track");
            previous_toasts.add_toast(adw::Toast::new("Couldn't go to previous track"));
        }
    });

    let next_engine = Rc::clone(&audio_engine);
    let next_pending_seek = Rc::clone(&pending_seek);
    let next_snapshot_engine = Rc::clone(&audio_engine);
    let next_toasts = toast_manager.clone();
    next_button.connect_clicked(move |_| {
        let _ = next_pending_seek.borrow_mut().take();
        let snapshot = next_snapshot_engine.snapshot().ok();
        tracing::debug!(
            action = "next",
            queue_index = ?snapshot.as_ref().and_then(|snapshot| snapshot.queue_index),
            "Playback dock action requested"
        );
        if let Err(error) = next_engine.next() {
            tracing::warn!(%error, "Could not move to the next track");
            next_toasts.add_toast(adw::Toast::new("Couldn't go to next track"));
        }
    });

    let volume_sync_guard = Rc::new(Cell::new(false));
    let volume_engine = Rc::clone(&audio_engine);
    let volume_icon_for_change = volume_icon.clone();
    let volume_preferences_for_player = audio_preferences_volume.clone();
    let volume_config_for_player = Rc::clone(&config_state);
    let volume_path_for_player = config_path.clone();
    let volume_status_for_player = audio_settings_status.clone();
    let volume_guard_for_player = Rc::clone(&volume_sync_guard);
    let native_pcm_for_player_volume = native_pcm_switch.clone();
    volume.connect_value_changed(move |volume| {
        if volume_guard_for_player.get() || native_pcm_for_player_volume.is_active() {
            return;
        }
        volume_guard_for_player.set(true);
        let value = volume.value();
        volume_icon_for_change.set_icon_name(Some(volume_icon_name(value)));
        volume_preferences_for_player.set_value(value * 100.0);
        let previous = volume_config_for_player.borrow().audio.volume;
        if let Err(error) = update_playback_volume(
            &volume_engine,
            &volume_config_for_player,
            &volume_path_for_player,
            value as f32,
        ) {
            tracing::warn!(%error, "Could not update playback volume");
            volume_status_for_player
                .set_subtitle("Could not apply or save playback volume.");
            volume.set_value(previous as f64);
            volume_preferences_for_player.set_value(previous as f64 * 100.0);
            volume_icon_for_change.set_icon_name(Some(volume_icon_name(previous as f64)));
        } else {
            volume_status_for_player.set_subtitle(
                "Restart Neyva after changing the backend, device or Native PCM mode. Volume changes apply immediately.",
            );
        }
        volume_guard_for_player.set(false);
    });

    let volume_engine_for_preferences = Rc::clone(&audio_engine);
    let volume_config_for_preferences = Rc::clone(&config_state);
    let volume_path_for_preferences = config_path.clone();
    let volume_status_for_preferences = audio_settings_status.clone();
    let volume_player_for_preferences = volume.clone();
    let volume_icon_for_preferences = volume_icon.clone();
    let volume_guard_for_preferences = Rc::clone(&volume_sync_guard);
    let native_pcm_for_preferences_volume = native_pcm_switch.clone();
    audio_preferences_volume.connect_value_changed(move |scale| {
        if volume_guard_for_preferences.get() || native_pcm_for_preferences_volume.is_active() {
            return;
        }
        volume_guard_for_preferences.set(true);
        let value = scale.value() / 100.0;
        volume_player_for_preferences.set_value(value);
        volume_icon_for_preferences.set_icon_name(Some(volume_icon_name(value)));
        let previous = volume_config_for_preferences.borrow().audio.volume;
        if let Err(error) = update_playback_volume(
            &volume_engine_for_preferences,
            &volume_config_for_preferences,
            &volume_path_for_preferences,
            value as f32,
        ) {
            tracing::warn!(%error, "Could not update playback volume");
            volume_status_for_preferences
                .set_subtitle("Could not apply or save playback volume.");
            scale.set_value(previous as f64 * 100.0);
            volume_player_for_preferences.set_value(previous as f64);
            volume_icon_for_preferences.set_icon_name(Some(volume_icon_name(previous as f64)));
        } else {
            volume_status_for_preferences.set_subtitle(
                "Restart Neyva after changing the backend, device or Native PCM mode. Volume changes apply immediately.",
            );
        }
        volume_guard_for_preferences.set(false);
    });

    let seek_engine = Rc::clone(&audio_engine);
    let seek_pending = Rc::clone(&pending_seek);
    let seek_display = Rc::clone(&waveform_display);
    let seek_waveform = waveform.clone();
    let seek_preview: Rc<dyn Fn(f64)> = Rc::new(move |ratio| {
        let ratio = ratio.clamp(0.0, 1.0);
        let Ok(snapshot) = seek_engine.snapshot() else {
            return;
        };
        let Some(duration) = snapshot.duration else {
            return;
        };
        let position = Duration::from_secs_f64(duration.as_secs_f64() * ratio);
        seek_display.borrow_mut().position = ratio;
        seek_waveform.queue_draw();
        *seek_pending.borrow_mut() =
            Some((snapshot.current_track, position, Instant::now(), false));
    });
    let seek_engine_for_commit = Rc::clone(&audio_engine);
    let seek_pending_for_commit = Rc::clone(&pending_seek);
    let seek_commit: Rc<dyn Fn(&'static str)> = Rc::new(move |source| {
        let Some((track, position, _, committed)) = seek_pending_for_commit.borrow().clone() else {
            return;
        };
        if committed {
            return;
        }
        let still_selected = seek_engine_for_commit
            .snapshot()
            .is_ok_and(|snapshot| snapshot.current_track == track);
        if !still_selected {
            seek_pending_for_commit.borrow_mut().take();
            return;
        }
        tracing::debug!(
            action = "seek",
            source,
            target_ms = position.as_millis() as u64,
            "Playback dock action requested"
        );
        match seek_engine_for_commit.seek(position) {
            Ok(()) => {
                if let Some((_, _, requested_at, committed)) =
                    seek_pending_for_commit.borrow_mut().as_mut()
                {
                    *requested_at = Instant::now();
                    *committed = true;
                }
            }
            Err(error) => {
                seek_pending_for_commit.borrow_mut().take();
                tracing::warn!(%error, "Could not seek within the current track");
            }
        }
    });

    let seek_dragged = Rc::new(Cell::new(false));
    let click_seek = gtk::GestureClick::new();
    click_seek.set_button(1);
    let click_seek_dragged = Rc::clone(&seek_dragged);
    click_seek.connect_pressed(move |_, _, _, _| {
        click_seek_dragged.set(false);
    });
    let click_seek_preview = Rc::clone(&seek_preview);
    let click_seek_commit = Rc::clone(&seek_commit);
    let click_seek_waveform = waveform.clone();
    let click_seek_dragged = Rc::clone(&seek_dragged);
    click_seek.connect_released(move |_, _, x, _| {
        if click_seek_dragged.get() {
            return;
        }
        let width = click_seek_waveform.width();
        if width > 0 {
            click_seek_preview(x / f64::from(width));
            click_seek_commit("click");
        }
    });
    let drag_seek_click = click_seek.clone();
    waveform.add_controller(click_seek);

    let drag_seek = gtk::GestureDrag::new();
    drag_seek.set_button(1);
    let drag_seek_preview = Rc::clone(&seek_preview);
    let drag_seek_waveform = waveform.clone();
    let drag_seek_dragged = Rc::clone(&seek_dragged);
    drag_seek.connect_drag_begin(move |gesture, start_x, _| {
        drag_seek_dragged.set(true);
        drag_seek_click.set_state(gtk::EventSequenceState::Denied);
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let width = drag_seek_waveform.width();
        if width > 0 {
            drag_seek_preview(start_x / f64::from(width));
        }
    });
    let drag_seek_preview = Rc::clone(&seek_preview);
    let drag_seek_waveform = waveform.clone();
    drag_seek.connect_drag_update(move |gesture, offset_x, _| {
        let Some((start_x, _)) = gesture.start_point() else {
            return;
        };
        let width = drag_seek_waveform.width();
        if width > 0 {
            drag_seek_preview((start_x + offset_x) / f64::from(width));
        }
    });
    let drag_seek_preview = Rc::clone(&seek_preview);
    let drag_seek_commit = Rc::clone(&seek_commit);
    let drag_seek_waveform = waveform.clone();
    drag_seek.connect_drag_end(move |gesture, offset_x, _| {
        let Some((start_x, _)) = gesture.start_point() else {
            return;
        };
        let width = drag_seek_waveform.width();
        if width > 0 {
            drag_seek_preview((start_x + offset_x) / f64::from(width));
            drag_seek_commit("drag");
        }
    });
    waveform.add_controller(drag_seek);

    let status_worker = Rc::clone(&database_worker);
    let refresh_track_model = track_model.clone();
    let refresh_track_state = Rc::clone(&track_state);
    let refresh_album_pager = album_pager.clone();
    let refresh_artist_pager = artist_pager.clone();
    let refresh_genre_pager = genre_pager.clone();
    let refresh_playlist_model = playlist_model.clone();
    let previous_counts = Rc::new(RefCell::new(None));
    let status_in_flight = Rc::new(Cell::new(false));
    gtk::glib::timeout_add_local(Duration::from_secs(2), move || {
        if !status_in_flight.get() {
            status_in_flight.set(true);
            match status_worker.submit(|database| database.library_counts()) {
                Ok(receiver) => {
                    let status_in_flight = Rc::clone(&status_in_flight);
                    let previous_counts = Rc::clone(&previous_counts);
                    let worker = Rc::clone(&status_worker);
                    let track_model = refresh_track_model.clone();
                    let track_state = Rc::clone(&refresh_track_state);
                    let album_pager = refresh_album_pager.clone();
                    let artist_pager = refresh_artist_pager.clone();
                    let genre_pager = refresh_genre_pager.clone();
                    let playlist_model = refresh_playlist_model.clone();
                    receive_result(receiver, move |result| {
                        status_in_flight.set(false);
                        match result {
                            Ok(counts) => {
                                let changed = *previous_counts.borrow() != Some(counts);
                                *previous_counts.borrow_mut() = Some(counts);
                                if changed {
                                    let query = track_state.borrow().query.clone();
                                    if let Err(error) = refresh_tracks(
                                        &worker,
                                        &track_model,
                                        &track_state,
                                        &query,
                                        false,
                                    ) {
                                        tracing::warn!(%error, "Could not schedule track refresh");
                                    }
                                    album_pager.refresh();
                                    artist_pager.refresh();
                                    genre_pager.refresh();
                                    if let Err(error) = refresh_playlists(&worker, &playlist_model)
                                    {
                                        tracing::warn!(
                                            %error,
                                            "Could not schedule playlist refresh"
                                        );
                                    }
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "Could not refresh library statistics")
                            }
                        }
                    });
                }
                Err(error) => {
                    status_in_flight.set(false);
                    tracing::warn!(%error, "Could not schedule library statistics");
                }
            }
        }
        gtk::glib::ControlFlow::Continue
    });

    let artist_artwork_poll = Rc::clone(&artist_artwork_loader);
    gtk::glib::timeout_add_local(Duration::from_millis(50), move || {
        artist_artwork_poll.borrow_mut().poll();
        gtk::glib::ControlFlow::Continue
    });

    let playback_engine = Rc::clone(&audio_engine);
    let playback_dock_title = player_title.clone();
    let playback_dock_artist = player_artist.clone();
    let playback_output_status = output_status.clone();
    let playback_output_status_dialog_content = output_status_dialog_content.clone();
    let playback_hardware_volume_status = hardware_volume_status_label.clone();
    let playback_audio_format = audio_format.clone();
    let playback_audio_format_dialog_content = audio_format_dialog_content.clone();
    let playback_toasts_for_updates = toast_manager.clone();
    let playback_navigation_stack = stack.clone();
    let playback_artwork = now_playing_artwork.clone();
    let playback_artwork_picture = now_playing_artwork_picture.clone();
    let playback_background = now_playing_background.clone();
    let playback_artwork_loader = Rc::clone(&artwork_loader);
    let playback_config_state = Rc::clone(&config_state);
    let playback_online_metadata_refresh_path = Rc::clone(&online_metadata_refresh_path);
    let playback_now_playing_title = now_playing_title.clone();
    let playback_now_playing_location = now_playing_location.clone();
    let playback_now_playing_artist = now_playing_artist.clone();
    let playback_now_playing_album = now_playing_album.clone();
    let playback_now_playing_artist_target = Rc::clone(&artist_link_target);
    let playback_now_playing_album_target = Rc::clone(&album_link_target);
    let playback_now_playing_generation = Arc::clone(&now_playing_generation);
    let playback_now_playing_sender = now_playing_sender.clone();
    let playback_now_playing_receiver = now_playing_receiver;
    let playback_database_file = database_file.to_path_buf();
    let playback_identification_worker = Rc::clone(&database_worker);
    let playback_identification_track_model = track_model.clone();
    let playback_identification_track_state = Rc::clone(&track_state);
    let playback_identification_album_pager = album_pager.clone();
    let playback_identification_artist_pager = artist_pager.clone();
    let playback_identification_genre_pager = genre_pager.clone();
    let playback_identification_playlist_model = playlist_model.clone();
    let playback_identification_favorites_pager = favorites_pager.clone();
    let playback_lyrics_list = lyrics_list.clone();
    let playback_lyrics_content = lyrics_content.clone();
    let playback_lyrics_status = lyrics_status.clone();
    let playback_lyrics_empty = lyrics_empty.clone();
    let playback_lyrics_scroll = lyrics_scroll.clone();
    let playback_lyrics_view = Rc::clone(&lyrics_view);
    let playback_visualizer_area = visualizer_area.clone();
    let playback_visualizer_levels = Rc::clone(&visualizer_levels);
    let visualizer_engine = Rc::clone(&audio_engine);
    let visualizer_levels_for_frame = Rc::clone(&visualizer_levels);
    let visualizer_widget = visualizer_area.clone();
    gtk::glib::timeout_add_local(Duration::from_millis(40), move || {
        let drawable = visualizer_widget.is_drawable();

        if drawable {
            let next_levels = visualizer_engine.visualizer_levels();
            let mut current_levels = visualizer_levels_for_frame.borrow_mut();
            let minimum_visible_change = 1.0_f32 / 255.0;
            let changed = current_levels
                .iter()
                .zip(next_levels.iter())
                .any(|(current, next)| (*current - *next).abs() >= minimum_visible_change);
            if changed {
                current_levels.copy_from_slice(&next_levels);
                visualizer_widget.queue_draw();
            }
        }

        gtk::glib::ControlFlow::Continue
    });
    let playback_button = play_button.clone();
    let playback_shuffle = shuffle_button.clone();
    let playback_repeat = repeat_button.clone();
    let playback_mode_guard = Rc::clone(&mode_update_guard);
    let shuffle_pending_for_display = Rc::clone(&pending_shuffle);
    let repeat_pending_for_display = Rc::clone(&pending_repeat);
    let repeat_mode_for_display = Rc::clone(&repeat_mode_state);
    let playback_waveform = waveform.clone();
    let waveform_display_for_playback = Rc::clone(&waveform_display);
    let waveform_sender_for_playback = waveform_sender.clone();
    let waveform_generation_for_playback = Arc::clone(&waveform_generation);
    let playback_elapsed = elapsed_label.clone();
    let playback_duration = duration_label.clone();
    let pending_seek_for_display = Rc::clone(&pending_seek);
    let requested_for_display = Rc::clone(&playback_requested);
    let mut last_status_text: Option<&'static str> = None;
    let mut last_output_status_details: Option<(AudioOutputStatus, String, Option<String>)> = None;
    let mut last_hardware_volume_status: Option<(&'static str, &'static str, &'static str)> = None;
    let mut last_playback_error: Option<String> = None;
    let mut last_button_playing: Option<bool> = None;
    let queue_model_for_playback = queue_model.clone();
    let queue_duration_paths_for_playback = Rc::clone(&queue_duration_paths);
    let queue_duration_cache_for_playback = Rc::clone(&queue_duration_cache);
    let queue_view_for_playback = queue_view.clone();
    let playback_highlight_views_for_playback = Rc::clone(&playback_highlight_views);
    let files_list_for_playback = files_list.downgrade();
    let files_visible_rows_for_playback = Rc::clone(&files_visible_rows);
    let files_queue_tracks_for_playback = Rc::clone(&files_queue_tracks);
    let database_worker_for_playback = Rc::clone(&database_worker);
    let mut last_queue_tracks = Vec::<PathBuf>::new();
    let mut waveform_track: Option<PathBuf> = None;
    let mut now_playing_track: Option<PathBuf> = None;
    let mut playback_artwork_binding: Option<(PathBuf, Option<ScannedTrack>)> = None;
    let mut last_duration: Option<Duration> = None;
    let mut last_elapsed: Option<u64> = None;
    let mut observed_track: Option<PathBuf> = None;
    let mut observed_position = Duration::ZERO;
    let mut observed_status = PlaybackStatus::Stopped;
    let mut position_anchor = Instant::now();
    gtk::glib::timeout_add_local(Duration::from_millis(16), move || {
        let Ok(snapshot) = playback_engine.snapshot() else {
            return gtk::glib::ControlFlow::Continue;
        };

        let queue_tracks = snapshot.queue_tracks.as_ref();
        let queue_tracks_changed = queue_tracks.as_slice() != last_queue_tracks.as_slice();
        if queue_tracks_changed {
            *queue_duration_paths_for_playback.borrow_mut() = queue_tracks.clone();
            *files_queue_tracks_for_playback.borrow_mut() = queue_tracks.iter().cloned().collect();
            for (view, _) in playback_highlight_views_for_playback.iter() {
                refresh_queue_action_states(view.upcast_ref(), queue_tracks);
            }
            if let Some(list) = files_list_for_playback.upgrade() {
                refresh_queue_action_states(list.upcast_ref(), queue_tracks);
            }
            let duration_cache = queue_duration_cache_for_playback.borrow();
            let rows = queue_tracks
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    let title = path
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("Unknown track");
                    let duration_text = match duration_cache.get(path) {
                        Some(Some(duration)) => format_duration(*duration),
                        Some(None) => "--:--".to_owned(),
                        None => String::new(),
                    };
                    format!(
                        "{index}\t{}\t{}\t{}\t{}",
                        clean_field(title),
                        clean_field(&path.display().to_string()),
                        duration_text,
                        path_to_database_key(path)
                    )
                })
                .collect::<Vec<_>>();
            drop(duration_cache);
            let additions = rows.iter().map(String::as_str).collect::<Vec<_>>();
            queue_model_for_playback.splice(
                0,
                queue_model_for_playback.n_items(),
                additions.as_slice(),
            );
            last_queue_tracks.clone_from(queue_tracks);
        }

        let previous_highlighted_path = playback_highlight.path.borrow().clone();
        let track_changed = previous_highlighted_path != snapshot.current_track;
        let previous_queue_index = playback_highlight.queue_index.get();
        let queue_index_changed = previous_queue_index != snapshot.queue_index;
        let is_playing = snapshot.status == PlaybackStatus::Playing;
        let is_paused = snapshot.status == PlaybackStatus::Paused;
        let playing_changed = playback_highlight.playing.replace(is_playing) != is_playing;
        let paused_changed = playback_highlight.paused.replace(is_paused) != is_paused;
        if track_changed || queue_index_changed || playing_changed || paused_changed {
            if track_changed {
                *playback_highlight.path.borrow_mut() = snapshot.current_track.clone();
                playback_highlight.track_id.set(None);
                playback_highlight
                    .generation
                    .set(playback_highlight.generation.get().wrapping_add(1));
            }
            playback_highlight.queue_index.set(snapshot.queue_index);

            refresh_playback_highlight_views(
                &playback_highlight_views_for_playback,
                playback_highlight.track_id.get(),
                playback_highlight.queue_index.get(),
                is_playing,
                is_paused,
            );

            if track_changed || playing_changed || paused_changed {
                refresh_files_playback_highlight(
                    &files_visible_rows_for_playback,
                    previous_highlighted_path.as_ref(),
                    snapshot.current_track.as_ref(),
                    is_playing,
                    is_paused,
                );
            }

            if track_changed && let Some(path) = snapshot.current_track.clone() {
                let request_generation = playback_highlight.generation.get();
                let request_path = path.clone();
                match database_worker_for_playback
                    .submit(move |database| database.track_id_for_path(&request_path))
                {
                    Ok(receiver) => {
                        let highlight = playback_highlight.clone();
                        let views = Rc::clone(&playback_highlight_views_for_playback);
                        receive_result(receiver, move |result| {
                            if highlight.generation.get() != request_generation
                                || highlight.path.borrow().as_ref() != Some(&path)
                            {
                                return;
                            }
                            let track_id = match result {
                                Ok(track_id) => track_id,
                                Err(error) => {
                                    tracing::warn!(
                                        %error,
                                        path = %path.display(),
                                        "Could not resolve the playing track in the library"
                                    );
                                    None
                                }
                            };
                            highlight.track_id.set(track_id);
                            refresh_playback_highlight_views(
                                &views,
                                track_id,
                                highlight.queue_index.get(),
                                highlight.playing.get(),
                                highlight.paused.get(),
                            );
                        });
                    }
                    Err(error) => tracing::warn!(
                        %error,
                        path = %path.display(),
                        "Could not schedule the playing track lookup"
                    ),
                }
            }
        }

        if (queue_tracks_changed || track_changed || queue_index_changed)
            && let Some(queue_index) = snapshot.queue_index
        {
            scroll_queue_to_active_row(&queue_view_for_playback, queue_index);
        }

        let clear_pending_seek = pending_seek_for_display.borrow().as_ref().is_some_and(
            |(track, target, requested_at, committed)| {
                snapshot.current_track.as_ref() != track.as_ref()
                    || (*committed
                        && (snapshot.position.abs_diff(*target) <= Duration::from_millis(100)
                            || requested_at.elapsed() >= Duration::from_secs(2)))
            },
        );
        if clear_pending_seek {
            pending_seek_for_display.borrow_mut().take();
        }

        let display_status = match requested_for_display.get() {
            Some((status, started))
                if snapshot.status != status
                    && snapshot.status != PlaybackStatus::Failed
                    && snapshot.status != PlaybackStatus::Finished
                    && started.elapsed() < Duration::from_secs(2) =>
            {
                status
            }
            Some(_) => {
                requested_for_display.set(None);
                snapshot.status
            }
            None => snapshot.status,
        };
        let output_error = snapshot
            .error
            .as_deref()
            .or(snapshot.output.error.as_deref());
        let has_track = snapshot.current_track.is_some();
        let playback_failed = display_status == PlaybackStatus::Failed;
        let status_text = playback_output_status_text(has_track, playback_failed, &snapshot.output);
        let status_detail_text =
            playback_output_status_detail_text(has_track, playback_failed, &snapshot.output);
        if last_status_text != Some(status_text) {
            playback_output_status.set_text(status_text);
            for class in ["success", "accent", "dimmed", "error"] {
                playback_output_status.remove_css_class(class);
            }
            set_feedback_badge_class(
                &playback_output_status,
                playback_output_badge_class(status_text),
            );
            match status_text {
                "Bit-Perfect" => playback_output_status.add_css_class("success"),
                "Exclusive" | "Native" => playback_output_status.add_css_class("accent"),
                "PCM" | "Connecting" | "Negotiating" | "Unavailable" | "Idle" => {
                    playback_output_status.add_css_class("dimmed");
                }
                "Error" => playback_output_status.add_css_class("error"),
                _ => {}
            }
            last_status_text = Some(status_text);
        }
        let current_hardware_volume_status = hardware_volume_status(&snapshot.output);
        if last_hardware_volume_status != Some(current_hardware_volume_status) {
            playback_hardware_volume_status.set_text(current_hardware_volume_status.0);
            for class in ["success", "warning", "accent", "dimmed", "error"] {
                playback_hardware_volume_status.remove_css_class(class);
            }
            playback_hardware_volume_status.add_css_class(current_hardware_volume_status.1);
            playback_hardware_volume_status.set_tooltip_text(
                (current_hardware_volume_status.0 != "N/A")
                    .then_some(current_hardware_volume_status.2),
            );
            last_hardware_volume_status = Some(current_hardware_volume_status);
        }
        let current_output_status_details = (
            snapshot.output.clone(),
            status_detail_text.to_owned(),
            output_error.map(str::to_owned),
        );
        if last_output_status_details.as_ref() != Some(&current_output_status_details) {
            update_feedback_dialog_content(
                &playback_output_status_dialog_content,
                format_output_status_details(&snapshot.output, status_detail_text, output_error),
            );
            last_output_status_details = Some(current_output_status_details);
        }
        if let Some(error) = output_error {
            if last_playback_error.as_deref() != Some(error) {
                playback_toasts_for_updates.add_toast(adw::Toast::new("Audio output error"));
                last_playback_error = Some(error.to_owned());
            }
        } else {
            last_playback_error = None;
        }

        let button_playing = display_status == PlaybackStatus::Playing;
        if last_button_playing != Some(button_playing) {
            set_play_button_state(&playback_button, button_playing);
            last_button_playing = Some(button_playing);
        }

        let shuffle_request_pending = match shuffle_pending_for_display.get() {
            Some((requested, _)) if snapshot.shuffle == requested => {
                shuffle_pending_for_display.set(None);
                false
            }
            Some((_, started)) if started.elapsed() < Duration::from_secs(2) => true,
            Some(_) => {
                shuffle_pending_for_display.set(None);
                false
            }
            None => false,
        };
        let repeat_request_pending = match repeat_pending_for_display.get() {
            Some((requested, _)) if snapshot.repeat_mode == requested => {
                repeat_pending_for_display.set(None);
                false
            }
            Some((_, started)) if started.elapsed() < Duration::from_secs(2) => true,
            Some(_) => {
                repeat_pending_for_display.set(None);
                false
            }
            None => false,
        };
        if !shuffle_request_pending && playback_shuffle.is_active() != snapshot.shuffle {
            playback_mode_guard.set(true);
            playback_shuffle.set_active(snapshot.shuffle);
            playback_mode_guard.set(false);
        }
        if !repeat_request_pending && repeat_mode_for_display.get() != snapshot.repeat_mode {
            repeat_mode_for_display.set(snapshot.repeat_mode);
            set_repeat_button_mode(&playback_repeat, snapshot.repeat_mode);
        }

        if waveform_track != snapshot.current_track {
            waveform_track = snapshot.current_track.clone();
            last_elapsed = None;
            last_duration = None;
            playback_elapsed.set_text("00:00");
            playback_duration.set_text(&format_total_playback_duration(None));
            let generation = waveform_generation_for_playback
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            {
                let mut display = waveform_display_for_playback.borrow_mut();
                display.peaks.clear();
                display.waveform_path = None;
                display.path_width = 0;
                display.path_height = 0;
                display.position = 0.0;
                display.duration = None;
                display.last_drawn_x = -1;
            }
            playback_waveform.queue_draw();

            if let Some(path) = snapshot.current_track.clone() {
                let sender = waveform_sender_for_playback.clone();
                let active_generation = Arc::clone(&waveform_generation_for_playback);
                let _ = std::thread::spawn(move || {
                    if let Some(peaks) = generate_waveform(&path, generation, &active_generation) {
                        let _ = sender.send((generation, path.to_path_buf(), peaks));
                    }
                });
            }
        }

        while let Ok((generation, path, peaks)) = waveform_receiver.try_recv() {
            if generation == waveform_generation_for_playback.load(Ordering::Relaxed)
                && snapshot.current_track.as_ref() == Some(&path)
            {
                let mut display = waveform_display_for_playback.borrow_mut();
                display.peaks = peaks;
                display.waveform_path = None;
                display.path_width = 0;
                display.path_height = 0;
                drop(display);
                playback_waveform.queue_draw();
            }
        }

        let now_playing_track_changed = now_playing_track != snapshot.current_track;
        if now_playing_track_changed {
            now_playing_track = snapshot.current_track.clone();
            playback_artwork_binding = None;
            playback_dock_title.set_text("");
            playback_dock_artist.set_text("");
            playback_audio_format.set_text("");
            set_source_quality_badge_class(&playback_audio_format, None);
            update_feedback_dialog_content(
                &playback_audio_format_dialog_content,
                vec![FeedbackDetailItem::Note(
                    "No source is currently selected.".to_owned(),
                )],
            );
            let generation = playback_now_playing_generation
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            playback_visualizer_levels.borrow_mut().fill(0.0);
            playback_visualizer_area.queue_draw();

            if let Some(path) = snapshot.current_track.clone() {
                playback_now_playing_artist_target.borrow_mut().take();
                playback_now_playing_album_target.borrow_mut().take();
                set_now_playing_link_enabled(&playback_now_playing_artist, false);
                set_now_playing_link_enabled(&playback_now_playing_album, false);
                playback_now_playing_artist.set_opacity(1.0);
                playback_now_playing_album.set_opacity(1.0);
                let fallback_title = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Unknown track");
                playback_now_playing_title.set_text(fallback_title);
                playback_now_playing_location
                    .set_text(&format!("From {}", format_now_playing_location(&path)));
                playback_now_playing_location.set_visible(true);
                playback_now_playing_artist.set_text("Loading track details…");
                playback_now_playing_album.set_text(
                    path.parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        .unwrap_or("Local audio file"),
                );
                playback_artwork.set_icon_name(Some("media-optical-symbolic"));
                playback_artwork_picture.set_visible(false);
                playback_background.set_visible(false);
                {
                    playback_artwork_loader
                        .borrow_mut()
                        .clear(&playback_artwork_picture);
                    playback_artwork_loader
                        .borrow_mut()
                        .clear(&playback_background);
                }
                playback_lyrics_status.set_text("Loading lyrics…");
                playback_lyrics_empty.set_text(
                    "Checking local lyrics files and LRCLIB for synchronized or plain lyrics…",
                );
                playback_lyrics_content.set_visible_child_name("empty");
                {
                    let mut lyrics = playback_lyrics_view.borrow_mut();
                    lyrics.rows.clear();
                    lyrics.active = None;
                }
                clear_list_box(&playback_lyrics_list);
                reset_lyrics_scroll(&playback_lyrics_scroll);

                let sender = playback_now_playing_sender.clone();
                let database_file = playback_database_file.clone();
                let active_generation = Arc::clone(&playback_now_playing_generation);
                let auto_save_metadata = playback_config_state
                    .borrow()
                    .library
                    .auto_save_online_metadata;
                let _ = std::thread::spawn(move || {
                    load_now_playing_info(
                        &path,
                        &database_file,
                        auto_save_metadata,
                        &active_generation,
                        generation,
                        &sender,
                    );
                });
            } else {
                playback_now_playing_artist_target.borrow_mut().take();
                playback_now_playing_album_target.borrow_mut().take();
                set_now_playing_link_enabled(&playback_now_playing_artist, false);
                set_now_playing_link_enabled(&playback_now_playing_album, false);
                playback_now_playing_artist.set_opacity(0.0);
                playback_now_playing_album.set_opacity(0.0);
                playback_artwork.set_icon_name(Some("media-optical-symbolic"));
                playback_artwork_picture.set_visible(false);
                playback_artwork_loader
                    .borrow_mut()
                    .clear(&playback_background);
                playback_dock_title.set_text("");
                playback_dock_artist.set_text("");
                playback_audio_format.set_text("");
                set_source_quality_badge_class(&playback_audio_format, None);
                update_feedback_dialog_content(
                    &playback_audio_format_dialog_content,
                    vec![FeedbackDetailItem::Note(
                        "No source is currently selected.".to_owned(),
                    )],
                );
                playback_now_playing_title.set_text("Nothing playing");
                playback_now_playing_location.set_text("");
                playback_now_playing_location.set_visible(false);
                playback_now_playing_artist.set_text("Choose a track to start listening");
                playback_now_playing_album.set_text("Your music will appear here");
                playback_lyrics_empty
                    .set_text("Lyrics from this folder or LRCLIB will appear here when available.");
                populate_lyrics(
                    LyricsWidgets {
                        list: &playback_lyrics_list,
                        scroll: &playback_lyrics_scroll,
                        content: &playback_lyrics_content,
                        status: &playback_lyrics_status,
                    },
                    &playback_lyrics_view,
                    &playback_engine,
                    None,
                    None,
                );
                playback_lyrics_status.set_text("No track selected");
            }
        }

        let refresh_path = playback_online_metadata_refresh_path.borrow_mut().take();
        if !now_playing_track_changed
            && refresh_path
                .as_ref()
                .is_some_and(|path| snapshot.current_track.as_ref() == Some(path))
            && playback_config_state
                .borrow()
                .library
                .auto_save_online_metadata
            && let Some(path) = snapshot.current_track.clone()
        {
            let generation = playback_now_playing_generation
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            let sender = playback_now_playing_sender.clone();
            let database_file = playback_database_file.clone();
            let active_generation = Arc::clone(&playback_now_playing_generation);
            playback_lyrics_status.set_text("Searching for synchronized lyrics…");
            let _ = std::thread::spawn(move || {
                load_now_playing_info(
                    &path,
                    &database_file,
                    true,
                    &active_generation,
                    generation,
                    &sender,
                );
            });
        }

        while let Ok((generation, path, info)) = playback_now_playing_receiver.try_recv() {
            if generation == playback_now_playing_generation.load(Ordering::Relaxed)
                && snapshot.current_track.as_ref() == Some(&path)
            {
                playback_now_playing_title.set_text(&info.title);
                let artist_name = info.artist.as_deref();
                let artist = artist_name.unwrap_or("Unknown artist");
                playback_now_playing_artist.set_text(artist);
                let album_name = info.album.as_deref();
                playback_now_playing_album.set_text(album_name.unwrap_or("Unknown album"));
                if info.metadata_only {
                    if let Some(artist) = playback_now_playing_artist_target.borrow().as_ref() {
                        set_now_playing_link_markup(
                            &playback_now_playing_artist,
                            &format!("neyva://artist/{}", artist.id),
                        );
                    }
                    if let Some((album_id, _, _)) =
                        playback_now_playing_album_target.borrow().as_ref()
                    {
                        set_now_playing_link_markup(
                            &playback_now_playing_album,
                            &format!("neyva://album/{album_id}"),
                        );
                    }
                    playback_dock_title.set_text(&info.title);
                    playback_dock_artist.set_text(artist);
                    let artwork_binding = (path.clone(), info.track_metadata.clone());
                    if playback_artwork_binding.as_ref() != Some(&artwork_binding) {
                        let mut loader = playback_artwork_loader.borrow_mut();
                        if let Some(track) = info.track_metadata.as_ref() {
                            loader.bind_track(&playback_artwork_picture, track);
                            loader.bind_track(&playback_background, track);
                        } else {
                            loader.bind_remote(&playback_artwork_picture, &path);
                            loader.bind_remote(&playback_background, &path);
                        }
                        playback_artwork_binding = Some(artwork_binding);
                    }
                    if let Some(lyrics) = info.lyrics {
                        populate_lyrics(
                            LyricsWidgets {
                                list: &playback_lyrics_list,
                                scroll: &playback_lyrics_scroll,
                                content: &playback_lyrics_content,
                                status: &playback_lyrics_status,
                            },
                            &playback_lyrics_view,
                            &playback_engine,
                            Some(path.clone()),
                            Some(lyrics),
                        );
                    }
                    continue;
                }
                playback_now_playing_artist_target.borrow_mut().take();
                playback_now_playing_album_target.borrow_mut().take();
                set_now_playing_link_enabled(&playback_now_playing_artist, false);
                set_now_playing_link_enabled(&playback_now_playing_album, false);

                let artist_lookup = artist_name.map(str::to_owned);
                let album_lookup = album_name.map(str::to_owned);
                let lookup_artist = artist_lookup.clone().unwrap_or_default();
                let identified_track = info.identified_metadata;
                let lookup_worker = Rc::clone(&playback_identification_worker);
                let artist_target = Rc::clone(&playback_now_playing_artist_target);
                let album_target = Rc::clone(&playback_now_playing_album_target);
                let artist_label = playback_now_playing_artist.clone();
                let album_label = playback_now_playing_album.clone();
                let refresh_worker = Rc::clone(&playback_identification_worker);
                let refresh_track_model = playback_identification_track_model.clone();
                let refresh_track_state = Rc::clone(&playback_identification_track_state);
                let refresh_album_pager = playback_identification_album_pager.clone();
                let refresh_artist_pager = playback_identification_artist_pager.clone();
                let refresh_genre_pager = playback_identification_genre_pager.clone();
                let refresh_playlist_model = playback_identification_playlist_model.clone();
                let refresh_favorites_pager = playback_identification_favorites_pager.clone();
                let active_generation = Arc::clone(&playback_now_playing_generation);
                let lookup_generation = generation;
                match lookup_worker.submit(move |database| {
                    let indexed_metadata = if let Some(track) = identified_track {
                        if database.is_path_excluded(&track.path)? {
                            false
                        } else {
                            let path = track.path.clone();
                            database.index_track(&track)?;
                            crate::library::scanner::register_standalone_library_track(
                                database, &path,
                            )?;
                            true
                        }
                    } else {
                        false
                    };
                    let artist = match artist_lookup.as_deref() {
                        Some(names) => database.find_artist_for_now_playing(names)?,
                        None => None,
                    };
                    let album = match album_lookup.as_deref() {
                        Some(name) => database.find_album_for_now_playing(name, &lookup_artist)?,
                        None => None,
                    };
                    Ok((artist, album, indexed_metadata))
                }) {
                    Ok(receiver) => receive_result(receiver, move |result| {
                        if active_generation.load(Ordering::Relaxed) != lookup_generation {
                            return;
                        }
                        match result {
                            Ok((artist, album, indexed_metadata)) => {
                                let artist_uri = artist
                                    .as_ref()
                                    .map(|artist| format!("neyva://artist/{}", artist.id));
                                let artist_enabled = artist.is_some();
                                *artist_target.borrow_mut() = artist;
                                let album_target_value =
                                    album.map(|album| (album.id, album.artist, album.track_count));
                                let album_uri = album_target_value
                                    .as_ref()
                                    .map(|(album_id, _, _)| format!("neyva://album/{album_id}"));
                                let album_link_available = album_target_value.is_some();
                                *album_target.borrow_mut() = album_target_value;
                                if let Some(uri) = artist_uri.as_deref() {
                                    set_now_playing_link_markup(&artist_label, uri);
                                }
                                if let Some(uri) = album_uri.as_deref() {
                                    set_now_playing_link_markup(&album_label, uri);
                                }
                                set_now_playing_link_enabled(&artist_label, artist_enabled);
                                set_now_playing_link_enabled(&album_label, album_link_available);

                                if indexed_metadata {
                                    refresh_all_library_views(
                                        &refresh_worker,
                                        LibraryViewModels {
                                            track_model: &refresh_track_model,
                                            track_state: &refresh_track_state,
                                            album_pager: &refresh_album_pager,
                                            artist_pager: &refresh_artist_pager,
                                            genre_pager: &refresh_genre_pager,
                                            playlist_model: &refresh_playlist_model,
                                            favorites_pager: &refresh_favorites_pager,
                                        },
                                    );
                                }
                            }
                            Err(error) => tracing::warn!(
                                %error,
                                "Could not index or resolve Now Playing collection metadata"
                            ),
                        }
                    }),
                    Err(error) => tracing::warn!(
                        %error,
                        "Could not schedule Now Playing collection lookup"
                    ),
                }
                playback_dock_title.set_text(&info.title);
                playback_dock_artist.set_text(artist);
                playback_audio_format.set_text(&info.audio_format);
                set_source_quality_badge_class(
                    &playback_audio_format,
                    info.source_quality.as_ref(),
                );
                update_feedback_dialog_content(
                    &playback_audio_format_dialog_content,
                    format_source_quality_details(
                        info.track_metadata.as_ref(),
                        info.source_quality.as_ref(),
                    ),
                );
                let artwork_binding = (path.clone(), info.track_metadata.clone());
                if playback_artwork_binding.as_ref() != Some(&artwork_binding) {
                    let mut loader = playback_artwork_loader.borrow_mut();
                    if let Some(track) = info.track_metadata.as_ref() {
                        loader.bind_track(&playback_artwork_picture, track);
                        loader.bind_track(&playback_background, track);
                    } else {
                        loader.bind_remote(&playback_artwork_picture, &path);
                        loader.bind_remote(&playback_background, &path);
                    }
                    playback_artwork_binding = Some(artwork_binding);
                }
                if info.lyrics.is_none() {
                    playback_lyrics_empty.set_text("No lyrics found locally or on LRCLIB.");
                }
                populate_lyrics(
                    LyricsWidgets {
                        list: &playback_lyrics_list,
                        scroll: &playback_lyrics_scroll,
                        content: &playback_lyrics_content,
                        status: &playback_lyrics_status,
                    },
                    &playback_lyrics_view,
                    &playback_engine,
                    Some(path.clone()),
                    info.lyrics,
                );
            }
        }

        if queue_finished_transition(observed_status, snapshot.status) {
            playback_toasts_for_updates.add_toast(adw::Toast::new("Queue finished"));
        }

        if observed_track != snapshot.current_track
            || observed_position != snapshot.position
            || observed_status != snapshot.status
        {
            observed_track = snapshot.current_track.clone();
            observed_position = snapshot.position;
            observed_status = snapshot.status;
            position_anchor = Instant::now();
        }
        let interpolation = if display_status == PlaybackStatus::Playing {
            position_anchor.elapsed().min(Duration::from_millis(100))
        } else {
            Duration::ZERO
        };
        let position = snapshot
            .position
            .saturating_add(interpolation)
            .min(snapshot.duration.unwrap_or(Duration::MAX));

        if playback_navigation_stack.visible_child_name().as_deref() == Some("now-playing") {
            update_lyrics_highlight(
                &playback_lyrics_list,
                &playback_lyrics_scroll,
                &playback_lyrics_view,
                lyrics_highlight_position(position),
            );
        } else {
            let mut lyrics = playback_lyrics_view.borrow_mut();
            if !lyrics.rows.is_empty() {
                lyrics.scroll_pending = true;
            }
        }

        if let Some(duration) = snapshot.duration {
            let ratio = if duration.is_zero() {
                0.0
            } else {
                (position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
            };
            let mut display = waveform_display_for_playback.borrow_mut();
            display.duration = Some(duration);
            if pending_seek_for_display.borrow().is_none() {
                display.position = ratio;
                let next_pixel =
                    (ratio * f64::from(playback_waveform.width().max(1))).round() as i32;
                if display.last_drawn_x != next_pixel {
                    playback_waveform.queue_draw();
                }
            }
            let elapsed = position.as_secs();
            if last_elapsed != Some(elapsed) {
                playback_elapsed.set_text(&format_playback_duration(position, duration));
                last_elapsed = Some(elapsed);
            }
            if last_duration != Some(duration) {
                playback_duration.set_text(&format_total_playback_duration(Some(duration)));
                last_duration = Some(duration);
            }
        } else {
            let mut display = waveform_display_for_playback.borrow_mut();
            display.duration = None;
            if pending_seek_for_display.borrow().is_none() {
                display.position = 0.0;
                if display.last_drawn_x != 0 {
                    playback_waveform.queue_draw();
                }
            }
            if last_elapsed != Some(0) {
                playback_elapsed.set_text("00:00");
                last_elapsed = Some(0);
            }
            if last_duration.is_some() {
                playback_duration.set_text(&format_total_playback_duration(None));
                last_duration = None;
            }
        }
        gtk::glib::ControlFlow::Continue
    });

    window.present();
    if show_nothing_to_play {
        toast_manager.add_toast(adw::Toast::new("Nothing to play"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use crate::audio::{
        AudioBackendKind, AudioOutputConfig, AudioOutputState, AudioOutputStatus, PcmSampleFormat,
        PipeWireGraphRateStatus, PlaybackStatus, SourceQualityReport, SourceQualityVerdict,
    };
    use crate::database::{Database, ScannedTrack};
    use tempfile::tempdir;

    use super::{
        AccentColorPreference, AppNavigationHistory, AppNavigationSnapshot, ContextListKind,
        ContextMenuTarget, FILES_SIDEBAR_MAX_WIDTH, FeedbackDetailItem, FilesMouseNavigationAction,
        MOUSE_BACK_BUTTON, MOUSE_FORWARD_BUTTON, PlaylistTrackPageState, accent_color_css_value,
        accent_color_data, audio_output_device_machine_name, audio_restart_required,
        can_append_playlist_membership, clamp_files_sidebar_position, context_target_from_row_key,
        effective_track_search_query, files_drag_selection_range, files_folder_track_index,
        files_folder_track_paths, files_mouse_navigation_action, files_track_play_action_label,
        format_album_detail_subtitle, format_duration, format_now_playing_location,
        format_output_status_details, format_playback_duration, format_source_quality_details,
        format_total_playback_duration, format_track_audio_info, hardware_volume_status,
        load_local_lyrics, lyrics_active_line_index, lyrics_document_is_synchronized,
        lyrics_document_to_lrc, lyrics_documents_match_text, lyrics_highlight_position,
        lyrics_scroll_should_retry, merge_lyrics_timing, normalize_waveform_energy,
        now_playing_link_markup, now_playing_link_target_matches, parse_lrc, parse_lrc_timestamp,
        parse_plain_lyrics, parse_ttml_lyrics, playback_output_badge_class,
        playback_output_status_detail_text, playback_output_status_text, playback_row_matches,
        playlist_button_icon_name, playlist_track_count_from_summary_row, prepare_waveform_points,
        queue_add_toast_message, queue_context_action_label, queue_finished_transition,
        queue_scroll_index_for_visible_page, queue_scroll_position, should_resume_play_now,
        should_show_playlist_playback_success_toast, source_quality_badge_class,
        source_quality_capsule_label, track_action_icon_opacity, track_leading_icon_name,
        track_path_from_row, track_row_play_action_label, track_row_playlist_context_key,
        track_row_playlist_tooltip, waveform_bar_count, waveform_tooltip_position,
    };

    #[test]
    fn multi_selection_favorites_require_library_membership() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let indexed_path = directory.path().join("indexed.flac");
        let untracked_path = directory.path().join("untracked.flac");
        fs::write(&indexed_path, b"audio")?;
        fs::write(&untracked_path, b"audio")?;
        let indexed_path = indexed_path.canonicalize()?;
        let untracked_path = untracked_path.canonicalize()?;

        let mut database = Database::open(&directory.path().join("library.sqlite3"))?;
        database.index_track(&ScannedTrack {
            path: indexed_path.clone(),
            title: "Indexed".to_owned(),
            artist: None,
            additional_artists: Vec::new(),
            album_artist: None,
            album: None,
            release_year: None,
            genres: Vec::new(),
            disc_number: None,
            track_number: None,
            duration_ms: None,
            sample_rate: None,
            channels: None,
            codec: None,
            bit_depth: None,
            file_size_bytes: 5,
            modified_at_unix_ns: None,
        })?;

        let (track_ids, failed, untracked) = super::selected_library_track_ids(
            &mut database,
            &[indexed_path.clone(), untracked_path.clone()],
        )?;

        assert_eq!(track_ids.len(), 1);
        assert_eq!(failed, 0);
        assert_eq!(untracked, vec![untracked_path.clone()]);
        assert_eq!(database.track_id_for_path(&untracked_path)?, None);
        assert!(database.track_id_for_path(&indexed_path)?.is_some());
        Ok(())
    }

    #[test]
    fn now_playing_location_shows_only_the_last_two_directories() {
        let path = PathBuf::from("/home/example/Music/Collection/Live Recordings/Track.flac");

        assert_eq!(
            format_now_playing_location(&path),
            "Collection / Live Recordings"
        );
    }

    #[test]
    fn now_playing_location_handles_short_paths_and_root_directories() {
        assert_eq!(
            format_now_playing_location(&PathBuf::from("/Music/Track.flac")),
            "Music"
        );
        assert_eq!(
            format_now_playing_location(&PathBuf::from("/Track.flac")),
            "/"
        );
    }

    #[test]
    fn bulk_playlist_membership_updates_preserve_the_100_track_page_limit() {
        let mut state = PlaylistTrackPageState {
            offset: 95,
            ..PlaylistTrackPageState::default()
        };
        let mut appended = 0;

        for _ in 0..10 {
            if can_append_playlist_membership(&mut state) {
                appended += 1;
                state.offset += 1;
            }
        }

        assert_eq!(appended, 5);
        assert_eq!(state.offset, 100);
        assert!(state.has_more);
        assert!(!can_append_playlist_membership(&mut state));
    }

    #[test]
    fn files_sidebar_resize_is_capped_at_the_configured_maximum() {
        assert_eq!(clamp_files_sidebar_position(196), 196);
        assert_eq!(clamp_files_sidebar_position(FILES_SIDEBAR_MAX_WIDTH), 260);
        assert_eq!(clamp_files_sidebar_position(420), 260);
    }

    #[test]
    fn play_now_resumes_only_the_matching_active_track() {
        let current = PathBuf::from("/Music/current.flac");
        let other = PathBuf::from("/Music/other.flac");

        assert!(should_resume_play_now(
            Some(current.as_path()),
            PlaybackStatus::Paused,
            &current,
            None,
        ));
        assert!(should_resume_play_now(
            Some(current.as_path()),
            PlaybackStatus::Playing,
            &current,
            None,
        ));
        assert!(!should_resume_play_now(
            Some(current.as_path()),
            PlaybackStatus::Stopped,
            &current,
            None,
        ));
        assert!(!should_resume_play_now(
            Some(current.as_path()),
            PlaybackStatus::Paused,
            &other,
            None,
        ));

        let normalized = PathBuf::from("/mnt/music/current.flac");
        assert!(should_resume_play_now(
            Some(current.as_path()),
            PlaybackStatus::Playing,
            &normalized,
            Some(current.as_path()),
        ));
        assert!(!should_resume_play_now(
            Some(other.as_path()),
            PlaybackStatus::Playing,
            &normalized,
            Some(current.as_path()),
        ));
    }

    #[test]
    fn files_folder_playback_queue_uses_only_track_rows_and_preserves_order() {
        let entries = vec![
            (PathBuf::from("/Music/Disc 1"), true),
            (PathBuf::from("/Music/01.flac"), false),
            (PathBuf::from("/Music/02.ogg"), false),
        ];
        let queue = files_folder_track_paths(&entries);

        assert_eq!(
            queue,
            vec![
                PathBuf::from("/Music/01.flac"),
                PathBuf::from("/Music/02.ogg")
            ]
        );
        assert_eq!(
            files_folder_track_index(&queue, &PathBuf::from("/Music/02.ogg")),
            Some(1)
        );
        assert_eq!(
            files_folder_track_index(&queue, &PathBuf::from("/Music/Disc 1")),
            None
        );
    }

    #[test]
    fn mouse_back_and_forward_buttons_prioritize_files_history() {
        assert_eq!(
            files_mouse_navigation_action(MOUSE_BACK_BUTTON, true, true, true, false),
            Some(FilesMouseNavigationAction::Back)
        );
        assert_eq!(
            files_mouse_navigation_action(MOUSE_FORWARD_BUTTON, true, true, false, true),
            Some(FilesMouseNavigationAction::Forward)
        );
        assert_eq!(
            files_mouse_navigation_action(MOUSE_BACK_BUTTON, true, true, false, false),
            None
        );
        assert_eq!(
            files_mouse_navigation_action(MOUSE_FORWARD_BUTTON, true, false, false, true),
            None
        );
        assert_eq!(
            files_mouse_navigation_action(MOUSE_BACK_BUTTON, false, true, true, false),
            None
        );
        assert_eq!(
            files_mouse_navigation_action(1, true, true, true, true),
            None
        );
    }

    #[test]
    fn playlist_track_count_reads_the_summary_column() {
        assert_eq!(
            playlist_track_count_from_summary_row("42\tRoad Trip\t12 tracks"),
            Some(12)
        );
        assert_eq!(
            playlist_track_count_from_summary_row("43\tSingle\t1 track"),
            Some(1)
        );
        assert_eq!(
            playlist_track_count_from_summary_row("44\tEmpty\t0 tracks"),
            Some(0)
        );
        assert_eq!(
            playlist_track_count_from_summary_row("45\tMissing count"),
            None
        );
    }

    #[test]
    fn album_detail_subtitle_formats_artist_and_track_count() {
        assert_eq!(
            format_album_detail_subtitle("Adele", 10),
            "Adele (10 tracks)"
        );
        assert_eq!(format_album_detail_subtitle("Adele", 1), "Adele (1 track)");
        assert_eq!(format_album_detail_subtitle("Adele", 0), "Adele");
        assert_eq!(
            format_album_detail_subtitle(" Adele ", 10),
            "Adele (10 tracks)"
        );
    }

    #[test]
    fn library_sidebar_page_mapping_matches_stack_order() {
        let expected = [
            "now-playing",
            "queue",
            "tracks",
            "albums",
            "artists",
            "genres",
            "favorites",
            "playlists",
            "files",
        ];

        assert_eq!(super::LIBRARY_PAGE_NAMES, expected);
        for (index, page_name) in expected.iter().enumerate() {
            assert_eq!(super::library_page_index(page_name), Some(index));
        }
        assert_eq!(super::library_page_index("settings"), None);
    }

    #[test]
    fn app_navigation_history_supports_back_forward_and_new_branches() {
        let first = AppNavigationSnapshot {
            root: "library".to_owned(),
            page: "now-playing".to_owned(),
            ..AppNavigationSnapshot::default()
        };
        let second = AppNavigationSnapshot {
            root: "library".to_owned(),
            page: "albums".to_owned(),
            album_view: "detail".to_owned(),
            album_id: Some(42),
            ..AppNavigationSnapshot::default()
        };
        let third = AppNavigationSnapshot {
            root: "settings".to_owned(),
            page: "albums".to_owned(),
            ..AppNavigationSnapshot::default()
        };
        let mut history = AppNavigationHistory::new(first.clone());

        history.record(second.clone());
        assert_eq!(history.back(), Some(first));
        assert_eq!(history.forward(), Some(second));
        assert_eq!(
            history.back().map(|state| state.page),
            Some("now-playing".to_owned())
        );

        history.record(third.clone());
        assert_eq!(history.forward(), None);
        assert_eq!(
            history.back().map(|state| state.root),
            Some("library".to_owned())
        );
        assert_eq!(history.forward(), Some(third));
    }

    #[test]
    fn output_status_requires_an_active_negotiated_output() {
        let mut output = AudioOutputStatus {
            backend: AudioBackendKind::AlsaDirect,
            state: AudioOutputState::Connecting,
            native_pcm: true,
            ..AudioOutputStatus::default()
        };

        output.state = AudioOutputState::Idle;
        assert_eq!(playback_output_status_text(true, false, &output), "Idle");

        output.state = AudioOutputState::Connecting;
        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Connecting"
        );

        output.state = AudioOutputState::Disconnected;
        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Unavailable"
        );

        output.state = AudioOutputState::Ready;
        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Negotiating"
        );

        output.sample_rate = Some(48_000);
        output.channels = Some(2);
        output.sample_format = Some(PcmSampleFormat::S16);
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");

        output.source_sample_format = Some(PcmSampleFormat::F32);
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");

        output.sample_format = Some(PcmSampleFormat::F32);
        assert_eq!(playback_output_status_text(true, false, &output), "Native");

        output.sample_format = Some(PcmSampleFormat::S16);
        output.source_sample_format = Some(PcmSampleFormat::S16);
        assert_eq!(playback_output_status_text(true, false, &output), "Native");
        assert_eq!(
            playback_output_status_detail_text(true, false, &output),
            "Native PCM"
        );

        output.sample_format = Some(PcmSampleFormat::S24);
        assert_eq!(playback_output_status_text(true, false, &output), "Native");
        assert_eq!(
            playback_output_status_detail_text(true, false, &output),
            "Native PCM"
        );

        output.source_sample_format = Some(PcmSampleFormat::S24);
        output.bit_perfect = true;
        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Bit-Perfect"
        );

        output.native_pcm = false;
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");

        output.state = AudioOutputState::Paused;
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");
    }

    #[test]
    fn pipewire_capsule_reports_native_and_exclusive_without_claiming_bit_perfect() {
        let mut output = AudioOutputStatus {
            backend: AudioBackendKind::PipeWire,
            state: AudioOutputState::Ready,
            sample_rate: Some(44_100),
            channels: Some(2),
            source_sample_format: Some(PcmSampleFormat::S16),
            sample_format: Some(PcmSampleFormat::S16),
            native_pcm: true,
            bit_perfect: false,
            ..AudioOutputStatus::default()
        };

        assert_eq!(playback_output_status_text(true, false, &output), "Native");
        assert_eq!(
            playback_output_status_detail_text(true, false, &output),
            "Native PCM"
        );

        output.pipewire_graph_rate = PipeWireGraphRateStatus::Observed {
            numerator: 1,
            denominator: 48_000,
            matches_source: false,
            stable: true,
        };
        assert_eq!(playback_output_status_text(true, false, &output), "Native");

        output.pipewire_graph_rate = PipeWireGraphRateStatus::Observed {
            numerator: 1,
            denominator: 44_100,
            matches_source: true,
            stable: true,
        };
        assert_eq!(playback_output_status_text(true, false, &output), "Native");

        output.native_pcm = false;
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");

        output.native_pcm = true;
        output.exclusive_pcm_verified = true;
        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Exclusive"
        );
        assert_eq!(
            playback_output_status_detail_text(true, false, &output),
            "Exclusive PCM"
        );
    }

    #[test]
    fn pipewire_capsule_reports_bit_perfect_when_backend_verification_passes() {
        let output = AudioOutputStatus {
            backend: AudioBackendKind::PipeWire,
            state: AudioOutputState::Ready,
            sample_rate: Some(44_100),
            channels: Some(2),
            source_sample_format: Some(PcmSampleFormat::S16),
            sample_format: Some(PcmSampleFormat::S16),
            native_pcm: true,
            bit_perfect: true,
            exclusive_pcm_verified: true,
            pipewire_graph_rate: PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: 44_100,
                matches_source: true,
                stable: true,
            },
            ..AudioOutputStatus::default()
        };

        assert_eq!(
            playback_output_status_text(true, false, &output),
            "Bit-Perfect"
        );
        assert_eq!(
            playback_output_status_detail_text(true, false, &output),
            "Bit-Perfect"
        );
    }

    #[test]
    fn output_status_never_hides_errors_or_claims_output_without_a_track() {
        let mut output = AudioOutputStatus {
            state: AudioOutputState::Ready,
            sample_rate: Some(48_000),
            channels: Some(2),
            sample_format: Some(PcmSampleFormat::S24),
            native_pcm: true,
            source_sample_format: Some(PcmSampleFormat::S24),
            bit_perfect: true,
            ..AudioOutputStatus::default()
        };

        assert_eq!(playback_output_status_text(false, false, &output), "");
        assert_eq!(playback_output_status_text(true, true, &output), "Error");

        output.state = AudioOutputState::Failed;
        assert_eq!(playback_output_status_text(true, false, &output), "Error");

        output.state = AudioOutputState::Ready;
        output.error = Some("stream error".to_owned());
        assert_eq!(playback_output_status_text(true, false, &output), "Error");

        output.error = None;
        output.source_sample_format = None;
        assert_eq!(playback_output_status_text(true, false, &output), "PCM");
    }

    #[test]
    fn hardware_volume_status_tracks_the_active_output_path() {
        let mut output = AudioOutputStatus::default();
        assert_eq!(hardware_volume_status(&output).0, "Idle");

        output.state = AudioOutputState::Connecting;
        assert_eq!(hardware_volume_status(&output).0, "Checking");

        output.state = AudioOutputState::Disconnected;
        assert_eq!(hardware_volume_status(&output).0, "Unavailable");

        output.backend = AudioBackendKind::AlsaDirect;
        output.state = AudioOutputState::Ready;
        output.hardware_volume = true;
        assert_eq!(hardware_volume_status(&output).0, "Active");
        assert_eq!(hardware_volume_status(&output).1, "success");

        output.hardware_volume = false;
        assert_eq!(hardware_volume_status(&output).0, "Software fallback");
        assert_eq!(hardware_volume_status(&output).1, "warning");

        output.native_pcm_requested = true;
        assert_eq!(hardware_volume_status(&output).0, "Not detected");

        output.hardware_volume = true;
        assert_eq!(hardware_volume_status(&output).0, "Available");
        assert_eq!(
            hardware_volume_status(&output).2,
            "ALSA exposes a playback-volume control; Neyva leaves it unchanged in Native PCM mode."
        );

        output.native_pcm = true;
        assert_eq!(hardware_volume_status(&output).0, "Available");

        output.backend = AudioBackendKind::PipeWire;
        output.native_pcm = false;
        assert_eq!(hardware_volume_status(&output).0, "N/A");

        output.state = AudioOutputState::Failed;
        assert_eq!(hardware_volume_status(&output).0, "Unavailable");

        output.state = AudioOutputState::Ready;
        output.error = Some("output error".to_owned());
        assert_eq!(hardware_volume_status(&output).0, "Unavailable");
    }

    #[test]
    fn output_popover_details_cover_pipewire_and_alsa_verification() {
        let pipewire_status = AudioOutputStatus {
            backend: AudioBackendKind::PipeWire,
            state: AudioOutputState::Ready,
            sample_rate: Some(48_000),
            channels: Some(2),
            source_sample_format: Some(PcmSampleFormat::S24),
            sample_format: Some(PcmSampleFormat::S24),
            native_pcm_requested: true,
            native_pcm: true,
            exclusive_pcm_verified: true,
            hardware_path_verified: true,
            pipewire_graph_rate: PipeWireGraphRateStatus::Observed {
                numerator: 1,
                denominator: 48_000,
                matches_source: true,
                stable: true,
            },
            ..AudioOutputStatus::default()
        };
        let details = format_output_status_details(&pipewire_status, "Exclusive PCM", None);
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Output format".to_owned(),
            "24-bit PCM".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Exclusive PCM".to_owned(),
            "Verified".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Native PCM".to_owned(),
            "Active".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Neyva DSP / volume".to_owned(),
            "Bypassed".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Hardware path".to_owned(),
            "Verified".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Graph clock".to_owned(),
            "Graph clock 48 kHz (stable source-rate match)".to_owned()
        )));
        assert!(details.iter().any(|item| matches!(
            item,
            FeedbackDetailItem::Note(note) if note.contains("DAC's physical output")
        )));

        let mut graph_rate_mismatch = pipewire_status.clone();
        graph_rate_mismatch.sample_rate = Some(44_100);
        graph_rate_mismatch.exclusive_pcm_verified = false;
        graph_rate_mismatch.hardware_path_verified = false;
        graph_rate_mismatch.pipewire_graph_rate = PipeWireGraphRateStatus::Observed {
            numerator: 1,
            denominator: 48_000,
            matches_source: false,
            stable: false,
        };
        let mismatch_details = format_output_status_details(&graph_rate_mismatch, "PCM", None);
        assert!(mismatch_details.contains(&FeedbackDetailItem::Row(
            "Graph clock".to_owned(),
            "Graph clock 48 kHz (does not match 44.1 kHz source)".to_owned()
        )));
        assert!(mismatch_details.contains(&FeedbackDetailItem::Row(
            "Exclusive PCM".to_owned(),
            "Not verified".to_owned()
        )));
        assert!(mismatch_details.contains(&FeedbackDetailItem::Row(
            "Hardware path".to_owned(),
            "Not verified".to_owned()
        )));

        let alsa_status = AudioOutputStatus {
            backend: AudioBackendKind::AlsaDirect,
            sample_rate: Some(44_100),
            source_sample_format: Some(PcmSampleFormat::S16),
            sample_format: Some(PcmSampleFormat::S24),
            native_pcm_requested: true,
            native_pcm: true,
            hardware_path_verified: false,
            bit_perfect: true,
            ..pipewire_status
        };
        let alsa_details = format_output_status_details(&alsa_status, "Bit-Perfect", None);
        assert!(alsa_details.contains(&FeedbackDetailItem::Row(
            "Bit-Perfect".to_owned(),
            "Verified".to_owned()
        )));
        assert!(alsa_details.contains(&FeedbackDetailItem::Row(
            "Source PCM".to_owned(),
            "16-bit PCM".to_owned()
        )));

        let fallback_status = AudioOutputStatus {
            backend: AudioBackendKind::AlsaDirect,
            state: AudioOutputState::Ready,
            sample_rate: Some(48_000),
            channels: Some(2),
            source_sample_format: Some(PcmSampleFormat::S16),
            sample_format: Some(PcmSampleFormat::F32),
            native_pcm_requested: true,
            native_pcm: false,
            ..AudioOutputStatus::default()
        };
        let fallback_details = format_output_status_details(&fallback_status, "PCM", None);
        assert!(fallback_details.contains(&FeedbackDetailItem::Row(
            "Native PCM".to_owned(),
            "Format converted".to_owned()
        )));
        assert!(fallback_details.contains(&FeedbackDetailItem::Row(
            "Neyva DSP / volume".to_owned(),
            "Bypassed".to_owned()
        )));
        assert!(fallback_details.contains(&FeedbackDetailItem::Row(
            "ALSA mixer volume".to_owned(),
            "Not detected".to_owned()
        )));

        let fallback_with_hardware_volume = AudioOutputStatus {
            hardware_volume: true,
            ..fallback_status
        };
        let hardware_volume_details =
            format_output_status_details(&fallback_with_hardware_volume, "PCM", None);
        assert!(hardware_volume_details.contains(&FeedbackDetailItem::Row(
            "Neyva DSP / volume".to_owned(),
            "Bypassed".to_owned()
        )));
        assert!(hardware_volume_details.contains(&FeedbackDetailItem::Row(
            "ALSA mixer volume".to_owned(),
            "Available".to_owned()
        )));
    }

    #[test]
    fn output_popover_details_retain_available_data_during_negotiation() {
        let mut status = AudioOutputStatus {
            state: AudioOutputState::Ready,
            sample_rate: Some(96_000),
            channels: Some(6),
            sample_format: Some(PcmSampleFormat::S32),
            ..AudioOutputStatus::default()
        };
        let ready_details = format_output_status_details(&status, "PCM", None);
        assert!(ready_details.contains(&FeedbackDetailItem::Row(
            "Sample rate".to_owned(),
            "96 kHz".to_owned()
        )));
        assert!(ready_details.contains(&FeedbackDetailItem::Row(
            "Channels".to_owned(),
            "6 channels".to_owned()
        )));

        status.state = AudioOutputState::Connecting;
        let connecting_details = format_output_status_details(&status, "Connecting", None);
        assert!(connecting_details.contains(&FeedbackDetailItem::Row(
            "State".to_owned(),
            "Connecting".to_owned()
        )));
    }

    #[test]
    fn track_search_starts_after_three_non_whitespace_characters() {
        assert_eq!(effective_track_search_query("b"), "");
        assert_eq!(effective_track_search_query("br"), "");
        assert_eq!(effective_track_search_query(" br "), "");
        assert_eq!(effective_track_search_query("bro"), "bro");
        assert_eq!(effective_track_search_query(" broken "), "broken");
    }

    #[test]
    fn audio_restart_requirement_ignores_live_volume_changes() {
        let running = AudioOutputConfig::default();
        let current = AudioOutputConfig {
            volume: 0.35,
            ..running.clone()
        };

        assert!(!audio_restart_required(&current, &running));
    }

    #[test]
    fn audio_restart_requirement_tracks_backend_device_and_processing_changes() {
        let running = AudioOutputConfig::default();

        let backend = AudioOutputConfig {
            backend: AudioBackendKind::AlsaDirect,
            ..running.clone()
        };
        assert!(audio_restart_required(&backend, &running));

        let device = AudioOutputConfig {
            device: Some("sink:alsa_output.usb-dac.analog-stereo".to_owned()),
            ..running.clone()
        };
        assert!(audio_restart_required(&device, &running));

        let native_pcm = AudioOutputConfig {
            native_pcm: true,
            ..running.clone()
        };
        assert!(audio_restart_required(&native_pcm, &running));

        let mixer_control = AudioOutputConfig {
            mixer_control: "PCM".to_owned(),
            ..running.clone()
        };
        assert!(audio_restart_required(&mixer_control, &running));
    }

    #[test]
    fn output_device_machine_names_are_used_as_subtitles() {
        assert_eq!(
            audio_output_device_machine_name("sink:alsa_output.pci-0000_00_1f.3.analog-stereo"),
            "alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
        assert_eq!(audio_output_device_machine_name("hw:1,2"), "hw:1,2");
    }

    #[test]
    fn parses_synchronized_lyrics_and_expands_multiple_timestamps() {
        let lyrics =
            parse_lrc("[ar:Example Artist]\n[00:02.50]Second line\n[00:01.00][00:03.00]First line")
                .expect("timestamped lyrics should be parsed");

        assert_eq!(lyrics.lines.len(), 3);
        assert_eq!(lyrics.lines[0].timestamp, Some(Duration::from_secs(1)));
        assert_eq!(lyrics.lines[0].text, "First line");
        assert_eq!(
            lyrics.lines[1].timestamp,
            Some(Duration::from_millis(2_500))
        );
        assert_eq!(lyrics.lines[2].timestamp, Some(Duration::from_secs(3)));
    }

    #[test]
    fn overlapping_lyrics_keep_an_earlier_line_active_until_its_end() {
        let rows = vec![
            (Some(Duration::from_secs(1)), Some(Duration::from_secs(4))),
            (Some(Duration::from_secs(2)), Some(Duration::from_secs(3))),
        ];

        assert_eq!(
            lyrics_active_line_index(rows.clone().into_iter(), Duration::from_millis(2_500)),
            Some(1)
        );
        assert_eq!(
            lyrics_active_line_index(rows.clone().into_iter(), Duration::from_millis(3_500)),
            Some(0)
        );
        assert_eq!(
            lyrics_active_line_index(rows.into_iter(), Duration::from_secs(4)),
            None
        );
    }

    #[test]
    fn rich_timing_overlay_preserves_local_lyrics_text() {
        let local =
            parse_lrc("[00:01.20]Don't stop, believin'!").expect("local lyrics should parse");
        let rich = parse_ttml_lyrics(
            r#"<tt><body><div>
                <p begin="00:01.000" end="00:02.000">DONT STOP BELIEVIN</p>
            </div></body></tt>"#,
        )
        .expect("TTML should parse");
        let merged = merge_lyrics_timing(&local, &rich)
            .expect("matching line text should accept the timing overlay");

        assert_eq!(merged.lines[0].text, "Don't stop, believin'!");
        assert_eq!(merged.lines[0].timestamp, Some(Duration::from_secs(1)));
        assert_eq!(merged.lines[0].end_timestamp, Some(Duration::from_secs(2)));
        assert_eq!(
            lyrics_document_to_lrc(&merged).as_deref(),
            Some("[00:01.00]Don't stop, believin'!\n")
        );
    }

    #[test]
    fn rich_timing_overlay_rejects_different_line_segmentation() {
        let local = parse_lrc("[00:01.00]First line\n[00:02.00]Second line")
            .expect("local lyrics should parse");
        let rich = parse_ttml_lyrics(
            r#"<tt><body><div>
                <p begin="00:01.000" end="00:03.000">First line Second line</p>
            </div></body></tt>"#,
        )
        .expect("TTML should parse");

        assert!(!lyrics_documents_match_text(&local, &rich));
        assert!(merge_lyrics_timing(&local, &rich).is_none());
    }

    #[test]
    fn rich_lyrics_matching_uses_text_without_timestamps_or_punctuation() {
        let rich = parse_ttml_lyrics(
            r#"<tt><body><div>
                <p begin="00:01.000" end="00:02.000">Don't stop, believin'!</p>
            </div></body></tt>"#,
        )
        .expect("TTML lyrics should parse");
        let stored = parse_lrc("[00:01.00]dont stop believin").expect("LRC should parse");
        let mismatched = parse_lrc("[00:01.00]Different song").expect("LRC should parse");

        assert!(lyrics_documents_match_text(&rich, &stored));
        assert!(!lyrics_documents_match_text(&rich, &mismatched));
    }

    #[test]
    fn waveform_tooltip_position_tracks_the_cursor_and_clamps_to_the_track() {
        let duration = Duration::from_secs(240);

        assert_eq!(
            waveform_tooltip_position(0.0, 100.0, duration),
            Some(Duration::ZERO)
        );
        assert_eq!(
            waveform_tooltip_position(25.0, 100.0, duration),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            waveform_tooltip_position(50.0, 100.0, duration),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            waveform_tooltip_position(100.0, 100.0, duration),
            Some(duration)
        );
        assert_eq!(
            waveform_tooltip_position(-10.0, 100.0, duration),
            Some(Duration::ZERO)
        );
        assert_eq!(
            waveform_tooltip_position(110.0, 100.0, duration),
            Some(duration)
        );
        assert_eq!(waveform_tooltip_position(50.0, 0.0, duration), None);
        assert_eq!(waveform_tooltip_position(50.0, 100.0, Duration::ZERO), None);
        assert_eq!(waveform_tooltip_position(f64::NAN, 100.0, duration), None);
    }

    #[test]
    fn waveform_bar_count_adapts_to_the_available_width() {
        assert_eq!(waveform_bar_count(320.0, 512), 213);
        assert_eq!(waveform_bar_count(120.0, 512), 80);
        assert_eq!(waveform_bar_count(1200.0, 512), 512);
        assert_eq!(waveform_bar_count(0.0, 512), 0);
        assert_eq!(waveform_bar_count(320.0, 0), 0);
    }

    #[test]
    fn waveform_downsampling_uses_rms_energy_per_display_point() {
        let peaks = [0.0, 1.0, 0.0, 1.0];
        let points = prepare_waveform_points(&peaks, 3.0);
        let expected = f64::from(std::f32::consts::FRAC_1_SQRT_2);

        assert_eq!(points.len(), 2);
        assert!((points[0].amplitude - expected).abs() < 1.0e-6);
        assert!((points[1].amplitude - expected).abs() < 1.0e-6);
        assert_eq!(points[0].tangent, 0.0);
        assert_eq!(points[1].tangent, 0.0);
    }

    #[test]
    fn waveform_envelope_tangents_flatten_at_local_extrema() {
        let points = prepare_waveform_points(&[0.0, 1.0, 0.0], 4.5);

        assert_eq!(points.len(), 3);
        assert!(points[1].amplitude > points[0].amplitude);
        assert!(points[1].amplitude > points[2].amplitude);
        assert_eq!(points[1].tangent, 0.0);
        assert!(points.iter().all(|point| {
            point.amplitude.is_finite()
                && point.tangent.is_finite()
                && (0.0..=1.0).contains(&point.amplitude)
        }));

        let single_point = prepare_waveform_points(&[0.75], 1.5);
        assert_eq!(single_point.len(), 1);
        assert_eq!(single_point[0].amplitude, 0.75);
        assert_eq!(single_point[0].tangent, 0.0);
    }

    #[test]
    fn waveform_levels_preserve_local_loudness_changes() {
        let levels = normalize_waveform_energy(&[0.01, 0.25, 0.81, 0.0], &[1, 1, 1, 0]);

        assert!(levels[0] < levels[1]);
        assert!(levels[1] < levels[2]);
        assert_eq!(levels[2], 1.0);
        assert_eq!(levels[3], 0.0);
    }

    #[test]
    fn lyrics_highlighting_uses_the_unmodified_playback_position() {
        assert_eq!(
            lyrics_highlight_position(Duration::from_millis(200)),
            Duration::from_millis(200)
        );
        assert_eq!(
            lyrics_highlight_position(Duration::from_millis(1_000)),
            Duration::from_millis(1_000)
        );
    }

    #[test]
    fn parses_lrc_fractional_timestamp_precision() {
        assert_eq!(
            parse_lrc_timestamp("01:02.5"),
            Some(Duration::from_millis(62_500))
        );
        assert_eq!(
            parse_lrc_timestamp("01:02.53"),
            Some(Duration::from_millis(62_530))
        );
        assert_eq!(
            parse_lrc_timestamp("01:02.537"),
            Some(Duration::from_millis(62_537))
        );
        assert_eq!(parse_lrc_timestamp("01:62.53"), None);
    }

    #[test]
    fn loads_synchronized_and_plain_local_lyrics() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("song.flac");
        fs::write(&track, b"audio fixture")?;
        fs::write(
            directory.path().join("song.lrc"),
            "[invalid timestamp]ignored",
        )?;
        fs::write(
            directory.path().join("song.txt"),
            "First line\nSecond line\n",
        )?;

        let (synchronized, plain) = load_local_lyrics(&track);
        assert!(synchronized.is_none());
        let plain = plain.expect("plain text sidecar should load");
        assert_eq!(plain.lines.len(), 2);
        assert!(plain.lines.iter().all(|line| line.timestamp.is_none()));
        assert_eq!(plain.lines[0].text, "First line");
        assert_eq!(plain.lines[1].text, "Second line");

        fs::write(
            directory.path().join("song.lrc"),
            "[00:01.00]Synchronized line",
        )?;
        let (synchronized, _) = load_local_lyrics(&track);
        let lyrics = synchronized.expect("timestamped LRC sidecar should take priority");
        assert_eq!(lyrics.lines.len(), 1);
        assert_eq!(lyrics.lines[0].timestamp, Some(Duration::from_secs(1)));
        assert_eq!(lyrics.lines[0].text, "Synchronized line");
        Ok(())
    }

    #[test]
    fn recognizes_synchronized_lyrics_in_a_txt_sidecar() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("song.flac");
        fs::write(&track, b"audio fixture")?;
        fs::write(
            directory.path().join("song.txt"),
            "[00:01.00]Synchronized line\n",
        )?;

        let (synchronized, plain) = load_local_lyrics(&track);
        let synchronized = synchronized.expect("timestamped TXT lyrics should be synchronized");
        assert!(plain.is_none());
        assert!(lyrics_document_is_synchronized(&synchronized));
        assert_eq!(synchronized.lines[0].text, "Synchronized line");
        Ok(())
    }

    #[test]
    fn parses_plain_lyrics_without_timestamps() {
        let lyrics = parse_plain_lyrics("First line\n\nSecond line\n")
            .expect("plain lyrics should be parsed");

        assert_eq!(lyrics.lines.len(), 2);
        assert!(lyrics.lines.iter().all(|line| line.timestamp.is_none()));
        assert_eq!(lyrics.lines[0].text, "First line");
        assert_eq!(lyrics.lines[1].text, "Second line");
    }

    #[test]
    fn formats_short_track_durations() {
        assert_eq!(format_duration(Duration::from_secs(65)), "1:05");
    }

    #[test]
    fn formats_durations_with_hours() {
        assert_eq!(format_duration(Duration::from_secs(3_661)), "1:01:01");
    }

    #[test]
    fn playback_durations_show_only_the_units_needed_by_the_track() {
        let short_track = Duration::from_secs(4 * 60);
        assert_eq!(
            format_playback_duration(Duration::from_secs(65), short_track),
            "01:05"
        );
        assert_eq!(format_playback_duration(short_track, short_track), "04:00");

        let long_track = Duration::from_secs(2 * 3_600);
        assert_eq!(
            format_playback_duration(Duration::from_secs(65), long_track),
            "00:01:05"
        );
        assert_eq!(format_playback_duration(long_track, long_track), "02:00:00");

        let multi_day_track = Duration::from_secs(90_061);
        assert_eq!(
            format_playback_duration(Duration::from_secs(65), multi_day_track),
            "00:00:01:05"
        );
        assert_eq!(
            format_playback_duration(multi_day_track, multi_day_track),
            "01:01:01:01"
        );
    }

    #[test]
    fn total_playback_duration_is_empty_without_a_track() {
        assert_eq!(format_total_playback_duration(None), "");
        assert_eq!(
            format_total_playback_duration(Some(Duration::from_secs(4 * 60))),
            "04:00"
        );
    }

    #[test]
    fn files_track_play_action_label_matches_the_selected_row_context() {
        assert_eq!(files_track_play_action_label(0, false), "Play");
        assert_eq!(files_track_play_action_label(1, true), "Play");
        assert_eq!(
            files_track_play_action_label(2, true),
            "Play Selected Tracks"
        );
        assert_eq!(files_track_play_action_label(2, false), "Play");
    }

    #[test]
    fn track_leading_icon_name_tracks_row_hover() {
        assert_eq!(
            track_leading_icon_name("audio-x-generic-symbolic", false),
            "audio-x-generic-symbolic"
        );
        assert_eq!(
            track_leading_icon_name("audio-x-generic-symbolic", true),
            "media-playback-start-symbolic"
        );
    }

    #[test]
    fn track_row_play_action_labels_match_context_menu_items() {
        assert_eq!(track_row_play_action_label(ContextListKind::Track), "Play");
        assert_eq!(
            track_row_play_action_label(ContextListKind::Favorites),
            "Play"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::AllTracks),
            "Play"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::AlbumTrack),
            "Play"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::ArtistTrack),
            "Play"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::GenreTrack),
            "Play"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::Queue),
            "Play This Entry"
        );
        assert_eq!(
            track_row_play_action_label(ContextListKind::PlaylistTrack),
            "Play"
        );
    }

    #[test]
    fn track_row_playback_targets_preserve_their_list_context() {
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::Track,
            ),
            Some(ContextMenuTarget::TrackId(42))
        ));
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::AllTracks,
            ),
            Some(ContextMenuTarget::TrackPage {
                kind: super::TrackPageKind::AllTracks,
                track_id: 42,
            })
        ));
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::AlbumTrack,
            ),
            Some(ContextMenuTarget::TrackPage {
                kind: super::TrackPageKind::Album,
                track_id: 42,
            })
        ));
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::ArtistTrack,
            ),
            Some(ContextMenuTarget::TrackPage {
                kind: super::TrackPageKind::Artist,
                track_id: 42,
            })
        ));
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::GenreTrack,
            ),
            Some(ContextMenuTarget::TrackPage {
                kind: super::TrackPageKind::Genre,
                track_id: 42,
            })
        ));
        assert!(matches!(
            context_target_from_row_key(
                "42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::Favorites,
            ),
            Some(ContextMenuTarget::TrackId(42))
        ));
        assert!(matches!(
            context_target_from_row_key(
                "3\tSong\tDisplay path\t03:05\t/music/song.flac",
                ContextListKind::Queue,
            ),
            Some(ContextMenuTarget::QueueIndex(3))
        ));
        assert!(matches!(
            context_target_from_row_key(
                "9:42\tSong\tArtist\t03:05\t/music/song.flac",
                ContextListKind::PlaylistTrack,
            ),
            Some(ContextMenuTarget::PlaylistTrack {
                playlist_id: 9,
                track_id: 42,
            })
        ));
    }

    #[test]
    fn play_now_resumes_only_for_a_matching_playing_or_paused_track() {
        let current = Path::new("/music/current.flac");
        let other = Path::new("/music/other.flac");

        assert!(should_resume_play_now(
            Some(current),
            PlaybackStatus::Playing,
            current,
            None,
        ));
        assert!(should_resume_play_now(
            Some(current),
            PlaybackStatus::Paused,
            other,
            Some(current),
        ));
        assert!(!should_resume_play_now(
            Some(current),
            PlaybackStatus::Finished,
            current,
            None,
        ));
        assert!(!should_resume_play_now(
            Some(current),
            PlaybackStatus::Playing,
            other,
            None,
        ));
    }

    #[test]
    fn queue_scroll_target_requires_a_visible_queue_and_active_playback() {
        assert_eq!(
            queue_scroll_index_for_visible_page(
                Some("library"),
                Some("queue"),
                Some(12),
                true,
                false,
            ),
            Some(12)
        );
        assert_eq!(
            queue_scroll_index_for_visible_page(
                Some("library"),
                Some("queue"),
                Some(12),
                false,
                true,
            ),
            Some(12)
        );
        assert_eq!(
            queue_scroll_index_for_visible_page(
                Some("library"),
                Some("queue"),
                Some(12),
                false,
                false,
            ),
            None
        );
        assert_eq!(
            queue_scroll_index_for_visible_page(
                Some("settings"),
                Some("queue"),
                Some(12),
                true,
                false,
            ),
            None
        );
        assert_eq!(
            queue_scroll_index_for_visible_page(
                Some("library"),
                Some("tracks"),
                Some(12),
                true,
                false,
            ),
            None
        );
        assert_eq!(
            queue_scroll_index_for_visible_page(Some("library"), Some("queue"), None, true, false,),
            None
        );
    }

    #[test]
    fn queue_scroll_position_requires_an_existing_model_item() {
        assert_eq!(queue_scroll_position(12, 13), Some(12));
        assert_eq!(queue_scroll_position(0, 1), Some(0));
        assert_eq!(queue_scroll_position(13, 13), None);
        assert_eq!(queue_scroll_position(0, 0), None);
    }

    #[test]
    fn playback_highlight_matches_track_rows_and_queue_positions() {
        assert!(playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::Track,
            Some(42),
            None,
        ));
        assert!(playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::Favorites,
            Some(42),
            None,
        ));
        assert!(playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::AlbumTrack,
            Some(42),
            None,
        ));
        assert!(playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::ArtistTrack,
            Some(42),
            None,
        ));
        assert!(playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::GenreTrack,
            Some(42),
            None,
        ));
        assert!(!playback_row_matches(
            "42\tSong\tArtist",
            ContextListKind::Track,
            Some(41),
            None,
        ));
        assert!(playback_row_matches(
            "3\tSong\t/home/music/song.mp3",
            ContextListKind::Queue,
            None,
            Some(3),
        ));
        assert!(playback_row_matches(
            "9:42\tSong\tArtist",
            ContextListKind::PlaylistTrack,
            Some(42),
            None,
        ));
    }

    #[test]
    fn track_row_playlist_context_key_tracks_current_membership() {
        let playlists = vec![(7, "Chill Mix".to_owned()), (9, "Road Trip".to_owned())];

        assert_eq!(
            track_row_playlist_context_key(true, Some(9), 42, &playlists),
            Some("9:42".to_owned())
        );
        assert_eq!(
            track_row_playlist_context_key(true, Some(7), 42, &playlists),
            Some("7:42".to_owned())
        );
        assert_eq!(
            track_row_playlist_context_key(true, Some(11), 42, &playlists),
            None
        );
        assert_eq!(
            track_row_playlist_context_key(false, Some(9), 42, &playlists),
            None
        );
        assert_eq!(
            track_row_playlist_context_key(true, None, 42, &playlists),
            None
        );
    }

    #[test]
    fn track_row_playlist_tooltips_match_the_current_list_context() {
        let playlists = vec![(7, "Chill Mix".to_owned()), (9, "Road Trip".to_owned())];
        let single_playlist = vec![(9, "Road Trip".to_owned())];

        assert_eq!(
            track_row_playlist_tooltip(ContextListKind::Track, "42", &single_playlist),
            "Playlist: Road Trip"
        );
        assert_eq!(
            track_row_playlist_tooltip(ContextListKind::Track, "42", &[]),
            "Add to Playlist"
        );
        assert_eq!(
            track_row_playlist_tooltip(ContextListKind::Track, "42", &playlists),
            "Manage Playlists: Chill Mix, Road Trip"
        );
        assert_eq!(
            track_row_playlist_tooltip(ContextListKind::PlaylistTrack, "9:42", &playlists),
            "Remove from Playlist"
        );
        assert_eq!(
            track_row_playlist_tooltip(ContextListKind::PlaylistTrack, "9:42", &[]),
            "Add to Playlist"
        );
    }

    #[test]
    fn playlist_track_playback_does_not_show_a_playlist_success_toast() {
        assert!(!should_show_playlist_playback_success_toast(Some(42)));
        assert!(should_show_playlist_playback_success_toast(None));
    }

    #[test]
    fn queue_add_toast_message_reports_duplicate_and_partial_results() {
        assert_eq!(
            queue_add_toast_message(0, 1, "Added to queue"),
            "Already in queue"
        );
        assert_eq!(
            queue_add_toast_message(1, 1, "Added to queue"),
            "Added to queue"
        );
        assert_eq!(
            queue_add_toast_message(0, 3, "Added selected tracks to queue"),
            "Already in queue"
        );
        assert_eq!(
            queue_add_toast_message(2, 3, "Added selected tracks to queue"),
            "Added 2 of 3 tracks to queue"
        );
        assert_eq!(
            queue_add_toast_message(3, 3, "Added selected tracks to queue"),
            "Added selected tracks to queue"
        );
        assert_eq!(
            queue_add_toast_message(0, 0, "Added selected tracks to queue"),
            "No tracks to add"
        );
    }

    #[test]
    fn queue_context_action_label_uses_all_selected_tracks() {
        let first = PathBuf::from("first.flac");
        let second = PathBuf::from("second.mp3");
        let third = PathBuf::from("third.ogg");
        let queue = vec![first.clone(), second.clone()];

        assert_eq!(
            queue_context_action_label(&queue, &[first.clone(), second.clone()]),
            "Remove from Queue"
        );
        assert_eq!(
            queue_context_action_label(&queue, &[first.clone(), third.clone()]),
            "Add to Queue"
        );
        assert_eq!(
            queue_context_action_label(&queue, std::slice::from_ref(&third)),
            "Add to Queue"
        );
        assert_eq!(queue_context_action_label(&queue, &[]), "Add to Queue");
    }

    #[test]
    fn files_drag_selection_range_is_inclusive_in_both_directions() {
        assert_eq!(files_drag_selection_range(2, 5), (2, 4));
        assert_eq!(files_drag_selection_range(5, 2), (2, 4));
        assert_eq!(files_drag_selection_range(3, 3), (3, 1));
    }

    #[test]
    fn lyrics_scroll_retries_until_the_active_row_is_mapped() {
        assert!(lyrics_scroll_should_retry(true, false, true));
        assert!(lyrics_scroll_should_retry(false, true, true));
        assert!(lyrics_scroll_should_retry(false, false, false));
        assert!(!lyrics_scroll_should_retry(false, false, true));
    }

    #[test]
    fn now_playing_link_markup_escapes_text_and_keeps_internal_targets() {
        assert_eq!(
            now_playing_link_markup("A <Song> & \"title\"", "neyva://artist/42"),
            "<a href=\"neyva://artist/42\" class=\"now-playing-link\">A &lt;Song&gt; &amp; &quot;title&quot;</a>"
        );
    }

    #[test]
    fn now_playing_link_targets_match_only_the_current_internal_entity() {
        assert!(now_playing_link_target_matches(
            "neyva://artist/42",
            "artist",
            42
        ));
        assert!(!now_playing_link_target_matches(
            "neyva://album/42",
            "artist",
            42
        ));
        assert!(!now_playing_link_target_matches(
            "neyva://artist/43",
            "artist",
            42
        ));
        assert!(!now_playing_link_target_matches(
            "neyva://artist/42/extra",
            "artist",
            42
        ));
    }

    #[test]
    fn track_action_icons_follow_membership_state() {
        assert_eq!(playlist_button_icon_name(false), "bookmark-new-symbolic");
        assert_eq!(playlist_button_icon_name(true), "user-bookmarks-symbolic");
        assert_eq!(track_action_icon_opacity(false), 0.35);
        assert_eq!(track_action_icon_opacity(true), 1.0);
    }

    #[test]
    fn library_and_queue_rows_round_trip_paths_with_control_and_non_utf8_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(
            b"/home/music/song-\xff\t\n.flac".to_vec(),
        ));
        let key = crate::database::path_to_database_key(&path);
        let library_row = format!("42\tSong\tArtist · Album\t03:05\t{key}");
        let queue_row = format!("3\tSong\tDisplay path\t03:05\t{key}");

        assert_eq!(library_row.split('\t').count(), 5);
        assert_eq!(queue_row.split('\t').count(), 5);
        assert_eq!(
            track_path_from_row(&library_row, ContextListKind::Favorites),
            Some(path.clone())
        );
        assert_eq!(
            track_path_from_row(&queue_row, ContextListKind::Queue),
            Some(path)
        );
    }

    #[test]
    fn favorites_rows_resolve_the_track_file_path() {
        assert_eq!(
            track_path_from_row(
                "42\tSong\tArtist · Album\t03:05\t/home/music/song.flac",
                ContextListKind::Favorites,
            ),
            Some(PathBuf::from("/home/music/song.flac"))
        );
    }

    #[test]
    fn queue_finished_notification_only_triggers_on_finished_transition() {
        assert!(queue_finished_transition(
            PlaybackStatus::Playing,
            PlaybackStatus::Finished
        ));
        assert!(!queue_finished_transition(
            PlaybackStatus::Finished,
            PlaybackStatus::Finished
        ));
        assert!(!queue_finished_transition(
            PlaybackStatus::Stopped,
            PlaybackStatus::Stopped
        ));
        assert!(!queue_finished_transition(
            PlaybackStatus::Playing,
            PlaybackStatus::Paused
        ));
    }

    #[test]
    fn audio_format_summary_distinguishes_lossy_and_lossless_sources() {
        let flac = ScannedTrack {
            path: PathBuf::from("garden.flac"),
            title: "Garden".to_owned(),
            artist: None,
            additional_artists: Vec::new(),
            album_artist: None,
            album: None,
            release_year: None,
            genres: Vec::new(),
            disc_number: None,
            track_number: None,
            duration_ms: Some(3_000),
            sample_rate: Some(44_100),
            channels: Some(2),
            codec: Some("FLAC".to_owned()),
            bit_depth: Some(16),
            file_size_bytes: 500_000,
            modified_at_unix_ns: None,
        };
        let mp3 = ScannedTrack {
            path: PathBuf::from("concerto.mp3"),
            title: "Concerto".to_owned(),
            artist: None,
            additional_artists: Vec::new(),
            album_artist: None,
            album: None,
            release_year: None,
            genres: Vec::new(),
            disc_number: None,
            track_number: None,
            duration_ms: Some(3_000),
            sample_rate: Some(44_100),
            channels: Some(2),
            codec: Some("MP3".to_owned()),
            bit_depth: None,
            file_size_bytes: 120_000,
            modified_at_unix_ns: None,
        };

        assert_eq!(format_track_audio_info(&flac, None), "Lossless FLAC");
        assert_eq!(format_track_audio_info(&mp3, None), "Lossy MP3");

        for codec in [
            "AAC",
            "MPEG_LAYER_2",
            "MPA",
            "MPEG_AUDIO_LAYER_3",
            "EAC3",
            "VORBIS",
            "OPUS",
            "MUSEPACK8",
            "ATRAC3",
            "SPEEX",
            "AMR_NB",
            "WMA1",
            "WMA2",
            "WMA_PRO",
            "ADPCM_IMA_WAV",
            "G722",
            "G726",
            "GSM_MS",
            "ACELP",
        ] {
            let mut lossy = mp3.clone();
            lossy.codec = Some(codec.to_owned());
            assert!(
                format_track_audio_info(&lossy, None).starts_with("Lossy "),
                "Incorrect source class for {codec}"
            );
        }

        for codec in [
            "FLAC",
            "ALAC",
            "APE",
            "TTA",
            "WAVPACK",
            "WMA_LOSSLESS",
            "TRUEHD",
            "PCM",
        ] {
            let mut lossless = mp3.clone();
            lossless.codec = Some(codec.to_owned());
            assert!(
                format_track_audio_info(&lossless, None).starts_with("Lossless "),
                "Incorrect source class for {codec}"
            );
        }

        let mut wav = flac.clone();
        wav.path = PathBuf::from("concert.wav");
        wav.codec = Some("PCM_S24LE".to_owned());
        assert_eq!(format_track_audio_info(&wav, None), "Lossless WAV");
    }

    #[test]
    fn source_quality_capsules_use_semantic_color_groups() {
        assert_eq!(source_quality_capsule_label(None), "Unverified");
        assert_eq!(source_quality_badge_class(None), "feedback-pill-neutral");
        assert_eq!(
            playback_output_badge_class("Bit-Perfect"),
            "feedback-pill-neutral"
        );
        assert_eq!(
            playback_output_badge_class("Exclusive"),
            "feedback-pill-neutral"
        );
        assert_eq!(
            playback_output_badge_class("Native"),
            "feedback-pill-neutral"
        );
        assert_eq!(playback_output_badge_class("PCM"), "feedback-pill-neutral");
        assert_eq!(
            playback_output_badge_class("Error"),
            "feedback-pill-neutral"
        );

        for (verdict, class, label) in [
            (
                SourceQualityVerdict::HiRes,
                "feedback-pill-source-success",
                "Hi-Res",
            ),
            (
                SourceQualityVerdict::HiResNotConfirmed,
                "feedback-pill-source-caution",
                "Hi-Res Unconfirmed",
            ),
            (
                SourceQualityVerdict::CdQuality,
                "feedback-pill-source-success",
                "CD Quality",
            ),
            (
                SourceQualityVerdict::StandardQuality,
                "feedback-pill-source-standard",
                "Standard",
            ),
            (
                SourceQualityVerdict::HighBitrateLossy,
                "feedback-pill-source-standard",
                "High Bitrate",
            ),
            (
                SourceQualityVerdict::MediumBitrateLossy,
                "feedback-pill-source-caution",
                "Mid Bitrate",
            ),
            (
                SourceQualityVerdict::LowBitrateLossy,
                "feedback-pill-source-warning",
                "Low Bitrate",
            ),
            (
                SourceQualityVerdict::VeryLowBitrateLossy,
                "feedback-pill-source-warning",
                "Very Low Bitrate",
            ),
            (
                SourceQualityVerdict::LossyTranscodeSuspected,
                "feedback-pill-source-warning",
                "Transcoded",
            ),
            (
                SourceQualityVerdict::UpsampledTranscodeSuspected,
                "feedback-pill-source-warning",
                "Upsampled",
            ),
            (
                SourceQualityVerdict::ReducedBandwidthLossySuspected,
                "feedback-pill-source-warning",
                "Bandwidth Cut",
            ),
            (
                SourceQualityVerdict::PaddedBitDepthSuspected,
                "feedback-pill-source-warning",
                "Padded Bit Depth",
            ),
            (
                SourceQualityVerdict::Unverified,
                "feedback-pill-neutral",
                "Unverified",
            ),
        ] {
            let report = SourceQualityReport {
                source_is_lossless_codec: true,
                sample_rate: 96_000,
                channels: 2,
                sample_format: PcmSampleFormat::S24,
                analyzed_seconds: 30.0,
                analysis_windows: 351,
                estimated_bitrate_kbps: Some(1_200),
                verdict,
                spectral_cutoff_hz: None,
                cutoff_drop_db: None,
                post_cutoff_level_dbfs: None,
                high_band_level_dbfs: None,
                effective_bit_depth: (verdict == SourceQualityVerdict::PaddedBitDepthSuspected)
                    .then_some(16),
            };
            assert_eq!(source_quality_badge_class(Some(&report)), class);
            assert_eq!(source_quality_capsule_label(Some(&report)), label);
            assert_eq!(report.quality_label(), verdict.label());
            if verdict == SourceQualityVerdict::ReducedBandwidthLossySuspected {
                assert_eq!(report.quality_label(), "Bandwidth cut suspected");
            }
        }
    }

    #[test]
    fn collection_cards_use_consistent_responsive_dimensions() {
        assert_eq!(super::COLLECTION_CARD_WIDTH, 140);
        assert_eq!(super::COLLECTION_CARD_HEIGHT, 180);
        assert_eq!(super::COLLECTION_CARD_ARTWORK_SIZE, 100);
        assert_eq!(super::COLLECTION_CARD_PLACEHOLDER_ICON_SIZE, 72);
        assert_eq!(super::COLLECTION_CARD_LABEL_WIDTH_CHARS, 12);
        assert_eq!(super::collection_grid_cell_width(), 160);
        assert_eq!(
            super::COLLECTION_CARD_SHADOW_PADDING[1] + super::COLLECTION_CARD_SHADOW_PADDING[3],
            20
        );
        assert_eq!(
            super::COLLECTION_CARD_SHADOW_PADDING[0] + super::COLLECTION_CARD_SHADOW_PADDING[2],
            20
        );
        assert_eq!(
            super::COLLECTION_CARD_HEIGHT
                + super::COLLECTION_CARD_SHADOW_PADDING[0]
                + super::COLLECTION_CARD_SHADOW_PADDING[2],
            200
        );
    }

    #[test]
    fn main_navigation_sidebar_width_respects_fraction_and_constraints() {
        assert_eq!(super::main_navigation_sidebar_width(800), 180);
        assert_eq!(super::main_navigation_sidebar_width(1200), 216);
        assert_eq!(super::main_navigation_sidebar_width(1920), 220);
    }

    #[test]
    fn collection_grid_uses_monitor_friendly_window_geometry() {
        let sidebar_width = super::main_navigation_sidebar_width(super::WINDOW_DEFAULT_WIDTH);
        let default_page_width = super::collection_page_available_width(
            super::WINDOW_DEFAULT_WIDTH,
            sidebar_width,
            false,
        );
        let minimum_page_width = super::collection_page_available_width(800, 0, true);
        let fullscreen_page_width = super::collection_page_available_width(1920, 220, false);

        assert_eq!(super::WINDOW_MINIMUM_WIDTH, 800);
        assert_eq!(super::WINDOW_MINIMUM_HEIGHT, 600);
        assert_eq!(super::WINDOW_DEFAULT_WIDTH, 1200);
        assert_eq!(super::WINDOW_DEFAULT_HEIGHT, 750);
        let minimum_sidebar_width = super::MAIN_NAV_SIDEBAR_MIN_WIDTH.round() as i32;
        let minimum_sidebar_page_width = super::collection_page_available_width(
            super::WINDOW_DEFAULT_WIDTH,
            minimum_sidebar_width,
            false,
        );

        assert_eq!(sidebar_width, 216);
        assert_eq!(default_page_width, 960);
        assert_eq!(
            super::collection_grid_layout_geometry(default_page_width),
            (5, 960)
        );
        assert_eq!(minimum_sidebar_page_width, 996);
        assert_eq!(
            super::collection_grid_layout_geometry(minimum_sidebar_page_width),
            (6, 996)
        );
        assert_eq!(minimum_page_width, 776);
        assert_eq!(fullscreen_page_width, 1176);
        assert_eq!(
            super::collection_grid_columns_for_available_width(minimum_page_width),
            4
        );
        assert_eq!(
            super::collection_grid_columns_for_available_width(default_page_width),
            5
        );
        assert_eq!(
            super::collection_grid_columns_for_available_width(fullscreen_page_width),
            7
        );
        assert_eq!(super::collection_grid_minimum_width_for_columns(4), 656);
        assert_eq!(super::collection_grid_minimum_width_for_columns(5), 816);
        assert_eq!(super::collection_grid_minimum_width_for_columns(7), 1136);
    }

    #[test]
    fn collection_grid_layout_geometry_matches_available_width() {
        assert_eq!(super::collection_grid_layout_geometry(776), (4, 776));
        assert_eq!(super::collection_grid_layout_geometry(960), (5, 960));
        assert_eq!(super::collection_grid_layout_geometry(1176), (7, 1176));
    }

    #[test]
    fn collection_grid_cards_expand_to_fill_available_columns() {
        assert_eq!(super::collection_grid_cell_width(), 160);
        assert_eq!(super::COLLECTION_GRID_MIN_COLUMNS, 3);
        assert_eq!(
            super::collection_grid_minimum_width_for_columns(super::COLLECTION_GRID_MIN_COLUMNS),
            496
        );
        for columns in (super::COLLECTION_GRID_MIN_COLUMNS + 1)..=super::COLLECTION_GRID_MAX_COLUMNS
        {
            let required_width = super::collection_grid_minimum_width_for_columns(columns);
            assert_eq!(
                super::collection_grid_columns_for_available_width(required_width - 1),
                columns - 1
            );
            assert_eq!(
                super::collection_grid_columns_for_available_width(required_width),
                columns
            );
        }
        assert_eq!(
            super::collection_grid_card_width_for_available_width(776),
            170
        );
        assert_eq!(
            super::collection_grid_card_width_for_available_width(960),
            168
        );
        assert_eq!(
            super::collection_grid_card_width_for_available_width(996),
            143
        );
        assert_eq!(
            super::collection_grid_card_width_for_available_width(1176),
            145
        );
        for available_width in 776..=1176 {
            assert!(
                super::collection_grid_card_width_for_available_width(available_width)
                    >= super::COLLECTION_CARD_WIDTH
            );
        }
        assert_eq!(super::collection_grid_columns_for_available_width(800), 4);
        assert_eq!(super::collection_grid_columns_for_available_width(900), 5);
        assert_eq!(super::collection_grid_columns_for_available_width(1000), 6);
        assert_eq!(super::collection_grid_columns_for_available_width(1200), 7);
        assert_eq!(
            super::collection_page_available_width(1061, 191, false),
            846
        );
        assert_eq!(
            super::collection_grid_columns_for_available_width(
                super::collection_page_available_width(1061, 191, false)
            ),
            5
        );
        assert_eq!(
            super::collection_grid_columns_for_available_width(
                super::collection_page_available_width(1060, 0, true)
            ),
            6
        );
    }

    #[test]
    fn page_gutters_are_minimal_and_preserve_native_adwaita_card_shadows() {
        const {
            assert!(super::PAGE_CONTENT_MARGIN <= 12);
            assert!(super::PAGE_CONTENT_MARGIN >= super::CARD_SHADOW_GUTTER);
            assert!(super::PAGE_SECTION_SPACING >= 12);
        }
    }

    #[test]
    fn collection_viewports_use_native_adwaita_card_surfaces() {
        assert_eq!(
            super::COLLECTION_VIEWPORT_CSS_CLASSES,
            ["card", "collection-viewport"]
        );
        assert_eq!(super::COLLECTION_VIEWPORT_CONTENT_INSET, 8);
        assert_eq!(super::COLLECTION_VIEWPORT_ALIGNMENT, gtk::Align::Start);
    }

    #[test]
    fn collection_grid_styles_preserve_native_child_padding_and_card_hover() {
        assert_eq!(super::CARD_SHADOW_GUTTER, 12);
        assert_eq!(super::COLLECTION_CARD_SHADOW_PADDING, [8, 10, 12, 10]);
        assert_eq!(super::COLLECTION_GRID_SPACING, 0);
        assert_eq!(
            super::collection_grid_css_text(),
            ".collection-viewport-scroll, .collection-viewport-scroll listview.view, .collection-grid.view { background-color: transparent; }\n.collection-grid { border-spacing: 0px; }\n.collection-grid > child { padding: 8px 10px 12px 10px; }\n.collection-grid > child:hover > .card { background-color: alpha(@theme_fg_color, 0.08); }"
        );
    }

    #[test]
    fn collection_viewport_surface_uses_native_adwaita_defaults_in_both_modes() {
        let light = super::now_playing_theme_css(false);
        let dark = super::now_playing_theme_css(true);

        assert!(!light.contains(".collection-viewport.card"));
        assert!(!dark.contains(".collection-viewport.card"));
    }

    #[test]
    fn now_playing_cards_keep_native_adwaita_border_and_shadow() {
        let light = super::now_playing_theme_css(false);
        let dark = super::now_playing_theme_css(true);

        assert!(light.contains("background-color: rgba(255, 255, 255, 0.34);"));
        assert!(dark.contains("background-color: rgba(48, 52, 60, 0.34);"));
        for css in [&light, &dark] {
            assert!(!css.contains("border:"));
            assert!(!css.contains("box-shadow"));
            assert!(!css.contains("border-radius"));
        }
    }

    #[test]
    fn accent_color_css_uses_the_full_gnome_background_palette() {
        for (preference, expected) in [
            (AccentColorPreference::Blue, "rgb(53, 132, 228)"),
            (AccentColorPreference::Teal, "rgb(33, 144, 164)"),
            (AccentColorPreference::Green, "rgb(58, 148, 74)"),
            (AccentColorPreference::Yellow, "rgb(200, 136, 0)"),
            (AccentColorPreference::Orange, "rgb(237, 91, 0)"),
            (AccentColorPreference::Red, "rgb(230, 45, 66)"),
            (AccentColorPreference::Pink, "rgb(213, 97, 153)"),
            (AccentColorPreference::Purple, "rgb(145, 65, 172)"),
            (AccentColorPreference::Slate, "rgb(111, 131, 150)"),
        ] {
            let (_, components) = accent_color_data(preference)
                .expect("custom GNOME accent preference should have RGB components");
            assert_eq!(accent_color_css_value(components), expected);
        }
    }

    #[test]
    fn collection_load_more_only_reveals_at_the_scroll_end() {
        assert!(!super::collection_load_more_is_at_end(
            0.0, 2000.0, 600.0, 40.0, false
        ));
        assert!(super::collection_load_more_is_at_end(
            1400.0, 2000.0, 600.0, 40.0, false
        ));
        assert!(super::collection_load_more_is_at_end(
            1400.0, 2000.0, 560.0, 40.0, true
        ));
        assert!(!super::collection_load_more_is_at_end(
            1350.0, 2000.0, 560.0, 40.0, true
        ));
        assert!(super::collection_load_more_is_at_end(
            0.0, 400.0, 600.0, 40.0, false
        ));
    }

    #[test]
    fn custom_accent_css_supports_the_legacy_gtk_theming_api() {
        let components = (53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0);
        let palette = super::accent_palette(components, false);
        let css = super::accent_preference_css_for_custom_properties(palette, false);
        let background = super::accent_color_css_value(palette.background);
        let foreground = super::accent_color_css_value(palette.foreground);
        let standalone = super::accent_color_css_value(palette.standalone);

        assert!(css.contains(".accent, .now-playing-link-hover, link, link:link, link:visited"));
        assert!(css.contains(&format!("color: {standalone}")));
        assert!(css.contains(".suggested-action, button.suggested-action"));
        assert!(css.contains(".suggested-action label, .suggested-action image"));
        assert!(
            css.contains("check:checked, radio:checked, switch:checked, button.toggle:checked")
        );
        assert!(css.contains("scale > trough > highlight"));
        assert!(css.contains("progressbar:not(.osd) > trough > progress"));
        assert!(css.contains("levelbar > trough > block.high:not(.full)"));
        assert!(css.contains("textview text selection, entry text selection"));
        assert!(
            css.contains("listview > row:selected, list:not(.navigation-sidebar) > row:selected, gridview > child:selected")
        );
        assert!(css.contains(
            "listview > row:selected:hover, list:not(.navigation-sidebar) > row:selected:hover"
        ));
        assert!(css.contains(
            "listview > row:selected:active, list:not(.navigation-sidebar) > row:selected:active"
        ));
        assert!(css.contains(&format!(
            ".track-equalizer-bar {{ background-color: {standalone}; }}"
        )));
        assert!(css.contains(&format!(
            ".now-playing-lyrics-panel label.lyrics-active-accent {{ color: {standalone}; }}"
        )));
        assert!(css.contains(&format!(
            "button.accent-swatch:checked {{ outline-color: {standalone}; }}"
        )));
        assert!(css.contains(&format!(
            "listview > row:selected, list:not(.navigation-sidebar) > row:selected, gridview > child:selected {{ background-color: alpha({background}, 0.25); }}"
        )));
        assert!(!css.contains(".library-sidebar"));
        assert!(css.contains("button:focus, checkbutton:focus, radiobutton:focus, switch:focus"));
        assert!(css.contains("label.now-playing-link-enabled:focus-visible link.now-playing-link"));
        assert!(css.contains(
            "label.now-playing-artist-link link.now-playing-link, label.now-playing-album-link link.now-playing-link"
        ));
        assert!(css.contains("text-decoration-line: none;"));
        assert!(css.contains("gridview > child:selected:hover"));
        assert!(css.contains("gridview > child:selected:active"));
        assert!(css.contains(&format!(
            ".suggested-action {{ background-color: {background}; border-color: {background}; color: {foreground}; }}"
        )));
        assert!(css.contains("button.playback-primary-control image { color: #ffffff; }"));
        assert!(css.contains(".playback-active-track"));
        assert!(css.contains(
            "listview > row:selected > .track-row.playback-active-track { background-color: transparent; }"
        ));
        assert!(!css.contains("neyva-playback-highlight-blink"));
        assert!(!css.contains("animation:"));
        assert!(!css.contains("@define-color"));
        assert!(!css.contains("var("));
    }

    #[test]
    fn system_and_custom_accents_style_the_same_states() {
        let palette = super::accent_palette((53.0 / 255.0, 132.0 / 255.0, 228.0 / 255.0), false);
        let system = super::system_accent_preference_css_for_custom_properties(true);
        let custom = super::accent_preference_css_for_custom_properties(palette, true);

        for selector in [
            ".now-playing-link-hover, .now-playing-lyrics-panel label.lyrics-active-accent",
            "label.now-playing-link-hover link.now-playing-link",
            "label.now-playing-link-enabled:focus-visible link.now-playing-link",
            "label.now-playing-artist-link link.now-playing-link",
            "label.now-playing-album-link link.now-playing-link",
            "textview text selection, entry text selection",
            "button.accent-swatch:checked",
            ".track-equalizer-bar",
            "button.playback-primary-control image",
            ".playback-active-track",
            "listview > row:selected > .track-row.playback-active-track",
            ".files-browser-row.playback-active-track",
        ] {
            assert!(custom.contains(selector), "custom accent misses {selector}");
            assert!(system.contains(selector), "system accent misses {selector}");
        }

        assert!(custom.contains(
            ":root { --accent-bg-color: rgb(53, 132, 228); --accent-fg-color: rgb(255, 255, 255); }"
        ));
        assert!(custom.contains("var(--accent-color)"));
        assert!(custom.contains("var(--accent-bg-color)"));
        assert!(custom.contains("var(--accent-fg-color)"));
        assert!(custom.contains(
            "background-color: color-mix(in srgb, var(--accent-bg-color) 16%, transparent);"
        ));
        assert!(!custom.contains(".suggested-action, button.suggested-action"));
        assert!(!custom.contains("check:checked, radio:checked, switch:checked"));
        assert!(!custom.contains("scale > trough > highlight"));
        assert!(!custom.contains(
            "listview > row:selected, list:not(.navigation-sidebar) > row:selected, gridview > child:selected"
        ));
        assert!(!custom.contains("neyva-playback-highlight-blink"));
        assert!(!system.contains("neyva-playback-highlight-blink"));
        assert!(!system.contains(":root"));
        assert!(system.contains("var(--accent-color)"));
        assert!(system.contains("var(--accent-bg-color)"));
        assert!(!system.contains("@accent_bg_color"));
        assert!(!system.contains("rgb(53, 132, 228)"));

        let legacy_system = super::system_accent_preference_css_for_custom_properties(false);
        let legacy_custom = super::accent_preference_css_for_custom_properties(palette, false);
        assert!(legacy_system.contains("background-color: @accent_bg_color"));
        assert!(legacy_system.contains("color: @accent_color"));
        assert!(
            legacy_system.contains("listview > row:selected > .track-row.playback-active-track")
        );
        assert!(
            legacy_custom.contains("listview > row:selected > .track-row.playback-active-track")
        );
        assert!(legacy_custom.contains("listview > row:selected"));
        assert!(legacy_custom.contains("scale > trough > highlight"));
        assert!(legacy_system.contains("list:not(.navigation-sidebar) > row:selected"));
        assert!(legacy_custom.contains("list:not(.navigation-sidebar) > row:selected"));
        assert!(legacy_system.contains("text-decoration-line: none;"));
        assert!(legacy_custom.contains("text-decoration-line: none;"));
        assert!(!legacy_system.contains(".library-sidebar"));
        assert!(!legacy_custom.contains(".library-sidebar"));
    }

    #[test]
    fn system_accent_swatch_uses_the_desktop_accent_color() {
        let css = super::accent_swatch_css();

        assert!(css.contains("button.accent-swatch-system"));
        assert!(css.contains("background: @accent_bg_color"));
        assert!(!css.contains("linear-gradient"));
    }

    #[test]
    fn custom_accent_palettes_match_libadwaita_standalone_colors() {
        let to_rgb8 = |components: (f32, f32, f32)| {
            (
                (components.0 * 255.0).round() as u8,
                (components.1 * 255.0).round() as u8,
                (components.2 * 255.0).round() as u8,
            )
        };

        for (preference, light, dark) in [
            (AccentColorPreference::Blue, (4, 97, 190), (129, 208, 255)),
            (AccentColorPreference::Teal, (0, 113, 132), (123, 223, 244)),
            (AccentColorPreference::Green, (21, 119, 46), (141, 230, 152)),
            (AccentColorPreference::Yellow, (144, 83, 0), (255, 192, 87)),
            (AccentColorPreference::Orange, (182, 34, 0), (255, 156, 91)),
            (AccentColorPreference::Red, (192, 0, 35), (255, 136, 140)),
            (AccentColorPreference::Pink, (162, 50, 108), (255, 160, 216)),
            (
                AccentColorPreference::Purple,
                (137, 57, 164),
                (251, 167, 255),
            ),
            (
                AccentColorPreference::Slate,
                (82, 102, 120),
                (187, 209, 229),
            ),
        ] {
            let (_, background) = super::accent_color_data(preference)
                .expect("custom accent preference should have an RGB background");
            for (is_dark, expected) in [(false, light), (true, dark)] {
                let palette = super::accent_palette(background, is_dark);
                assert_eq!(to_rgb8(palette.standalone), expected);
                assert_eq!(palette.background, background);
                assert_eq!(palette.foreground, (1.0, 1.0, 1.0));

                let css = super::accent_preference_css_for_custom_properties(palette, true);
                assert!(css.contains(
                    ".track-equalizer-bar {\n    background-color: var(--accent-color);"
                ));
                assert!(css.contains(
                    ".now-playing-link-hover, .now-playing-lyrics-panel label.lyrics-active-accent"
                ));
                assert!(!css.contains(".library-sidebar"));
            }
        }
    }

    #[test]
    fn accent_color_css_values_preserve_float_precision() {
        assert_eq!(
            super::accent_color_css_value((0.5, 0.25, 1.0)),
            "rgb(127.5, 63.75, 255)"
        );
    }

    #[test]
    fn bright_custom_accents_use_a_dark_foreground() {
        let palette = super::accent_palette((1.0, 0.9, 0.1), false);
        assert_eq!(palette.foreground, (0.0, 0.0, 0.0));
        assert!(super::color_contrast_ratio(palette.foreground, palette.background) >= 3.0);
    }

    #[test]
    fn source_quality_capsule_colors_follow_the_active_color_scheme() {
        let light_css = super::source_quality_capsule_theme_css(false);
        let dark_css = super::source_quality_capsule_theme_css(true);

        assert!(light_css.contains("color: #267a3e"));
        assert!(light_css.contains("color: #1769aa"));
        assert!(light_css.contains("color: #805c00"));
        assert!(light_css.contains("color: #ad4b10"));
        assert!(dark_css.contains("color: #8bd99a"));
        assert!(dark_css.contains("color: #80bfff"));
        assert!(dark_css.contains("color: #f5d76e"));
        assert!(dark_css.contains("color: #ffad70"));
        assert!(!light_css.contains("#8bd99a"));
        assert!(!dark_css.contains("#267a3e"));
    }

    #[test]
    fn now_playing_background_keeps_blur_without_an_edge_outline() {
        let light = super::now_playing_theme_css(false);
        let dark = super::now_playing_theme_css(true);

        for css in [&light, &dark] {
            assert!(css.contains(".now-playing-background {"));
            assert!(css.contains("filter: blur(5px);"));
            assert!(css.contains("opacity: 0.32;"));
            assert!(!css.contains("border-radius:"));
            assert!(!css.contains("border:"));
            assert!(!css.contains("outline:"));
            assert!(!css.contains("box-shadow:"));
        }
    }

    #[test]
    fn now_playing_glass_styles_follow_the_active_color_scheme() {
        let light_css = super::now_playing_theme_css(false);
        let dark_css = super::now_playing_theme_css(true);

        assert!(light_css.contains("rgba(255, 255, 255, 0.10)"));
        assert!(light_css.contains("rgba(255, 255, 255, 0.34)"));
        assert!(dark_css.contains("rgba(12, 15, 21, 0.20)"));
        assert!(dark_css.contains("rgba(48, 52, 60, 0.34)"));
    }

    #[test]
    fn now_playing_card_gaps_match_in_wide_and_compact_layouts() {
        for compact in [false, true] {
            assert_eq!(
                super::now_playing_content_spacing(compact) + super::NOW_PLAYING_HERO_BOTTOM_INSET,
                super::now_playing_hero_spacing(compact)
            );
        }
    }

    #[test]
    fn now_playing_page_scrolls_when_vertical_space_is_constrained() {
        assert_eq!(
            super::now_playing_page_scroll_policy(),
            gtk::PolicyType::Automatic
        );
    }

    #[test]
    fn page_scroll_fallback_matches_native_scroll_units_and_bounds() {
        let wheel = super::page_scroll_adjustment_target(
            10.0,
            0.0,
            300.0,
            100.0,
            1.0,
            gtk::gdk::ScrollUnit::Wheel,
        )
        .expect("A wheel detent should advance the page adjustment");
        assert!((wheel - (10.0 + 100.0_f64.powf(2.0 / 3.0))).abs() < 1e-9);

        let surface = super::page_scroll_adjustment_target(
            10.0,
            0.0,
            300.0,
            100.0,
            8.0,
            gtk::gdk::ScrollUnit::Surface,
        )
        .expect("A surface scroll should preserve its pixel delta");
        assert!((surface - 30.0).abs() < 1e-9);

        assert_eq!(
            super::page_scroll_adjustment_target(
                0.0,
                0.0,
                300.0,
                100.0,
                -1.0,
                gtk::gdk::ScrollUnit::Wheel,
            ),
            None
        );
        assert_eq!(
            super::page_scroll_adjustment_target(
                200.0,
                0.0,
                300.0,
                100.0,
                1.0,
                gtk::gdk::ScrollUnit::Surface,
            ),
            None
        );
        assert_eq!(
            super::page_scroll_adjustment_target(
                10.0,
                0.0,
                300.0,
                100.0,
                0.0,
                gtk::gdk::ScrollUnit::Surface,
            ),
            None
        );
    }

    #[test]
    fn lyrics_fade_mask_tracks_only_the_scrollable_edges() {
        let at_top = super::lyrics_fade_mask_edges(0.0, 0.0, 500.0, 150.0);
        assert_eq!(
            at_top,
            super::LyricsFadeEdges {
                top: false,
                bottom: true
            }
        );

        let in_middle = super::lyrics_fade_mask_edges(175.0, 0.0, 500.0, 150.0);
        assert_eq!(
            in_middle,
            super::LyricsFadeEdges {
                top: true,
                bottom: true
            }
        );

        let at_bottom = super::lyrics_fade_mask_edges(350.0, 0.0, 500.0, 150.0);
        assert_eq!(
            at_bottom,
            super::LyricsFadeEdges {
                top: true,
                bottom: false
            }
        );

        let no_overflow = super::lyrics_fade_mask_edges(0.0, 0.0, 150.0, 150.0);
        assert_eq!(no_overflow, super::LyricsFadeEdges::default());
    }

    #[test]
    fn lyrics_fade_mask_keeps_the_non_scrolling_edge_fully_visible() {
        let top_only = super::lyrics_fade_mask_stops(
            150.0,
            super::LyricsFadeEdges {
                top: true,
                bottom: false,
            },
        );
        assert_eq!(top_only.first(), Some(&(0.0, 0.0)));
        assert_eq!(top_only.last(), Some(&(1.0, 1.0)));

        let bottom_only = super::lyrics_fade_mask_stops(
            150.0,
            super::LyricsFadeEdges {
                top: false,
                bottom: true,
            },
        );
        assert_eq!(bottom_only.first(), Some(&(0.0, 1.0)));
        assert_eq!(bottom_only.last(), Some(&(1.0, 0.0)));
    }

    #[test]
    fn source_popover_keeps_codec_identity_separate_from_signal_assessment() {
        let track = ScannedTrack {
            path: PathBuf::from("fake-hi-res.flac"),
            title: "Fake Hi-Res".to_owned(),
            artist: None,
            additional_artists: Vec::new(),
            album_artist: None,
            album: None,
            release_year: None,
            genres: Vec::new(),
            disc_number: None,
            track_number: None,
            duration_ms: Some(30_000),
            sample_rate: Some(96_000),
            channels: Some(2),
            codec: Some("FLAC".to_owned()),
            bit_depth: Some(24),
            file_size_bytes: 4_700_000,
            modified_at_unix_ns: None,
        };
        let report = SourceQualityReport {
            source_is_lossless_codec: true,
            sample_rate: 96_000,
            channels: 2,
            sample_format: PcmSampleFormat::S24,
            analyzed_seconds: 30.0,
            analysis_windows: 350,
            estimated_bitrate_kbps: Some(1_200),
            verdict: crate::audio::SourceQualityVerdict::UpsampledTranscodeSuspected,
            spectral_cutoff_hz: Some(22_000),
            cutoff_drop_db: Some(28.5),
            post_cutoff_level_dbfs: Some(-94.0),
            high_band_level_dbfs: Some(-96.0),
            effective_bit_depth: Some(16),
        };
        assert_eq!(
            format_track_audio_info(&track, Some(&report)),
            "Lossless FLAC"
        );
        assert_eq!(source_quality_capsule_label(Some(&report)), "Upsampled");
        assert_eq!(
            source_quality_badge_class(Some(&report)),
            "feedback-pill-source-warning"
        );
        let details = format_source_quality_details(Some(&track), Some(&report));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Codec".to_owned(),
            "Lossless FLAC".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Sample format".to_owned(),
            "24-bit PCM".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Effective bit depth".to_owned(),
            "16-bit (stored as 24-bit)".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Sample rate".to_owned(),
            "96 kHz".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Assessment".to_owned(),
            "Transcode suspected".to_owned()
        )));
        assert!(details.contains(&FeedbackDetailItem::Row(
            "Spectral cutoff".to_owned(),
            "22.0 kHz".to_owned()
        )));
        let metadata_only_details = format_source_quality_details(Some(&track), None);
        assert!(metadata_only_details.contains(&FeedbackDetailItem::Row(
            "Sample rate".to_owned(),
            "96 kHz".to_owned()
        )));
        assert!(metadata_only_details.contains(&FeedbackDetailItem::Row(
            "Assessment".to_owned(),
            "Unverified".to_owned()
        )));
        assert!(details.iter().any(|item| matches!(
            item,
            FeedbackDetailItem::Note(note) if note.contains("cannot prove")
        )));
    }
    #[test]
    fn playback_space_shortcut_yields_to_text_inputs() {
        assert!(super::playback_space_shortcut_allowed(false));
        assert!(!super::playback_space_shortcut_allowed(true));
    }
}
