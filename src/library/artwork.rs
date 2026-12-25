use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use gdk_pixbuf::prelude::*;
use gtk::glib;
use gtk::prelude::*;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardVisualKey};

const ARTWORK_SIZE: i32 = 256;
const MIN_REMOTE_COVER_DIMENSION: u32 = 300;
const MAX_EMBEDDED_ARTWORK_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODED_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_DECODED_IMAGE_DIMENSION: i32 = 16_384;
const REQUEST_CAPACITY: usize = 32;
const MAX_RESULTS_PER_POLL: usize = 4;
const MEMORY_CACHE_LIMIT: usize = 32 * 1024 * 1024;
const MEMORY_CACHE_ENTRY_LIMIT: usize = 256;
const DISK_CACHE_LIMIT: u64 = 256 * 1024 * 1024;
const DISK_CACHE_TARGET: u64 = 192 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(120);
const REMOTE_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const COVER_CACHE_VALIDATION_VERSION: u8 = 1;
const MUSICBRAINZ_REQUEST_INTERVAL: Duration = Duration::from_millis(1_100);
const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REMOTE_IMAGE_BYTES: u64 = 12 * 1024 * 1024;
const MUSICBRAINZ_RELEASE_API: &str = "https://musicbrainz.org/ws/2/release/";
const COVER_ART_ARCHIVE_API: &str = "https://coverartarchive.org/release/";
const USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "/",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);
const COVER_NAMES: &[&str] = &[
    "cover.jpg",
    "cover.jpeg",
    "cover.png",
    "cover.webp",
    "folder.jpg",
    "folder.jpeg",
    "folder.png",
    "folder.webp",
    "front.jpg",
    "front.jpeg",
    "front.png",
    "front.webp",
    "album.jpg",
    "album.jpeg",
    "album.png",
    "album.webp",
    "albumart.jpg",
    "albumart.jpeg",
    "albumart.png",
    "albumart.webp",
    "albumartsmall.jpg",
    "artwork.jpg",
    "artwork.jpeg",
    "artwork.png",
    "artwork.webp",
];

struct ArtworkBinding {
    track_path: PathBuf,
    track_paths: Vec<PathBuf>,
    search_online: bool,
    track_metadata: Option<crate::database::ScannedTrack>,
    search_identity: Option<(String, String)>,
    save_to_track: bool,
    force_refresh: bool,
}

struct ArtworkRequest {
    track_path: PathBuf,
    track_paths: Vec<PathBuf>,
    track_metadata: Option<crate::database::ScannedTrack>,
    search_identity: Option<(String, String)>,
    save_to_track: bool,
    cache_dir: PathBuf,
    request_id: u64,
    search_online: bool,
    publish_for_playback: bool,
    auto_save_metadata: Arc<AtomicBool>,
}

struct ArtworkResult {
    track_path: PathBuf,
    pixels: Option<ArtworkPixels>,
    resolved_path: Option<PathBuf>,
    source: Option<ResolvedArtworkSource>,
    publish_for_playback: bool,
}

#[derive(Clone)]
struct ArtworkPixels {
    width: i32,
    height: i32,
    rgba: Arc<[u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolvedArtworkSource {
    Embedded,
    File,
    Remote,
}

struct ResolvedArtwork {
    path: Option<PathBuf>,
    pixels: ArtworkPixels,
    source: ResolvedArtworkSource,
}

#[derive(Deserialize)]
struct LegacyRemoteCacheMetadata {
    checked_at_unix: u64,
    found: bool,
    #[serde(default)]
    cover_validation_version: u8,
}

#[derive(Default)]
struct MusicBrainzRequestGate {
    last_request: Option<Instant>,
    retry_after: Option<Instant>,
}

static REMOTE_CACHE_WRITE_LOCK: Mutex<()> = Mutex::new(());
static REMOTE_CACHE_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
static ARTWORK_CACHE_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
static ARTWORK_DISK_CACHE_PRUNE_LOCK: Mutex<()> = Mutex::new(());
static MUSICBRAINZ_CLIENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
static MUSICBRAINZ_GATE: Mutex<MusicBrainzRequestGate> = Mutex::new(MusicBrainzRequestGate {
    last_request: None,
    retry_after: None,
});

#[derive(Clone)]
struct CacheEntry {
    pixels: Option<ArtworkPixels>,
    resolved_path: Option<PathBuf>,
    source: Option<ResolvedArtworkSource>,
    playback_compatible: bool,
    loaded_at: Instant,
}

struct ImageBinding {
    id: u64,
    widget: glib::WeakRef<gtk::Widget>,
}

struct ArtworkCache {
    entries: HashMap<PathBuf, CacheEntry>,
    recency: VecDeque<PathBuf>,
    bytes: usize,
}

impl ArtworkCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            recency: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &Path) -> Option<CacheEntry> {
        let entry = self.entries.get(key)?.clone();
        self.touch(key);
        Some(entry)
    }

    fn touch(&mut self, key: &Path) {
        self.recency.retain(|entry| entry != key);
        self.recency.push_back(key.to_path_buf());
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.recency.clear();
        self.bytes = 0;
    }

    fn insert(
        &mut self,
        key: PathBuf,
        pixels: Option<ArtworkPixels>,
        resolved_path: Option<PathBuf>,
        source: Option<ResolvedArtworkSource>,
        playback_compatible: bool,
    ) {
        if let Some(previous) = self.entries.remove(&key)
            && let Some(previous) = previous.pixels
        {
            self.bytes = self.bytes.saturating_sub(previous.rgba.len());
        }

        if let Some(pixels) = &pixels {
            self.bytes = self.bytes.saturating_add(pixels.rgba.len());
        }
        self.entries.insert(
            key.clone(),
            CacheEntry {
                pixels,
                resolved_path,
                source,
                playback_compatible,
                loaded_at: Instant::now(),
            },
        );
        self.touch(&key);

        while self.bytes > MEMORY_CACHE_LIMIT || self.entries.len() > MEMORY_CACHE_ENTRY_LIMIT {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest)
                && let Some(pixels) = entry.pixels
            {
                self.bytes = self.bytes.saturating_sub(pixels.rgba.len());
            }
        }
    }
}

pub(crate) struct ArtworkLoader {
    sender: Option<SyncSender<ArtworkRequest>>,
    receiver: Receiver<ArtworkResult>,
    workers: Vec<JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
    waiting: VecDeque<ArtworkRequest>,
    cache_dir: PathBuf,
    cache: ArtworkCache,
    pending: HashSet<PathBuf>,
    bindings: HashMap<PathBuf, Vec<ImageBinding>>,
    auto_save_metadata: Arc<AtomicBool>,
    next_id: u64,
}

impl ArtworkLoader {
    pub(crate) fn new(worker_count: usize, auto_save_metadata: bool) -> Result<Self> {
        let directories = ProjectDirs::from("io", "github", "Neyva")
            .context("Could not determine the artwork cache directory")?;
        let cache_dir = directories.cache_dir().join("artwork");
        let _cache_guard = crate::cache::cache_io_read_guard();
        fs::create_dir_all(&cache_dir)
            .with_context(|| format!("Could not create artwork cache {}", cache_dir.display()))?;
        migrate_legacy_remote_cache_files(&cache_dir);
        migrate_png_cache(&cache_dir);
        drop(_cache_guard);

        let (request_sender, request_receiver) =
            mpsc::sync_channel::<ArtworkRequest>(REQUEST_CAPACITY);
        let request_receiver = Arc::new(Mutex::new(request_receiver));
        let (result_sender, result_receiver) = mpsc::channel::<ArtworkResult>();
        let prune_counter = Arc::new(AtomicUsize::new(0));
        let stopping = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(worker_count.max(1));

        for index in 0..worker_count.max(1) {
            let requests = Arc::clone(&request_receiver);
            let results = result_sender.clone();
            let counter = Arc::clone(&prune_counter);
            let worker_stopping = Arc::clone(&stopping);
            let worker = thread::Builder::new()
                .name(format!("neyva-artwork-{index}"))
                .spawn(move || {
                    loop {
                        let message = {
                            let requests = requests
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            requests.recv()
                        };
                        let Ok(request) = message else {
                            break;
                        };
                        if worker_stopping.load(Ordering::Acquire) {
                            break;
                        }

                        let artwork = load_artwork(&request);
                        if worker_stopping.load(Ordering::Acquire) {
                            break;
                        }
                        if counter.fetch_add(1, Ordering::Relaxed).is_multiple_of(32) {
                            prune_disk_cache(&request.cache_dir);
                        }
                        let _ = results.send(ArtworkResult {
                            track_path: request.track_path,
                            pixels: artwork.as_ref().map(|resolved| resolved.pixels.clone()),
                            resolved_path: artwork
                                .as_ref()
                                .and_then(|resolved| resolved.path.clone()),
                            source: artwork.as_ref().map(|resolved| resolved.source),
                            publish_for_playback: request.publish_for_playback,
                        });
                    }
                })
                .context("Failed to start an artwork worker")?;
            workers.push(worker);
        }

        Ok(Self {
            sender: Some(request_sender),
            receiver: result_receiver,
            workers,
            stopping,
            waiting: VecDeque::new(),
            cache_dir,
            cache: ArtworkCache::new(),
            pending: HashSet::new(),
            bindings: HashMap::new(),
            auto_save_metadata: Arc::new(AtomicBool::new(auto_save_metadata)),
            next_id: 1,
        })
    }

    pub(crate) fn request_shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    pub(crate) fn clear_memory_cache(&mut self) {
        self.cache.clear();
    }

    pub(crate) fn set_auto_save_metadata(&mut self, enabled: bool) {
        self.auto_save_metadata.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn request_for_playback(&mut self, track_path: &Path) {
        if !track_path.is_absolute() {
            return;
        }
        if let Some(entry) = self.cache.get(track_path)
            && entry.playback_compatible
            && entry.loaded_at.elapsed() < CACHE_TTL
        {
            if let Some(artwork_path) = entry.resolved_path.as_deref() {
                publish_resolved_artwork(track_path, artwork_path);
            }
            return;
        }

        let track_path = track_path.to_path_buf();
        if !self.pending.insert(track_path.clone()) {
            return;
        }

        let request_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.enqueue(ArtworkRequest {
            track_paths: vec![track_path.clone()],
            track_path,
            track_metadata: None,
            search_identity: None,
            save_to_track: true,
            cache_dir: self.cache_dir.clone(),
            request_id,
            search_online: true,
            publish_for_playback: true,
            auto_save_metadata: Arc::clone(&self.auto_save_metadata),
        });
    }

    pub(crate) fn bind_remote(&mut self, widget: &impl IsA<gtk::Widget>, track_path: &Path) {
        let track_path = track_path.to_path_buf();
        self.bind_paths(
            widget,
            ArtworkBinding {
                track_path: track_path.clone(),
                track_paths: vec![track_path],
                search_online: true,
                track_metadata: None,
                search_identity: None,
                save_to_track: true,
                force_refresh: false,
            },
        );
    }

    pub(crate) fn bind_track(
        &mut self,
        widget: &impl IsA<gtk::Widget>,
        track: &crate::database::ScannedTrack,
    ) {
        self.bind_paths(
            widget,
            ArtworkBinding {
                track_path: track.path.clone(),
                track_paths: vec![track.path.clone()],
                search_online: true,
                track_metadata: Some(track.clone()),
                search_identity: None,
                save_to_track: true,
                force_refresh: false,
            },
        );
    }

    pub(crate) fn bind_remote_album(
        &mut self,
        widget: &impl IsA<gtk::Widget>,
        track_path: &Path,
        album: &str,
        artist: &str,
    ) {
        let track_path = track_path.to_path_buf();
        self.bind_paths(
            widget,
            ArtworkBinding {
                track_path: track_path.clone(),
                track_paths: vec![track_path],
                search_online: true,
                track_metadata: None,
                search_identity: Some((artist.to_owned(), album.to_owned())),
                save_to_track: false,
                force_refresh: false,
            },
        );
    }

    pub(crate) fn bind_album(
        &mut self,
        widget: &impl IsA<gtk::Widget>,
        album_id: i64,
        track_paths: &[PathBuf],
    ) {
        if track_paths.is_empty() {
            self.clear(widget);
            return;
        }

        self.bind_paths(
            widget,
            ArtworkBinding {
                track_path: PathBuf::from(format!("neyva-album-{album_id}")),
                track_paths: track_paths.to_vec(),
                search_online: true,
                track_metadata: None,
                search_identity: None,
                save_to_track: false,
                force_refresh: false,
            },
        );
    }

    fn bind_paths(&mut self, widget: &impl IsA<gtk::Widget>, binding: ArtworkBinding) {
        let ArtworkBinding {
            track_path,
            track_paths,
            search_online,
            track_metadata,
            search_identity,
            save_to_track,
            force_refresh,
        } = binding;
        let widget = widget.upcast_ref::<gtk::Widget>();
        let publish_for_playback = search_identity.is_none() && track_path.is_absolute();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let binding_tag = format!("neyva-artwork-{id}");
        for class in widget.css_classes() {
            if class.starts_with("neyva-artwork-") {
                widget.remove_css_class(&class);
            }
        }
        widget.add_css_class(&binding_tag);

        if let Some(entry) = self.cache.get(&track_path)
            && (!publish_for_playback || entry.playback_compatible)
        {
            if let Some(pixels) = &entry.pixels {
                set_widget_pixels(widget, pixels);
            } else {
                clear_widget_artwork(widget);
            }
            let save_cached_artwork = save_to_track
                && search_online
                && self.auto_save_metadata.load(Ordering::Relaxed)
                && entry.pixels.is_some()
                && entry.source == Some(ResolvedArtworkSource::Remote);
            if entry.loaded_at.elapsed() < CACHE_TTL && !force_refresh && !save_cached_artwork {
                return;
            }
        }

        self.bindings
            .entry(track_path.clone())
            .or_default()
            .push(ImageBinding {
                id,
                widget: widget.downgrade(),
            });

        if !self.pending.insert(track_path.clone()) {
            return;
        }

        self.enqueue(ArtworkRequest {
            track_path,
            track_paths,
            track_metadata,
            search_identity,
            save_to_track,
            cache_dir: self.cache_dir.clone(),
            request_id: id,
            search_online,
            publish_for_playback,
            auto_save_metadata: Arc::clone(&self.auto_save_metadata),
        });
    }

    fn enqueue(&mut self, request: ArtworkRequest) {
        let Some(sender) = self.sender.as_ref().cloned() else {
            self.pending.remove(&request.track_path);
            self.bindings.remove(&request.track_path);
            return;
        };

        match sender.try_send(request) {
            Ok(()) => {}
            Err(TrySendError::Full(request)) => self.waiting.push_back(request),
            Err(TrySendError::Disconnected(request)) => {
                self.pending.remove(&request.track_path);
                self.bindings.remove(&request.track_path);
            }
        }
    }

    fn dispatch_waiting(&mut self) {
        while let Some(request) = self.waiting.pop_front() {
            let Some(sender) = self.sender.as_ref().cloned() else {
                self.pending.remove(&request.track_path);
                self.bindings.remove(&request.track_path);
                for waiting in self.waiting.drain(..) {
                    self.pending.remove(&waiting.track_path);
                    self.bindings.remove(&waiting.track_path);
                }
                break;
            };

            match sender.try_send(request) {
                Ok(()) => {}
                Err(TrySendError::Full(request)) => {
                    self.waiting.push_front(request);
                    break;
                }
                Err(TrySendError::Disconnected(request)) => {
                    self.pending.remove(&request.track_path);
                    self.bindings.remove(&request.track_path);
                }
            }
        }
    }

    pub(crate) fn clear(&mut self, widget: &impl IsA<gtk::Widget>) {
        let widget = widget.upcast_ref::<gtk::Widget>();
        for class in widget.css_classes() {
            if class.starts_with("neyva-artwork-") {
                widget.remove_css_class(&class);
            }
        }
        clear_widget_artwork(widget);
    }

    pub(crate) fn poll(&mut self) {
        for _ in 0..MAX_RESULTS_PER_POLL {
            let Ok(result) = self.receiver.try_recv() else {
                break;
            };
            self.pending.remove(&result.track_path);
            self.cache.insert(
                result.track_path.clone(),
                result.pixels.clone(),
                result.resolved_path.clone(),
                result.source,
                result.publish_for_playback,
            );

            if let Some(bindings) = self.bindings.remove(&result.track_path) {
                for binding in bindings {
                    if let Some(widget) = binding.widget.upgrade() {
                        let expected = format!("neyva-artwork-{}", binding.id);
                        if widget.has_css_class(&expected) {
                            if let Some(pixels) = &result.pixels {
                                set_widget_pixels(&widget, pixels);
                            } else {
                                clear_widget_artwork(&widget);
                            }
                        }
                    }
                }
            }
            if result.publish_for_playback
                && let Some(artwork_path) = result.resolved_path.as_deref()
            {
                publish_resolved_artwork(&result.track_path, artwork_path);
            }
        }

        self.dispatch_waiting();
    }
}

impl Drop for ArtworkLoader {
    fn drop(&mut self) {
        self.request_shutdown();
        drop(self.sender.take());
        self.workers.clear();
    }
}

fn find_artwork(directory: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(directory)
        .ok()?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();

    COVER_NAMES.iter().find_map(|name| {
        entries
            .iter()
            .find(|path| {
                path.file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case(name))
            })
            .cloned()
    })
}

fn extract_embedded_artwork(track_path: &Path) -> Option<Arc<[u8]>> {
    let metadata = crate::library::tagged_metadata::read(track_path);
    if metadata.read_succeeded
        && let Some(picture) = metadata.picture.as_ref()
    {
        return Some(Arc::clone(&picture.data));
    }

    extract_symphonia_embedded_artwork(track_path).map(Arc::<[u8]>::from)
}

fn embedded_artwork_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if data.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        Some("png")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("gif")
    } else if data.starts_with(b"BM") {
        Some("bmp")
    } else if data.starts_with(&[b'I', b'I', b'*', 0]) || data.starts_with(&[b'M', b'M', 0, b'*']) {
        Some("tiff")
    } else {
        None
    }
}

fn cache_embedded_artwork(data: &[u8], cache_dir: &Path) -> Option<PathBuf> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    if data.is_empty() || data.len() > MAX_EMBEDDED_ARTWORK_BYTES {
        return None;
    }
    let extension = embedded_artwork_extension(data)?;
    fs::create_dir_all(cache_dir).ok()?;

    let path = cache_dir.join(format!(
        "embedded-{:016x}.{extension}",
        stable_hash_bytes(data)
    ));
    if fs::read(&path).is_ok_and(|cached| cached.as_slice() == data) {
        return Some(path);
    }

    let attempt = ARTWORK_CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary =
        path.with_extension(format!("{extension}.tmp-{}-{attempt}", std::process::id()));
    if let Err(error) = fs::write(&temporary, data) {
        tracing::debug!(
            path = %temporary.display(),
            %error,
            "Could not write embedded artwork cache"
        );
        return None;
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        if fs::read(&path).is_ok_and(|cached| cached.as_slice() == data) {
            return Some(path);
        }
        tracing::debug!(
            path = %path.display(),
            %error,
            "Could not finalize embedded artwork cache"
        );
        return None;
    }

    Some(path)
}

fn resolve_local_artwork(
    track_paths: &[PathBuf],
    cache_dir: &Path,
    request_id: u64,
) -> Option<ResolvedArtwork> {
    for track_path in track_paths {
        if let Some(data) = extract_embedded_artwork(track_path)
            && let Some(pixels) = decode_embedded_artwork(&data)
        {
            return Some(ResolvedArtwork {
                path: cache_embedded_artwork(&data, cache_dir),
                pixels,
                source: ResolvedArtworkSource::Embedded,
            });
        }
    }

    let mut checked_directories = HashSet::new();
    for track_path in track_paths {
        let Some(directory) = track_path.parent() else {
            continue;
        };
        if !checked_directories.insert(directory.to_path_buf()) {
            continue;
        }
        if let Some(source) = find_artwork(directory)
            && let Some(resolved) = load_file_artwork(&source, cache_dir, request_id)
        {
            return Some(resolved);
        }
    }

    None
}

fn cached_remote_artwork_path(
    track: &crate::database::ScannedTrack,
    cache_dir: &Path,
) -> Option<PathBuf> {
    let key = remote_cache_key(track)?;
    let (path, _) = remote_cache_paths(cache_dir, &key);
    path.is_file().then_some(path)
}

fn resolve_cached_remote_artwork(
    track: &crate::database::ScannedTrack,
    cache_dir: &Path,
) -> Option<ResolvedArtwork> {
    let key = remote_cache_key(track)?;
    let Some(Some(pixels)) = read_remote_cache(cache_dir, &key) else {
        return None;
    };
    let path = cached_remote_artwork_path(track, cache_dir)?;
    Some(ResolvedArtwork {
        path: Some(path),
        pixels,
        source: ResolvedArtworkSource::Remote,
    })
}

fn extract_symphonia_embedded_artwork(track_path: &Path) -> Option<Vec<u8>> {
    let file = File::open(track_path).ok()?;
    let mut hint = Hint::new();
    if let Some(extension) = track_path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;
    let metadata = format.metadata();
    let revision = metadata.current()?;
    let visual = revision
        .media
        .visuals
        .iter()
        .chain(
            revision
                .per_track
                .iter()
                .flat_map(|metadata| metadata.metadata.visuals.iter()),
        )
        .find(|visual| visual.usage.as_ref() == Some(&StandardVisualKey::FrontCover))
        .or_else(|| revision.media.visuals.first())
        .or_else(|| {
            revision
                .per_track
                .iter()
                .flat_map(|metadata| metadata.metadata.visuals.iter())
                .next()
        })?;
    if visual.data.is_empty() || visual.data.len() > MAX_EMBEDDED_ARTWORK_BYTES {
        return None;
    }
    Some(visual.data.to_vec())
}

fn decode_embedded_artwork(data: &[u8]) -> Option<ArtworkPixels> {
    decode_image_artwork(data, false)
}

fn decode_square_cover_artwork(data: &[u8]) -> Option<ArtworkPixels> {
    decode_image_artwork(data, true)
}

fn decoded_artwork_dimensions(
    width: i32,
    height: i32,
    square_cover_only: bool,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 || width.max(height) > MAX_DECODED_IMAGE_DIMENSION {
        return None;
    }

    let pixels = u64::try_from(width)
        .ok()?
        .checked_mul(u64::try_from(height).ok()?)?;
    if pixels > MAX_DECODED_IMAGE_PIXELS {
        return None;
    }

    if square_cover_only
        && (width != height
            || width < MIN_REMOTE_COVER_DIMENSION as i32
            || height < MIN_REMOTE_COVER_DIMENSION as i32)
    {
        return None;
    }

    let scale = (f64::from(ARTWORK_SIZE) / f64::from(width.max(height))).min(1.0);
    Some((
        (f64::from(width) * scale).round().max(1.0) as i32,
        (f64::from(height) * scale).round().max(1.0) as i32,
    ))
}

fn decode_image_artwork(data: &[u8], square_cover_only: bool) -> Option<ArtworkPixels> {
    if data.is_empty() || data.len() > MAX_EMBEDDED_ARTWORK_BYTES {
        return None;
    }

    let loader = gdk_pixbuf::PixbufLoader::new();
    let dimensions = Rc::new(Cell::new(None));
    let callback_dimensions = Rc::clone(&dimensions);
    loader.connect_size_prepared(move |loader, width, height| {
        let scaled_dimensions = decoded_artwork_dimensions(width, height, square_cover_only);
        callback_dimensions.set(Some(scaled_dimensions.is_some()));
        let (scaled_width, scaled_height) = scaled_dimensions.unwrap_or((1, 1));
        loader.set_size(scaled_width, scaled_height);
    });
    loader.write(data).ok()?;
    loader.close().ok()?;
    if !dimensions.get()? {
        return None;
    }

    let pixbuf = loader.pixbuf()?;
    if pixbuf.width() <= 0 || pixbuf.height() <= 0 {
        return None;
    }
    pixels_from_pixbuf(&pixbuf)
}

fn load_artwork(request: &ArtworkRequest) -> Option<ResolvedArtwork> {
    if let Some(resolved) =
        resolve_local_artwork(&request.track_paths, &request.cache_dir, request.request_id)
    {
        return Some(resolved);
    }

    let mut track = request.track_metadata.clone();
    if track.is_none() && request.search_online {
        track = request
            .track_paths
            .iter()
            .find_map(|path| crate::library::metadata::extract(path).ok())
            .or_else(|| crate::library::metadata::extract(&request.track_path).ok());
    }

    if let Some(track) = track.as_mut()
        && let Some((artist, album)) = request.search_identity.as_ref()
    {
        track.artist = Some(artist.clone());
        track.album_artist = Some(artist.clone());
        track.album = Some(album.clone());
    }

    if let Some(track) = track.as_ref()
        && let Some(resolved) = resolve_cached_remote_artwork(track, &request.cache_dir)
    {
        if request.save_to_track
            && request.auto_save_metadata.load(Ordering::Relaxed)
            && let Some(key) = remote_cache_key(track)
        {
            embed_cached_remote_artwork(&track.path, &request.cache_dir, &key);
        }
        return Some(resolved);
    }

    if request.search_online {
        if let Some(track) = track {
            return load_remote_artwork(
                &track,
                &request.cache_dir,
                &request.auto_save_metadata,
                request.save_to_track,
            );
        }
        tracing::debug!(
            path = %request.track_path.display(),
            "Could not extract metadata for an online cover search"
        );
    }

    None
}

fn save_pixbuf_as_jpeg(pixbuf: &gdk_pixbuf::Pixbuf, path: &Path) -> Result<()> {
    let width = pixbuf.width();
    let height = pixbuf.height();
    let channels =
        usize::try_from(pixbuf.n_channels()).context("Invalid cover artwork channel count")?;
    let row_stride =
        usize::try_from(pixbuf.rowstride()).context("Invalid cover artwork row stride")?;
    let width_usize = usize::try_from(width).context("Invalid cover artwork width")?;
    let height_usize = usize::try_from(height).context("Invalid cover artwork height")?;
    if width <= 0 || height <= 0 || channels < 3 || (pixbuf.has_alpha() && channels < 4) {
        anyhow::bail!("Cover artwork has an invalid pixel format");
    }

    let source_row_length = width_usize
        .checked_mul(channels)
        .context("Cover artwork row is too large")?;
    let required_source_length = height_usize
        .saturating_sub(1)
        .checked_mul(row_stride)
        .and_then(|offset| offset.checked_add(source_row_length))
        .context("Cover artwork buffer is too large")?;
    let source = pixbuf.read_pixel_bytes();
    let source = source.as_ref();
    if source.len() < required_source_length {
        anyhow::bail!("Cover artwork pixel buffer is truncated");
    }

    let output_length = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .context("Cover artwork output is too large")?;
    let mut rgb = Vec::with_capacity(output_length);
    let has_alpha = pixbuf.has_alpha();
    for row in 0..height_usize {
        let row_start = row * row_stride;
        for column in 0..width_usize {
            let pixel_start = row_start + column * channels;
            let alpha = if has_alpha {
                u16::from(source[pixel_start + 3])
            } else {
                255
            };
            let background = 255 - alpha;
            for channel in &source[pixel_start..pixel_start + 3] {
                let value = u16::from(*channel) * alpha + 255 * background + 127;
                rgb.push((value / 255) as u8);
            }
        }
    }

    let bytes = glib::Bytes::from_owned(rgb);
    let rgb_pixbuf = gdk_pixbuf::Pixbuf::from_bytes(
        &bytes,
        gdk_pixbuf::Colorspace::Rgb,
        false,
        8,
        width,
        height,
        width.saturating_mul(3),
    );
    rgb_pixbuf
        .savev(path, "jpeg", &[("quality", "95")])
        .context("Could not encode cover artwork cache as JPEG")?;
    Ok(())
}

fn touch_cache_file(path: &Path) {
    if let Ok(file) = File::open(path)
        && let Err(error) = file.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))
    {
        tracing::debug!(path = %path.display(), %error, "Could not update artwork cache recency");
    }
}

fn remove_stale_file_artwork_versions(cache_dir: &Path, path_hash: u64, current: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let prefix = format!("{path_hash:016x}-");
    for entry in entries.filter_map(std::result::Result::ok) {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if path == current {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(revision) = name
            .strip_prefix(&prefix)
            .and_then(|name| name.strip_suffix(".jpg"))
        else {
            continue;
        };
        let Some((size, modified)) = revision.split_once('-') else {
            continue;
        };
        if size.parse::<u64>().is_err() || modified.parse::<u128>().is_err() {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            tracing::debug!(path = %path.display(), %error, "Could not remove a stale local artwork cache revision");
        }
    }
}

fn load_file_artwork(source: &Path, cache_dir: &Path, request_id: u64) -> Option<ResolvedArtwork> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let metadata = fs::metadata(source).ok()?;
    fs::create_dir_all(cache_dir).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    let hash = stable_path_hash(source);
    let cache_file = cache_dir.join(format!("{hash:016x}-{}-{modified}.jpg", metadata.len()));

    let cached =
        gdk_pixbuf::Pixbuf::from_file_at_scale(&cache_file, ARTWORK_SIZE, ARTWORK_SIZE, true);
    let (pixbuf, artwork_path) = match cached {
        Ok(pixbuf) => (pixbuf, cache_file.clone()),
        Err(_) => {
            if fs::symlink_metadata(&cache_file).is_ok()
                && let Err(error) = fs::remove_file(&cache_file)
            {
                tracing::debug!(path = %cache_file.display(), %error, "Could not remove an invalid local artwork cache file");
            }
            let pixbuf =
                gdk_pixbuf::Pixbuf::from_file_at_scale(source, ARTWORK_SIZE, ARTWORK_SIZE, true)
                    .ok()?;
            let attempt = ARTWORK_CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temporary = cache_file.with_extension(format!(
                "jpg.tmp-{}-{request_id}-{attempt}",
                std::process::id()
            ));
            let artwork_path = if save_pixbuf_as_jpeg(&pixbuf, &temporary).is_ok()
                && fs::rename(&temporary, &cache_file).is_ok()
            {
                cache_file.clone()
            } else {
                let _ = fs::remove_file(&temporary);
                source.to_path_buf()
            };
            (pixbuf, artwork_path)
        }
    };

    let pixels = pixels_from_pixbuf(&pixbuf)?;
    if artwork_path == cache_file {
        touch_cache_file(&cache_file);
        remove_stale_file_artwork_versions(cache_dir, hash, &cache_file);
    }

    Some(ResolvedArtwork {
        path: Some(artwork_path),
        pixels,
        source: ResolvedArtworkSource::File,
    })
}

fn musicbrainz_client() -> &'static ureq::Agent {
    MUSICBRAINZ_CLIENT.get_or_init(|| {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REMOTE_REQUEST_TIMEOUT))
            .user_agent(USER_AGENT)
            .build();
        ureq::Agent::new_with_config(config)
    })
}

fn encode_query_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn escape_lucene_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '+' | '-'
                | '&'
                | '|'
                | '!'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '^'
                | '"'
                | '~'
                | '*'
                | '?'
                | ':'
                | '\\'
                | '/'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn normalize_search_name(value: &str) -> String {
    let normalized = value
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_musicbrainz_release_url(album: &str, artist: &str) -> String {
    let query = format!(
        "release:\"{}\" AND artistname:\"{}\"",
        escape_lucene_value(album),
        escape_lucene_value(artist)
    );
    format!(
        "{MUSICBRAINZ_RELEASE_API}?query={}&fmt=json&limit=10",
        encode_query_component(&query)
    )
}

fn request_musicbrainz_json(url: &str) -> anyhow::Result<Value> {
    let mut gate = MUSICBRAINZ_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    let retry_wait = gate
        .retry_after
        .map(|retry_after| retry_after.saturating_duration_since(now))
        .unwrap_or_default();
    if !retry_wait.is_zero() {
        anyhow::bail!(
            "MusicBrainz is rate-limited for another {} seconds",
            retry_wait.as_secs()
        );
    }

    let request_wait = gate
        .last_request
        .map(|last| {
            MUSICBRAINZ_REQUEST_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        })
        .unwrap_or_default();
    if !request_wait.is_zero() {
        thread::sleep(request_wait);
    }

    let mut response = match musicbrainz_client()
        .get(url)
        .config()
        .max_redirects(0)
        .timeout_global(Some(REMOTE_REQUEST_TIMEOUT))
        .build()
        .call()
    {
        Ok(response) => response,
        Err(error) => {
            gate.last_request = Some(Instant::now());
            return Err(anyhow::anyhow!(error.to_string()));
        }
    };
    gate.last_request = Some(Instant::now());
    let status = response.status().as_u16();
    if status == 503 || status == 429 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(60)
            .min(600);
        gate.retry_after = Instant::now().checked_add(Duration::from_secs(retry_after));
        anyhow::bail!("MusicBrainz returned HTTP {status}; retry after {retry_after}s");
    }
    if status != 200 {
        anyhow::bail!("MusicBrainz returned HTTP {status}");
    }

    response
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_json::<Value>()
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn select_musicbrainz_release_id(response: &Value, album: &str, artist: &str) -> Option<String> {
    let album_key = normalize_search_name(album);
    let artist_key = normalize_search_name(artist);
    response
        .get("releases")
        .and_then(Value::as_array)?
        .iter()
        .filter(|release| {
            let title_matches = release
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| normalize_search_name(title) == album_key);
            let artist_matches = release
                .get("artist-credit")
                .and_then(Value::as_array)
                .is_some_and(|credits| {
                    credits.iter().any(|credit| {
                        credit
                            .get("artist")
                            .and_then(|artist| artist.get("name"))
                            .or_else(|| credit.get("name"))
                            .and_then(Value::as_str)
                            .is_some_and(|name| normalize_search_name(name) == artist_key)
                    })
                });
            let has_front_cover = release
                .get("cover-art-archive")
                .and_then(|archive| archive.get("front"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            title_matches && artist_matches && has_front_cover
        })
        .find_map(|release| {
            release
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| is_musicbrainz_id(id))
                .map(str::to_owned)
        })
}

fn is_musicbrainz_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn cover_art_archive_redirect_url(location: &str, release_id: &str) -> Option<String> {
    let location = location.trim();
    let (scheme, remainder) = location.split_once("://")?;
    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    if (!is_https && !is_http) || remainder.contains('\\') {
        return None;
    }

    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    let path = &remainder[authority_end..];
    if authority.is_empty()
        || !path.starts_with('/')
        || path.contains(['?', '#', '\\'])
        || authority.contains('@')
        || authority.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return None;
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (host, Some(port))
        }
        Some(_) => return None,
        None => (authority, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let allowed_host = host == "archive.org"
        || host == "s3.us.archive.org"
        || host.strip_suffix(".us.archive.org").is_some_and(|prefix| {
            prefix.strip_prefix("ia").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
        });
    if !allowed_host {
        return None;
    }

    let allowed_port = matches!(
        (is_https, port),
        (_, None) | (true, Some("443")) | (false, Some("80"))
    );
    if !allowed_port {
        return None;
    }

    let release_prefix = format!("mbid-{release_id}/");
    let archive_shard_path = path
        .strip_prefix('/')
        .and_then(|path| path.split_once("/items/"))
        .is_some_and(|(shard, suffix)| {
            !shard.is_empty()
                && shard.bytes().all(|byte| byte.is_ascii_digit())
                && suffix.starts_with(&release_prefix)
        });
    let allowed_path = [
        format!("/download/{release_prefix}"),
        format!("/{release_prefix}"),
    ];
    if (!archive_shard_path && !allowed_path.iter().any(|prefix| path.starts_with(prefix)))
        || path.split('/').any(|segment| matches!(segment, "." | ".."))
    {
        return None;
    }

    Some(format!("https://{host}{path}"))
}

fn fetch_cover_art_archive_image(release_id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    if !is_musicbrainz_id(release_id) {
        anyhow::bail!("MusicBrainz returned an invalid release ID");
    }

    let mut request_url = format!("{COVER_ART_ARCHIVE_API}{release_id}/front");
    let mut response = None;

    for redirect_count in 0..=2 {
        let current_response = musicbrainz_client()
            .get(&request_url)
            .header("Accept", "image/avif,image/webp,image/png,image/jpeg")
            .config()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(REMOTE_REQUEST_TIMEOUT))
            .build()
            .call()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let status = current_response.status().as_u16();

        if status == 404 {
            return Ok(None);
        }
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if redirect_count == 2 {
                anyhow::bail!("Cover Art Archive exceeded the redirect limit");
            }
            let location = current_response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .context("Cover Art Archive returned a redirect without a valid Location header")?;
            request_url = cover_art_archive_redirect_url(location, release_id)
                .context("Cover Art Archive returned an untrusted image redirect")?;
            continue;
        }
        if status != 200 {
            anyhow::bail!("Cover Art Archive returned HTTP {status}");
        }

        response = Some(current_response);
        break;
    }

    let Some(mut response) = response else {
        anyhow::bail!("Cover Art Archive did not return an image");
    };

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !content_type.starts_with("image/")
        || content_type.contains("svg")
        || content_type.contains("gif")
    {
        anyhow::bail!("Cover Art Archive returned an unsupported media type");
    }

    response
        .body_mut()
        .with_config()
        .limit(MAX_REMOTE_IMAGE_BYTES)
        .read_to_vec()
        .map(Some)
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn search_remote_artwork(artist: &str, album: &str) -> anyhow::Result<Option<ArtworkPixels>> {
    let url = build_musicbrainz_release_url(album, artist);
    let response = request_musicbrainz_json(&url)?;
    let Some(release_id) = select_musicbrainz_release_id(&response, album, artist) else {
        return Ok(None);
    };
    let Some(bytes) = fetch_cover_art_archive_image(&release_id)? else {
        return Ok(None);
    };
    decode_square_cover_artwork(&bytes)
        .map(Some)
        .context("Downloaded remote cover art is not a sufficiently large square image")
}

fn is_generic_search_artist(value: &str) -> bool {
    matches!(
        normalize_search_name(value).as_str(),
        "unknown" | "unknown artist" | "various artists" | "multiple artists" | "anonymous" | "va"
    )
}

fn remote_search_identity(track: &crate::database::ScannedTrack) -> Option<(&str, &str)> {
    let album = track
        .album
        .as_deref()
        .map(str::trim)
        .filter(|album| !album.is_empty())
        .unwrap_or_else(|| track.title.trim());
    if album.is_empty() || normalize_search_name(album).is_empty() {
        return None;
    }

    let album_artist = track
        .album_artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty() && !is_generic_search_artist(artist));
    let track_artist = track
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty() && !is_generic_search_artist(artist));
    let artist = if track
        .album
        .as_deref()
        .is_some_and(|album| !album.trim().is_empty())
    {
        album_artist.or(track_artist)
    } else {
        track_artist.or(album_artist)
    }?;
    Some((artist, album))
}

fn remote_cache_key(track: &crate::database::ScannedTrack) -> Option<String> {
    let (artist, album) = remote_search_identity(track)?;
    Some(format!(
        "{}\n{}",
        normalize_search_name(artist),
        normalize_search_name(album)
    ))
}

fn remote_negative_cache_path_for_hash(cache_dir: &Path, hash: u64) -> PathBuf {
    cache_dir.join(format!(
        "remote-{hash:016x}-negative-v{COVER_CACHE_VALIDATION_VERSION}.cache"
    ))
}

fn remote_negative_cache_path(cache_dir: &Path, key: &str) -> PathBuf {
    remote_negative_cache_path_for_hash(cache_dir, stable_string_hash(key))
}

fn remote_cache_paths(cache_dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    let hash = stable_string_hash(key);
    (
        cache_dir.join(format!(
            "remote-{hash:016x}-v{COVER_CACHE_VALIDATION_VERSION}.jpg"
        )),
        remote_negative_cache_path(cache_dir, key),
    )
}

fn cache_file_age(path: &Path) -> Option<Duration> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn remove_cache_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Could not remove cache file {}", path.display()))
        }
    }
}

fn write_remote_negative_cache_marker(path: &Path, checked_at_unix: u64) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => return Ok(()),
        Ok(_) => remove_cache_file_if_present(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect negative cover cache marker"),
    }

    fs::write(path, b"").with_context(|| {
        format!(
            "Could not create negative cover cache marker {}",
            path.display()
        )
    })?;
    let timestamp = UNIX_EPOCH
        .checked_add(Duration::from_secs(checked_at_unix.min(unix_timestamp())))
        .context("Negative cover cache timestamp is outside the supported range")?;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(path);
            return Err(error).context("Could not open negative cover cache marker");
        }
    };
    if let Err(error) = file.set_times(fs::FileTimes::new().set_modified(timestamp)) {
        let _ = fs::remove_file(path);
        return Err(error).context("Could not preserve negative cover cache timestamp");
    }
    Ok(())
}

fn migrate_legacy_remote_cache_files(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let entries = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();

    for metadata_path in entries.iter().filter(|path| {
        path.extension()
            .is_some_and(|extension| extension == "json")
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("remote-"))
    }) {
        let stem = metadata_path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let Some(hash) = stem.strip_prefix("remote-") else {
            continue;
        };
        if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }

        let bytes = match fs::read(metadata_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Kept unreadable legacy cover cache metadata for a later migration");
                continue;
            }
        };
        let metadata = match serde_json::from_slice::<LegacyRemoteCacheMetadata>(&bytes) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Kept invalid legacy cover cache metadata and its image");
                continue;
            }
        };

        let image_path = cache_dir.join(format!("remote-{hash}.png"));
        let migration = if metadata.found {
            if metadata.cover_validation_version != COVER_CACHE_VALIDATION_VERSION {
                remove_cache_file_if_present(&image_path)
            } else {
                let destination = cache_dir.join(format!(
                    "remote-{hash}-v{COVER_CACHE_VALIDATION_VERSION}.jpg"
                ));
                match fs::symlink_metadata(&image_path) {
                    Ok(_) if is_valid_cached_image(&destination) => {
                        migrate_png_file(&image_path, &destination)
                    }
                    Ok(_) if is_valid_cached_image(&image_path) => {
                        migrate_png_file(&image_path, &destination)
                    }
                    Ok(_) => remove_cache_file_if_present(&image_path)
                        .and_then(|()| remove_cache_file_if_present(&destination)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if fs::symlink_metadata(&destination).is_ok()
                            && !is_valid_cached_image(&destination)
                        {
                            remove_cache_file_if_present(&destination)
                        } else {
                            Ok(())
                        }
                    }
                    Err(error) => Err(error).context("Could not inspect legacy cover cache image"),
                }
            }
        } else {
            let age =
                Duration::from_secs(unix_timestamp().saturating_sub(metadata.checked_at_unix));
            if age <= REMOTE_NEGATIVE_CACHE_TTL {
                let parsed_hash = u64::from_str_radix(hash, 16).unwrap_or_default();
                let marker = remote_negative_cache_path_for_hash(cache_dir, parsed_hash);
                write_remote_negative_cache_marker(&marker, metadata.checked_at_unix)
                    .and_then(|()| remove_cache_file_if_present(&image_path))
            } else {
                remove_cache_file_if_present(&image_path)
            }
        };

        match migration {
            Ok(()) => {
                if let Err(error) = fs::remove_file(metadata_path) {
                    tracing::debug!(path = %metadata_path.display(), %error, "Could not remove migrated legacy cover cache metadata");
                }
            }
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Kept legacy cover cache metadata because its entry could not be migrated");
            }
        }
    }
}

fn is_valid_cached_image(path: &Path) -> bool {
    gdk_pixbuf::Pixbuf::from_file_at_scale(path, ARTWORK_SIZE, ARTWORK_SIZE, true)
        .ok()
        .is_some_and(|pixbuf| {
            pixbuf.width() > 0 && pixbuf.height() > 0 && pixels_from_pixbuf(&pixbuf).is_some()
        })
}

fn load_scaled_legacy_cover_image(path: &Path) -> Result<gdk_pixbuf::Pixbuf> {
    let mut file = File::open(path).context("Could not open legacy cover PNG cache")?;
    let loader = gdk_pixbuf::PixbufLoader::new();
    let dimensions = Rc::new(Cell::new(None));
    let callback_dimensions = Rc::clone(&dimensions);
    loader.connect_size_prepared(move |loader, width, height| {
        let scaled_dimensions = decoded_artwork_dimensions(width, height, false);
        callback_dimensions.set(Some(scaled_dimensions.is_some()));
        let (scaled_width, scaled_height) = scaled_dimensions.unwrap_or((1, 1));
        loader.set_size(scaled_width, scaled_height);
    });

    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let bytes_read = file
            .read(&mut buffer)
            .context("Could not read legacy cover PNG cache")?;
        if bytes_read == 0 {
            break;
        }
        loader
            .write(&buffer[..bytes_read])
            .context("Could not decode legacy cover PNG cache")?;
        if dimensions.get() == Some(false) {
            anyhow::bail!("Legacy cover PNG cache dimensions exceed decode limits");
        }
    }

    loader
        .close()
        .context("Could not finish decoding legacy cover PNG cache")?;
    if dimensions.get() != Some(true) {
        anyhow::bail!("Legacy cover PNG cache has invalid image dimensions");
    }

    let pixbuf = loader
        .pixbuf()
        .context("Legacy cover PNG cache did not produce image pixels")?;
    if pixbuf.width() <= 0 || pixbuf.height() <= 0 || pixels_from_pixbuf(&pixbuf).is_none() {
        anyhow::bail!("Legacy cover PNG cache has invalid image pixels");
    }
    Ok(pixbuf)
}

fn migrate_png_file(source: &Path, destination: &Path) -> Result<()> {
    if is_valid_cached_image(destination) {
        fs::remove_file(source)
            .context("Could not remove a verified duplicate legacy PNG cache")?;
        return Ok(());
    }

    if fs::symlink_metadata(destination).is_ok() {
        fs::remove_file(destination).context("Could not remove an invalid cached cover JPEG")?;
    }

    let temporary = destination.with_extension(format!("jpg.migrate-{}", std::process::id()));
    let migrated = load_scaled_legacy_cover_image(source)
        .and_then(|pixbuf| save_pixbuf_as_jpeg(&pixbuf, &temporary))
        .and_then(|()| {
            fs::rename(&temporary, destination)
                .context("Could not finalize migrated cover JPEG cache")
        });

    match migrated {
        Ok(()) => {
            fs::remove_file(source).context("Could not remove migrated cover PNG cache")?;
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

fn migrate_png_cache(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };

    for entry in entries.filter_map(std::result::Result::ok) {
        let png_path = entry.path();
        if png_path
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("png")
            || png_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("remote-"))
        {
            continue;
        }

        let jpg_path = png_path.with_extension("jpg");
        if let Err(error) = migrate_png_file(&png_path, &jpg_path) {
            tracing::debug!(
                path = %png_path.display(),
                destination = %jpg_path.display(),
                %error,
                "Could not migrate cover PNG cache to JPEG"
            );
        }
    }
}

fn read_remote_cache(cache_dir: &Path, key: &str) -> Option<Option<ArtworkPixels>> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let (image_path, _) = remote_cache_paths(cache_dir, key);
    if let Ok(pixbuf) = gdk_pixbuf::Pixbuf::from_file(&image_path)
        && pixbuf.width() > 0
        && pixbuf.width() == pixbuf.height()
        && pixbuf.width().max(pixbuf.height()) <= ARTWORK_SIZE
        && let Some(pixels) = pixels_from_pixbuf(&pixbuf)
    {
        touch_cache_file(&image_path);
        return Some(Some(pixels));
    }
    if fs::symlink_metadata(&image_path).is_ok()
        && let Err(error) = fs::remove_file(&image_path)
    {
        tracing::debug!(path = %image_path.display(), %error, "Could not remove an invalid remote artwork cache image");
    }
    let marker = remote_negative_cache_path(cache_dir, key);
    if let Some(age) = cache_file_age(&marker) {
        if age <= REMOTE_NEGATIVE_CACHE_TTL {
            return Some(None);
        }
        if let Err(error) = fs::remove_file(&marker) {
            tracing::debug!(path = %marker.display(), %error, "Could not remove an expired remote artwork cache marker");
        }
    } else if fs::symlink_metadata(&marker).is_ok()
        && let Err(error) = fs::remove_file(&marker)
    {
        tracing::debug!(path = %marker.display(), %error, "Could not remove an invalid remote artwork cache marker");
    }
    None
}

fn write_remote_cache(
    cache_dir: &Path,
    key: &str,
    pixels: Option<&ArtworkPixels>,
) -> anyhow::Result<()> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let _guard = REMOTE_CACHE_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (image_path, _) = remote_cache_paths(cache_dir, key);
    let _ = fs::remove_file(remote_negative_cache_path(cache_dir, key));
    if let Some(pixels) = pixels {
        let bytes = glib::Bytes::from_owned(Arc::clone(&pixels.rgba));
        let pixbuf = gdk_pixbuf::Pixbuf::from_bytes(
            &bytes,
            gdk_pixbuf::Colorspace::Rgb,
            true,
            8,
            pixels.width,
            pixels.height,
            pixels.width.saturating_mul(4),
        );
        let attempt = REMOTE_CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary =
            image_path.with_extension(format!("jpg.tmp-{}-{attempt}", std::process::id()));
        if let Err(error) = save_pixbuf_as_jpeg(&pixbuf, &temporary) {
            let _ = fs::remove_file(&temporary);
            return Err(error).context("Could not save remote cover art cache image");
        }
        if let Err(error) = fs::rename(&temporary, &image_path) {
            let _ = fs::remove_file(&temporary);
            return Err(error).context("Could not finalize remote cover art cache image");
        }
    } else {
        let _ = fs::remove_file(&image_path);
        fs::write(remote_negative_cache_path(cache_dir, key), b"")
            .context("Could not write negative cover cache marker")?;
    }
    Ok(())
}

fn embed_cached_remote_artwork(track_path: &Path, cache_dir: &Path, key: &str) {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let (image_path, _) = remote_cache_paths(cache_dir, key);
    let image = match fs::read(&image_path) {
        Ok(image) => image,
        Err(error) => {
            tracing::debug!(%error, "Could not read downloaded artwork for metadata embedding");
            return;
        }
    };

    if let Err(error) = crate::library::metadata_write::save_online_artwork(track_path, &image) {
        tracing::debug!(
            path = %track_path.display(),
            %error,
            "Could not embed online artwork into audio metadata"
        );
    }
}

fn load_remote_artwork(
    track: &crate::database::ScannedTrack,
    cache_dir: &Path,
    auto_save_metadata: &AtomicBool,
    save_to_track: bool,
) -> Option<ResolvedArtwork> {
    let (artist, album) = remote_search_identity(track)?;
    let key = remote_cache_key(track)?;
    if let Some(cached) = read_remote_cache(cache_dir, &key) {
        let pixels = cached?;
        if save_to_track && auto_save_metadata.load(Ordering::Relaxed) {
            embed_cached_remote_artwork(&track.path, cache_dir, &key);
        }
        let path = cached_remote_artwork_path(track, cache_dir);
        return Some(ResolvedArtwork {
            path,
            pixels,
            source: ResolvedArtworkSource::Remote,
        });
    }
    match search_remote_artwork(artist, album) {
        Ok(Some(pixels)) => {
            let path = match write_remote_cache(cache_dir, &key, Some(&pixels)) {
                Ok(()) => {
                    if save_to_track && auto_save_metadata.load(Ordering::Relaxed) {
                        embed_cached_remote_artwork(&track.path, cache_dir, &key);
                    }
                    cached_remote_artwork_path(track, cache_dir)
                }
                Err(error) => {
                    tracing::debug!(%error, "Could not cache remote cover art");
                    None
                }
            };
            Some(ResolvedArtwork {
                path,
                pixels,
                source: ResolvedArtworkSource::Remote,
            })
        }
        Ok(None) => {
            if let Err(error) = write_remote_cache(cache_dir, &key, None) {
                tracing::debug!(%error, "Could not cache missing remote cover art");
            }
            None
        }
        Err(error) => {
            tracing::debug!(artist, album, %error, "Could not search for online cover art");
            None
        }
    }
}

fn publish_resolved_artwork(track_path: &Path, artwork_path: &Path) {
    let Some(application) = gtk::gio::Application::default() else {
        return;
    };
    let track_uri = gtk::gio::File::for_path(track_path).uri().to_string();
    let artwork_uri = gtk::gio::File::for_path(artwork_path).uri().to_string();
    application.activate_action(
        "refresh-now-playing-artwork",
        Some(&(track_uri, artwork_uri).to_variant()),
    );
}

fn pixels_from_pixbuf(pixbuf: &gdk_pixbuf::Pixbuf) -> Option<ArtworkPixels> {
    let rgba = pixbuf.add_alpha(false, 0, 0, 0).ok()?;
    let width = rgba.width();
    let height = rgba.height();
    let row_length = usize::try_from(width).ok()?.checked_mul(4)?;
    let row_stride = usize::try_from(rgba.rowstride()).ok()?;
    let source_bytes = rgba.read_pixel_bytes();
    let source_bytes = source_bytes.as_ref();
    let mut pixels = Vec::with_capacity(row_length.checked_mul(height as usize)?);

    for row in 0..height as usize {
        let start = row.checked_mul(row_stride)?;
        pixels.extend_from_slice(source_bytes.get(start..start.checked_add(row_length)?)?);
    }

    Some(ArtworkPixels {
        width,
        height,
        rgba: pixels.into(),
    })
}

fn stable_path_hash(path: &Path) -> u64 {
    stable_hash_bytes(crate::database::path_to_database_key(path).as_bytes())
}

fn stable_string_hash(value: &str) -> u64 {
    stable_hash_bytes(value.as_bytes())
}

fn stable_hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn prune_disk_cache(cache_dir: &Path) {
    let _prune_guard = ARTWORK_DISK_CACHE_PRUNE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cache_guard = crate::cache::cache_io_read_guard();
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata.is_file().then(|| {
                (
                    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    metadata.len(),
                    entry.path(),
                )
            })
        })
        .collect::<Vec<_>>();
    let mut total = files.iter().map(|(_, size, _)| *size).sum::<u64>();
    if total <= DISK_CACHE_LIMIT {
        return;
    }

    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, size, path) in files {
        if total <= DISK_CACHE_TARGET {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

fn set_widget_pixels(widget: &gtk::Widget, pixels: &ArtworkPixels) {
    let bytes = glib::Bytes::from_owned(Arc::clone(&pixels.rgba));
    let texture = gtk::gdk::MemoryTexture::new(
        pixels.width,
        pixels.height,
        gtk::gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        pixels.width as usize * 4,
    );

    if let Some(image) = widget.downcast_ref::<gtk::Image>() {
        image.set_paintable(Some(&texture));
    } else if let Some(picture) = widget.downcast_ref::<gtk::Picture>() {
        picture.set_paintable(Some(&texture));
        picture.set_visible(true);
    }
}

fn clear_widget_artwork(widget: &gtk::Widget) {
    if let Some(image) = widget.downcast_ref::<gtk::Image>() {
        image.set_icon_name(Some("media-optical-symbolic"));
    } else if let Some(picture) = widget.downcast_ref::<gtk::Picture>() {
        picture.set_visible(false);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::{
        ArtworkPixels, REMOTE_NEGATIVE_CACHE_TTL, ResolvedArtworkSource,
        build_musicbrainz_release_url, cache_embedded_artwork, decode_embedded_artwork,
        decode_square_cover_artwork, find_artwork, is_musicbrainz_id,
        migrate_legacy_remote_cache_files, migrate_png_file, read_remote_cache, remote_cache_key,
        remote_search_identity, remove_stale_file_artwork_versions, resolve_local_artwork,
        select_musicbrainz_release_id, stable_path_hash, stable_string_hash, write_remote_cache,
    };
    use crate::database::ScannedTrack;

    #[test]
    fn cover_art_archive_redirects_are_limited_to_expected_archive_paths_and_hosts() {
        let release_id = "76df3287-6cda-33eb-8e9a-044b5e15ffdd";
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "http://s3.us.archive.org/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            Some(
                "https://s3.us.archive.org/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg"
                    .to_owned()
            )
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://ia800303.us.archive.org/8/items/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            Some(
                "https://ia800303.us.archive.org/8/items/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg"
                    .to_owned()
            )
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "http://ia600307.us.archive.org/6/items/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            Some(
                "https://ia600307.us.archive.org/6/items/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg"
                    .to_owned()
            )
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://archive.org/download/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            Some(
                "https://archive.org/download/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg"
                    .to_owned()
            )
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://archive.org.attacker.invalid/download/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            None
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://archive.org/download/mbid-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa/cover.jpg",
                release_id
            ),
            None
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://archive.org.attacker.invalid/8/items/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/cover.jpg",
                release_id
            ),
            None
        );
        assert_eq!(
            super::cover_art_archive_redirect_url(
                "https://archive.org/download/mbid-76df3287-6cda-33eb-8e9a-044b5e15ffdd/../private",
                release_id
            ),
            None
        );
    }

    #[test]
    fn rejects_artwork_dimensions_that_exceed_decode_limits() {
        assert_eq!(
            super::decoded_artwork_dimensions(2_048, 1_024, false),
            Some((256, 128))
        );
        assert_eq!(
            super::decoded_artwork_dimensions(20_000, 20_000, false),
            None
        );
        assert_eq!(super::decoded_artwork_dimensions(8_192, 4_097, false), None);
        assert_eq!(
            super::decoded_artwork_dimensions(300, 300, true),
            Some((256, 256))
        );
        assert_eq!(super::decoded_artwork_dimensions(1_000, 800, true), None);
        assert_eq!(super::decoded_artwork_dimensions(299, 299, true), None);
    }

    #[test]
    fn decodes_embedded_cover_artwork() {
        let image = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 0, 3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        let artwork = decode_embedded_artwork(&image).expect("embedded PNG artwork should decode");

        assert_eq!((artwork.width, artwork.height), (1, 1));
        assert_eq!(artwork.rgba.len(), 4);
    }

    #[test]
    fn square_cover_decoder_rejects_tiny_embedded_images() {
        let image = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 0, 3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];

        assert!(decode_embedded_artwork(&image).is_some());
        assert!(decode_square_cover_artwork(&image).is_none());
    }

    #[test]
    fn finds_cover_art_with_case_insensitive_file_names() -> std::io::Result<()> {
        let directory = tempdir()?;
        let cover = directory.path().join("CoVeR.JpG");
        let front = directory.path().join("front.jpg");
        fs::write(&cover, b"cover")?;
        fs::write(&front, b"front")?;

        assert_eq!(find_artwork(directory.path()), Some(cover));
        Ok(())
    }

    #[test]
    fn stores_embedded_artwork_in_the_shared_artwork_cache() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let image = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 0, 3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];

        let first = cache_embedded_artwork(&image, directory.path())
            .expect("embedded PNG should be cached");
        let second = cache_embedded_artwork(&image, directory.path())
            .expect("cached embedded PNG should be reused");

        assert_eq!(first, second);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("embedded-")
        );
        assert_eq!(fs::read(first)?.as_slice(), image.as_slice());
        Ok(())
    }

    #[test]
    fn resolves_folder_artwork_through_the_shared_cache() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let track_path = directory.path().join("track.flac");
        let cover_path = directory.path().join("folder.png");
        let cache_dir = directory.path().join("artwork-cache");
        fs::write(&track_path, b"not an audio stream")?;
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 300, 300)
            .expect("test cover should allocate");
        image.fill(0x336699ff);
        image.savev(&cover_path, "png", &[])?;

        let resolved = resolve_local_artwork(std::slice::from_ref(&track_path), &cache_dir, 1)
            .expect("folder artwork should resolve");

        assert_eq!(resolved.source, ResolvedArtworkSource::File);
        let cached_path = resolved
            .path
            .expect("folder artwork should have a cache path");
        assert!(cached_path.starts_with(&cache_dir));
        assert!(cached_path.is_file());
        assert!(fs::read(cached_path)?.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn builds_an_encoded_musicbrainz_release_search() {
        let url = build_musicbrainz_release_url("Album + More", "Artist / Name");

        assert!(url.starts_with("https://musicbrainz.org/ws/2/release/?query="));
        assert!(url.contains("&fmt=json&limit=10"));
        assert!(url.contains("%5C%2B"));
        assert!(url.contains("%5C%2F"));
    }

    #[test]
    fn selects_only_exact_artist_and_album_releases_with_front_art() {
        let response = serde_json::json!({
            "releases": [
                {
                    "id": "11111111-1111-4111-8111-111111111111",
                    "title": "Target Album",
                    "artist-credit": [{"artist": {"name": "Different Artist"}}],
                    "cover-art-archive": {"front": true}
                },
                {
                    "id": "22222222-2222-4222-8222-222222222222",
                    "title": "Target Album",
                    "artist-credit": [{"artist": {"name": "Target Artist"}}],
                    "cover-art-archive": {"front": false}
                },
                {
                    "id": "33333333-3333-4333-8333-333333333333",
                    "title": "Target Album (Deluxe)",
                    "artist-credit": [{"artist": {"name": "Target Artist"}}],
                    "cover-art-archive": {"front": true}
                },
                {
                    "id": "44444444-4444-4444-8444-444444444444",
                    "title": "Target Album",
                    "artist-credit": [{"artist": {"name": "Target Artist"}}],
                    "cover-art-archive": {"front": true}
                }
            ]
        });

        assert_eq!(
            select_musicbrainz_release_id(&response, "Target Album", "Target Artist"),
            Some("44444444-4444-4444-8444-444444444444".to_owned())
        );
    }

    #[test]
    fn validates_musicbrainz_release_ids_before_building_cover_urls() {
        assert!(is_musicbrainz_id("44444444-4444-4444-8444-444444444444"));
        assert!(!is_musicbrainz_id("not-a-release-id"));
        assert!(!is_musicbrainz_id("https://example.com/image.jpg"));
    }

    #[test]
    fn removes_only_stale_revisions_for_the_same_local_artwork_key() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let source = Path::new("/music/album/folder.jpg");
        let hash = stable_path_hash(source);
        let current = directory.path().join(format!("{hash:016x}-300-200.jpg"));
        let stale = directory.path().join(format!("{hash:016x}-200-100.jpg"));
        let unrelated = directory
            .path()
            .join(format!("{:016x}-200-100.jpg", hash.wrapping_add(1)));
        let temporary = directory
            .path()
            .join(format!("{hash:016x}-200-100.jpg.tmp-123"));
        for path in [&current, &stale, &unrelated, &temporary] {
            fs::write(path, b"fixture")?;
        }

        remove_stale_file_artwork_versions(directory.path(), hash, &current);

        assert!(current.is_file());
        assert!(!stale.exists());
        assert!(unrelated.is_file());
        assert!(temporary.is_file());
        Ok(())
    }

    #[test]
    fn removes_corrupt_and_expired_remote_artwork_cache_entries() -> anyhow::Result<()> {
        use std::time::{Duration, SystemTime};

        let directory = tempdir()?;
        let key = "corrupt artist
corrupt album";
        let (image_path, marker_path) = super::remote_cache_paths(directory.path(), key);
        fs::write(&image_path, b"not a jpeg")?;
        assert!(read_remote_cache(directory.path(), key).is_none());
        assert!(!image_path.exists());

        fs::write(&marker_path, b"")?;
        let file = fs::File::open(&marker_path)?;
        file.set_times(fs::FileTimes::new().set_modified(
            SystemTime::now() - Duration::from_secs(REMOTE_NEGATIVE_CACHE_TTL.as_secs() + 1),
        ))?;
        assert!(read_remote_cache(directory.path(), key).is_none());
        assert!(!marker_path.exists());
        Ok(())
    }

    #[test]
    fn png_migration_replaces_corrupt_jpeg_and_keeps_a_valid_duplicate() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let source = directory.path().join("cover.png");
        let destination = directory.path().join("cover.jpg");
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("test cover should allocate");
        image.fill(0x336699ff);
        image.savev(&source, "png", &[])?;
        fs::write(&destination, b"corrupt jpeg")?;

        migrate_png_file(&source, &destination)?;

        assert!(!source.exists());
        let migrated = gdk_pixbuf::Pixbuf::from_file(&destination)?;
        assert_eq!(
            (migrated.width(), migrated.height()),
            (super::ARTWORK_SIZE, super::ARTWORK_SIZE)
        );

        let duplicate = directory.path().join("duplicate.png");
        image.savev(&duplicate, "png", &[])?;
        migrate_png_file(&duplicate, &destination)?;

        assert!(!duplicate.exists());
        assert!(gdk_pixbuf::Pixbuf::from_file(&destination).is_ok());
        Ok(())
    }

    #[test]
    fn keeps_legacy_cover_images_when_metadata_is_unreadable() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let hash = "0123456789abcdef";
        let image_path = directory.path().join(format!("remote-{hash}.png"));
        let metadata_path = directory.path().join(format!("remote-{hash}.json"));
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy cover should allocate");
        image.fill(0x336699ff);
        image.savev(&image_path, "png", &[])?;
        fs::write(&metadata_path, b"broken json")?;

        migrate_legacy_remote_cache_files(directory.path());

        assert!(image_path.is_file());
        assert!(metadata_path.is_file());
        assert!(
            !directory
                .path()
                .join(format!(
                    "remote-{hash}-v{}.jpg",
                    super::COVER_CACHE_VALIDATION_VERSION
                ))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn legacy_cover_negative_migration_preserves_the_original_expiry_time() -> anyhow::Result<()> {
        use std::time::UNIX_EPOCH;

        let directory = tempdir()?;
        let hash = "0123456789abcdef";
        let image_path = directory.path().join(format!("remote-{hash}.png"));
        let metadata_path = directory.path().join(format!("remote-{hash}.json"));
        let checked_at = super::unix_timestamp().saturating_sub(3_600);
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy cover should allocate");
        image.fill(0x336699ff);
        image.savev(&image_path, "png", &[])?;
        fs::write(
            &metadata_path,
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": checked_at,
                "found": false,
                "cover_validation_version": super::COVER_CACHE_VALIDATION_VERSION
            }))?,
        )?;

        migrate_legacy_remote_cache_files(directory.path());

        let marker = super::remote_negative_cache_path_for_hash(
            directory.path(),
            u64::from_str_radix(hash, 16).unwrap(),
        );
        let modified = fs::metadata(&marker)?
            .modified()?
            .duration_since(UNIX_EPOCH)?
            .as_secs();
        assert_eq!(modified, checked_at);
        assert!(!image_path.exists());
        assert!(!metadata_path.exists());
        Ok(())
    }

    #[test]
    fn keeps_orphaned_legacy_cover_pngs_for_disk_cache_eviction() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let hash = "0123456789abcdef";
        let image_path = directory.path().join(format!("remote-{hash}.png"));
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("orphaned legacy cover should allocate");
        image.fill(0x336699ff);
        image.savev(&image_path, "png", &[])?;

        migrate_legacy_remote_cache_files(directory.path());
        super::migrate_png_cache(directory.path());

        assert!(image_path.is_file());
        assert!(!directory.path().join(format!("remote-{hash}.jpg")).exists());
        Ok(())
    }

    #[test]
    fn remote_cache_persists_images_and_negative_lookups() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let key = "example artist\nexample album";
        let pixels = ArtworkPixels {
            width: 1,
            height: 1,
            rgba: vec![12, 34, 56, 255].into(),
        };

        write_remote_cache(directory.path(), key, Some(&pixels))?;
        let cached = read_remote_cache(directory.path(), key)
            .flatten()
            .expect("cached remote image should load");
        assert_eq!((cached.width, cached.height), (pixels.width, pixels.height));
        assert_eq!(cached.rgba.len(), pixels.rgba.len());
        assert_eq!(cached.rgba[3], 255);
        for (actual, expected) in cached.rgba[..3].iter().zip(pixels.rgba[..3].iter()) {
            assert!(actual.abs_diff(*expected) <= 5);
        }

        write_remote_cache(directory.path(), key, None)?;
        assert!(read_remote_cache(directory.path(), key).is_some_and(|entry| entry.is_none()));
        Ok(())
    }

    #[test]
    fn concurrent_remote_cache_writes_keep_the_final_image_valid() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let key = "concurrent artist\nconcurrent album";
        let colors = [
            Arc::<[u8]>::from(vec![20, 40, 60, 255]),
            Arc::<[u8]>::from(vec![180, 160, 140, 255]),
        ];
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let workers = (0..8)
            .map(|index| {
                let pixels = ArtworkPixels {
                    width: 1,
                    height: 1,
                    rgba: Arc::clone(&colors[index % colors.len()]),
                };
                let cache_dir = directory.path().to_path_buf();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    write_remote_cache(&cache_dir, key, Some(&pixels))
                })
            })
            .collect::<Vec<_>>();

        for worker in workers {
            worker
                .join()
                .expect("artwork cache writer should not panic")?;
        }

        let cached = read_remote_cache(directory.path(), key)
            .flatten()
            .expect("one complete remote image should remain cached");
        assert_eq!((cached.width, cached.height), (1, 1));
        assert_eq!(cached.rgba.len(), 4);
        assert!(cached.rgba[3] >= 250);
        let temporary_files = fs::read_dir(directory.path())?
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(temporary_files, 0);
        Ok(())
    }

    #[test]
    fn cover_cache_uses_versioned_images_and_empty_negative_markers() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let key = "example artist\nexample album";
        let pixels = ArtworkPixels {
            width: 1,
            height: 1,
            rgba: vec![12, 34, 56, 255].into(),
        };

        write_remote_cache(directory.path(), key, Some(&pixels))?;
        let (image_path, marker_path) = super::remote_cache_paths(directory.path(), key);
        assert!(
            image_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("-v1.jpg")
        );
        assert!(image_path.exists());
        assert!(fs::read(&image_path)?.starts_with(&[0xff, 0xd8]));
        assert!(!marker_path.exists());
        assert!(read_remote_cache(directory.path(), key).is_some());

        write_remote_cache(directory.path(), key, None)?;
        assert!(!image_path.exists());
        assert!(marker_path.exists());
        assert_eq!(fs::metadata(&marker_path)?.len(), 0);
        assert!(read_remote_cache(directory.path(), key).is_some_and(|entry| entry.is_none()));
        assert!(
            !fs::read_dir(directory.path())?
                .filter_map(std::result::Result::ok)
                .any(|entry| entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json"))
        );
        Ok(())
    }

    #[test]
    fn migrates_png_artwork_cache_files_to_jpeg() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let png_path = directory.path().join("local-cover.png");
        let jpg_path = directory.path().join("local-cover.jpg");
        let pixbuf = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 8, 8)
            .expect("test image should allocate");
        pixbuf.fill(0x336699ff);
        pixbuf.savev(&png_path, "png", &[])?;

        super::migrate_png_cache(directory.path());

        assert!(!png_path.exists());
        assert!(jpg_path.exists());
        assert!(fs::read(&jpg_path)?.starts_with(&[0xff, 0xd8]));
        let decoded = gdk_pixbuf::Pixbuf::from_file(&jpg_path)?;
        assert_eq!((decoded.width(), decoded.height()), (8, 8));
        Ok(())
    }

    #[test]
    fn migrates_legacy_negative_cover_cache_metadata_to_empty_marker() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let key = "example artist\nexample album";
        let hash = stable_string_hash(key);
        let sidecar = directory.path().join(format!("remote-{hash:016x}.json"));
        fs::write(
            &sidecar,
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": super::unix_timestamp(),
                "found": false,
                "cover_validation_version": super::COVER_CACHE_VALIDATION_VERSION,
            }))?,
        )?;

        super::migrate_legacy_remote_cache_files(directory.path());

        assert!(!sidecar.exists());
        assert!(read_remote_cache(directory.path(), key).is_some_and(|entry| entry.is_none()));
        assert!(
            fs::read_dir(directory.path())?
                .filter_map(std::result::Result::ok)
                .all(|entry| entry
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "json"))
        );
        Ok(())
    }

    #[test]
    fn remote_cache_key_prefers_album_artist_for_album_search() {
        let track = ScannedTrack {
            path: PathBuf::from("/music/album/track.flac"),
            title: "Track Title".to_owned(),
            artist: Some("Featured Performer".to_owned()),
            additional_artists: Vec::new(),
            album_artist: Some("Album Artist".to_owned()),
            album: Some("Album Title".to_owned()),
            release_year: None,
            genres: Vec::new(),
            disc_number: None,
            track_number: None,
            duration_ms: Some(180_000),
            sample_rate: Some(44_100),
            channels: Some(2),
            codec: None,
            bit_depth: None,
            file_size_bytes: 1,
            modified_at_unix_ns: None,
        };

        assert_eq!(
            remote_search_identity(&track),
            Some(("Album Artist", "Album Title"))
        );
        assert_eq!(
            remote_cache_key(&track).as_deref(),
            Some("album artist\nalbum title")
        );

        let mut compilation = track;
        compilation.album_artist = Some("Various Artists".to_owned());
        assert_eq!(
            remote_search_identity(&compilation),
            Some(("Featured Performer", "Album Title"))
        );
    }

    #[test]
    fn cache_hash_is_stable_for_identical_paths() {
        assert_eq!(
            stable_path_hash(Path::new("/music/album/cover.jpg")),
            stable_path_hash(Path::new("/music/album/cover.jpg"))
        );
        assert_ne!(
            stable_path_hash(Path::new("/music/album/cover.jpg")),
            stable_path_hash(Path::new("/music/other/cover.jpg"))
        );
    }

    #[test]
    fn memory_cache_evicts_least_recently_used_entries_at_its_entry_limit() {
        use std::path::PathBuf;

        use super::{ArtworkCache, ArtworkPixels, MEMORY_CACHE_ENTRY_LIMIT};

        let mut cache = ArtworkCache::new();
        let pixels = || ArtworkPixels {
            width: 1,
            height: 1,
            rgba: vec![0; 4].into(),
        };

        for index in 0..MEMORY_CACHE_ENTRY_LIMIT {
            cache.insert(
                PathBuf::from(format!("album-{index}")),
                Some(pixels()),
                None,
                Some(super::ResolvedArtworkSource::File),
                false,
            );
        }

        assert!(cache.get(Path::new("album-0")).is_some());
        cache.insert(
            PathBuf::from("album-new"),
            Some(pixels()),
            None,
            Some(super::ResolvedArtworkSource::File),
            false,
        );

        assert!(cache.get(Path::new("album-0")).is_some());
        assert!(cache.get(Path::new("album-1")).is_none());
        assert!(cache.get(Path::new("album-new")).is_some());
    }

    #[test]
    fn clearing_artwork_cache_releases_cached_pixels() {
        let mut cache = super::ArtworkCache::new();
        cache.insert(
            PathBuf::from("track.flac"),
            Some(super::ArtworkPixels {
                width: 1,
                height: 1,
                rgba: vec![0; 4].into(),
            }),
            None,
            Some(super::ResolvedArtworkSource::File),
            false,
        );
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.bytes > 0);

        cache.clear();

        assert!(cache.entries.is_empty());
        assert!(cache.recency.is_empty());
        assert_eq!(cache.bytes, 0);
    }
}
