use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use directories::ProjectDirs;
use gdk_pixbuf::prelude::*;
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::artist_identity::fold_artist_diacritics;

const ARTWORK_SIZE: i32 = 256;
const MAX_PORTRAIT_ASPECT_RATIO: f64 = 2.0;
const MAX_DECODED_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_DECODED_IMAGE_DIMENSION: i32 = 16_384;
const ARTIST_MEMORY_CACHE_LIMIT: usize = 16 * 1024 * 1024;
const ARTIST_MEMORY_CACHE_ENTRY_LIMIT: usize = 128;
const ARTWORK_WORKERS: usize = 2;
const REQUEST_CAPACITY: usize = 1;
const ARTWORK_QUALITY_VERSION: u8 = 19;
const MAX_RESULTS_PER_POLL: usize = 4;
const ARTWORK_JOB_START_INTERVAL: Duration = Duration::from_millis(1_200);
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const NEGATIVE_CACHE_VERSION: u8 = 23;
const DISK_CACHE_LIMIT: u64 = 256 * 1024 * 1024;
const DISK_CACHE_TARGET: u64 = 192 * 1024 * 1024;
const WIKIMEDIA_REQUEST_INTERVAL: Duration = Duration::from_millis(1_200);
const OPENVERSE_REQUEST_INTERVAL: Duration = Duration::from_millis(700);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(7);
const OPENVERSE_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
const ARTIST_LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_WIKIDATA_IMAGE_CLAIMS: usize = 2;
const USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "/",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);
const WIKIDATA_API: &str = "https://www.wikidata.org/w/api.php";
const COMMONS_API: &str = "https://commons.wikimedia.org/w/api.php";
const OPENVERSE_API: &str = "https://api.openverse.org/v1/images/";
const MUSICBRAINZ_API: &str = "https://musicbrainz.org/ws/2";
const DEEZER_API: &str = "https://api.deezer.com";
const FANART_API: &str = "https://webservice.fanart.tv/v3.2/music";
const FANART_PROJECT_API_KEY: &str = "83df58412f0d6fd96dd946218da97d2b";
const MUSICBRAINZ_CACHE_NAMESPACE: &str = "artist-musicbrainz-identity-v2";
const MUSICBRAINZ_RELATIONS_CACHE_NAMESPACE: &str = "artist-musicbrainz-relations";
const DEEZER_ARTIST_CACHE_NAMESPACE: &str = "artist-deezer-artist-id";
const MUSICBRAINZ_CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MUSICBRAINZ_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MUSICBRAINZ_REQUEST_INTERVAL: Duration = Duration::from_millis(1_100);
const DEEZER_REQUEST_INTERVAL: Duration = Duration::from_millis(750);
const FANART_REQUEST_INTERVAL: Duration = Duration::from_millis(750);
const MAX_MUSICBRAINZ_CANDIDATES: usize = 5;
const MAX_DEEZER_CANDIDATES: usize = 20;

const MUSIC_DESCRIPTION_TERMS: &[&str] = &[
    "musician",
    "musicians",
    "musical artist",
    "musical artists",
    "recording artist",
    "recording artists",
    "music producer",
    "music producers",
    "instrumentalist",
    "instrumentalists",
    "singer",
    "singers",
    "songwriter",
    "songwriters",
    "composer",
    "composers",
    "rapper",
    "rappers",
    "guitarist",
    "guitarists",
    "pianist",
    "pianists",
    "drummer",
    "drummers",
    "bassist",
    "bassists",
    "vocalist",
    "vocalists",
    "record producer",
    "record producers",
    "disc jockey",
    "disc jockeys",
    "music group",
    "music groups",
    "musical group",
    "musical groups",
    "girl group",
    "girl groups",
    "boy band",
    "boy bands",
    "pop group",
    "pop groups",
    "hip hop group",
    "hip hop groups",
    "rap group",
    "rap groups",
    "band",
    "bands",
    "orchestra",
    "orchestras",
    "choir",
    "choirs",
    "musical ensemble",
    "musical ensembles",
    "music duo",
    "music duos",
];

const PORTRAIT_TERMS: &[&str] = &[
    "portrait",
    "portrait photography",
    "portrait photo",
    "headshot",
    "head shots",
    "press portrait",
    "publicity portrait",
    "promotional portrait",
    "official portrait",
    "artist portrait",
    "band portrait",
    "profile portrait",
    "press photo",
    "publicity photo",
    "promotional photo",
    "official photo",
    "artist photo",
    "band photo",
    "profile photo",
    "profile image",
    "press image",
    "publicity image",
    "promotional image",
    "official image",
    "artist image",
    "band image",
    "photoshoot",
    "photo shoot",
    "photo-shoot",
    "press photoshoot",
    "publicity photoshoot",
    "promotional photoshoot",
    "official photoshoot",
    "studio photoshoot",
];

const PHOTOGRAPH_TERMS: &[&str] = &[
    "photo",
    "photos",
    "photograph",
    "photographs",
    "photographic",
];

const REJECTED_IMAGE_TERMS: &[&str] = &[
    "album cover",
    "album artwork",
    "album art",
    "cover art",
    "record cover",
    "record sleeve",
    "front cover",
    "back cover",
    "lp cover",
    "cd cover",
    "single cover",
    "single artwork",
    "fan art",
    "fanart",
    "fan made",
    "fan-made",
    "fan creation",
    "fan created",
    "digital art",
    "digital painting",
    "concept art",
    "character art",
    "character design",
    "artwork",
    "art work",
    "vector art",
    "vector illustration",
    "graphic design",
    "line art",
    "sketch",
    "watercolor",
    "watercolour",
    "oil painting",
    "acrylic painting",
    "pencil drawing",
    "charcoal drawing",
    "comic art",
    "comic book",
    "anime",
    "manga",
    "cartoon",
    "3d render",
    "cgi",
    "ai generated",
    "ai art",
    "generative art",
    "generated by ai",
    "stable diffusion",
    "deviant art",
    "midjourney",
    "deviantart",
    "artstation",
    "pixiv",
    "pinterest",
    "tumblr",
    "logo",
    "emblem",
    "poster",
    "tour artwork",
    "concert",
    "on stage",
    "stage performance",
    "performing live",
    "festival crowd",
    "audience",
    "illustration",
    "drawing",
    "painting",
    "collage",
    "screenshot",
    "default avatar",
    "default image",
    "generic profile picture",
    "placeholder",
    "wallpaper",
    "landscape",
    "landscapes",
    "landscape photograph",
    "landscape photography",
    "seascape",
    "cityscape",
    "skyscape",
    "panorama",
    "panoramic view",
    "aerial view",
    "aerial photograph",
    "scenic view",
    "nature photography",
    "statue",
    "statues",
    "sculpture",
    "sculptures",
    "bust",
    "monument",
    "memorial",
    "tombstone",
    "gravestone",
    "grave marker",
    "cemetery",
    "mausoleum",
    "wax figure",
    "wax statue",
    "aircraft",
    "airplane",
    "aeroplane",
    "airliner",
    "jet aircraft",
    "airport",
    "runway",
    "cockpit",
    "compact disc",
    "optical disc",
    "cd label",
    "dvd label",
    "disc label",
    "disc scan",
    "disc artwork",
    "cd-rom",
    "dvd cover",
    "cd booklet",
    "dvd booklet",
    "tribute band",
    "tribute act",
    "tribute artist",
    "tribute group",
    "cover band",
    "impersonator",
    "lookalike",
    "look alike",
];

const AMBIGUOUS_ANIMAL_ARTIST_NAMES: &[&str] = &[
    "camel", "eagle", "eagles", "seal", "dolphin", "fox", "bear", "crow", "raven", "swan", "crane",
    "bat", "bats", "fish", "bird", "birds", "whale", "shark", "jaguar", "panther", "lion", "tiger",
    "wolf", "horse", "deer", "goat", "sheep", "rabbit", "owl", "hawk", "panda", "otter", "mole",
    "mouse", "rat", "snake", "frog", "bee", "ant", "cat", "dog",
];

const AMBIGUOUS_MUSIC_ARTIST_NAMES: &[&str] = &["halo", "health", "justice", "kansas"];

const ANIMAL_SUBJECT_TERMS: &[&str] = &[
    "animal",
    "animals",
    "animal portrait",
    "animal photograph",
    "animal photography",
    "wildlife",
    "wildlife portrait",
    "wildlife photograph",
    "wildlife photography",
    "mammal",
    "mammals",
    "fauna",
    "zoo",
    "zoological",
    "livestock",
    "dromedary",
    "bactrian camel",
    "camelid",
    "camelidae",
    "camel herd",
    "herd of camels",
    "camel riding",
    "camel rider",
    "camel in desert",
    "camel in the desert",
    "wild camel",
    "domestic camel",
    "camel species",
    "camel animal",
    "camel photograph",
    "camel photography",
    "camel portrait",
];

const NON_MUSIC_IDENTITY_TERMS: &[&str] = &[
    "gaming",
    "video game",
    "game developer",
    "game studio",
    "game publisher",
    "game franchise",
    "video game series",
    "video games",
    "game series",
    "game soundtrack",
    "video game soundtrack",
    "game music",
    "video game music",
    "game character",
    "game characters",
    "video game character",
    "video game characters",
    "software company",
    "technology company",
    "fictional character",
    "fictional universe",
];

#[derive(Clone)]
struct ArtistPortrait {
    width: i32,
    height: i32,
    rgba: Arc<[u8]>,
}

#[derive(Clone)]
struct ArtistRequest {
    key: String,
    name: String,
    position: u32,
    cancelled: Arc<AtomicBool>,
}

struct ArtistResult {
    worker_index: usize,
    key: String,
    name: String,
    position: u32,
    portrait: Option<ArtistPortrait>,
    cacheable: bool,
    cancellation: Arc<AtomicBool>,
}

struct ScheduledRetry {
    request: ArtistRequest,
    retry_at: Instant,
}

struct ImageBinding {
    id: u64,
    picture: glib::WeakRef<gtk::Picture>,
}

#[derive(Clone)]
struct CacheEntry {
    portrait: Option<ArtistPortrait>,
    loaded_at: Instant,
}

#[derive(Default)]
struct ArtistArtworkCache {
    entries: HashMap<String, CacheEntry>,
    recency: VecDeque<String>,
    bytes: usize,
}

impl ArtistArtworkCache {
    fn get(&mut self, key: &str) -> Option<CacheEntry> {
        let entry = self.entries.get(key)?.clone();
        self.touch(key);
        Some(entry)
    }

    fn insert(&mut self, key: String, entry: CacheEntry) {
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self
                .bytes
                .saturating_sub(Self::entry_bytes(&key, &previous));
        }
        self.recency.retain(|existing| existing != &key);
        self.bytes = self.bytes.saturating_add(Self::entry_bytes(&key, &entry));
        self.entries.insert(key.clone(), entry);
        self.recency.push_back(key);
        self.evict();
    }

    fn touch(&mut self, key: &str) {
        self.recency.retain(|existing| existing != key);
        self.recency.push_back(key.to_owned());
    }

    fn evict(&mut self) {
        while self.bytes > ARTIST_MEMORY_CACHE_LIMIT
            || self.entries.len() > ARTIST_MEMORY_CACHE_ENTRY_LIMIT
        {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self
                    .bytes
                    .saturating_sub(Self::entry_bytes(&oldest, &entry));
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.recency.clear();
        self.bytes = 0;
    }

    fn entry_bytes(key: &str, entry: &CacheEntry) -> usize {
        std::mem::size_of::<CacheEntry>()
            .saturating_add(key.len())
            .saturating_add(
                entry
                    .portrait
                    .as_ref()
                    .map_or(0, |portrait| portrait.rgba.len()),
            )
    }
}

#[derive(Deserialize)]
struct LegacyDiskCacheMetadata {
    checked_at_unix: u64,
    found: bool,
    #[serde(default)]
    artwork_quality_version: u8,
    #[serde(default)]
    negative_cache_version: u8,
}

struct RemoteImage {
    url: String,
    service: RemoteService,
    score: ArtistArtworkScore,
}

#[derive(Clone, Deserialize, Serialize)]
struct MusicBrainzArtistIdentity {
    musicbrainz_id: String,
    wikidata_qid: Option<String>,
    deezer_artist_id: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct MusicBrainzArtistRelations {
    wikidata_qid: Option<String>,
    deezer_artist_id: Option<u64>,
}

type ArtistArtworkLookup = fn(&str, ArtistLookupDeadline) -> Result<Option<RemoteImage>>;

fn artist_artwork_sources() -> [(&'static str, ArtistArtworkLookup); 5] {
    [
        (
            "MusicBrainz → Wikidata P18",
            find_musicbrainz_wikidata_portrait,
        ),
        ("Fanart.tv (MusicBrainz ID)", find_fanart_portrait),
        ("Deezer (MusicBrainz ID first)", find_deezer_portrait),
        ("Wikimedia Commons search", find_commons_portrait),
        ("Openverse", find_openverse_portrait),
    ]
}

#[derive(Clone, Copy)]
struct ArtistArtworkScore {
    artist_identity: u8,
    music_identity: u8,
    portrait_suitability: u8,
    source_reliability: u8,
    image_quality: u8,
}

impl ArtistArtworkScore {
    fn total(self) -> u16 {
        u16::from(self.artist_identity)
            + u16::from(self.music_identity)
            + u16::from(self.portrait_suitability)
            + u16::from(self.source_reliability)
            + u16::from(self.image_quality)
    }
}

#[derive(Clone, Copy)]
enum RemoteService {
    Wikimedia,
    Openverse,
    MusicBrainz,
    Deezer,
    FanartTV,
}

#[derive(Clone, Copy)]
struct ArtistLookupDeadline {
    expires_at: Instant,
}

impl ArtistLookupDeadline {
    fn new() -> Self {
        Self {
            expires_at: Instant::now() + ARTIST_LOOKUP_TIMEOUT,
        }
    }

    fn remaining(self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }

    fn request_timeout(self) -> Result<Duration> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Err(anyhow!(
                "Artist portrait lookup exceeded its 20-second time budget"
            ));
        }
        Ok(remaining.min(REQUEST_TIMEOUT))
    }

    fn is_expired(self) -> bool {
        Instant::now() >= self.expires_at
    }
}

#[derive(Default)]
struct RequestGate {
    last_request: Option<Instant>,
    retry_after: Option<Instant>,
}

static CLIENT: OnceLock<ureq::Agent> = OnceLock::new();
static WIKIMEDIA_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static OPENVERSE_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static MUSICBRAINZ_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static DEEZER_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static FANART_GATE: Mutex<RequestGate> = Mutex::new(RequestGate {
    last_request: None,
    retry_after: None,
});
static DISK_CACHE_PRUNE_LOCK: Mutex<()> = Mutex::new(());
static LEGACY_CACHE_MERGE_COUNTER: AtomicUsize = AtomicUsize::new(0);
static ARTWORK_JOB_GATE: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) struct ArtistArtworkLoader {
    senders: Vec<SyncSender<ArtistRequest>>,
    receiver: Receiver<ArtistResult>,
    workers: Vec<JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
    waiting: VecDeque<ArtistRequest>,
    in_flight: HashSet<String>,
    worker_busy: Vec<bool>,
    cache_dir: PathBuf,
    cache: ArtistArtworkCache,
    pending: HashSet<String>,
    cancellations: HashMap<String, Arc<AtomicBool>>,
    known_requests: HashMap<String, ArtistRequest>,
    bindings: HashMap<String, Vec<ImageBinding>>,
    scheduled_retries: HashMap<String, ScheduledRetry>,
    retry_attempts: HashMap<String, u8>,
    next_id: u64,
}

impl ArtistArtworkLoader {
    pub(crate) fn new() -> Result<Self> {
        let directories = ProjectDirs::from("io", "github", "Neyva")
            .context("Could not determine the artist artwork cache directory")?;
        let cache_dir = directories.cache_dir().join("artist-artwork");
        let _cache_guard = crate::cache::cache_io_read_guard();
        migrate_legacy_cache_directory(directories.cache_dir(), &cache_dir);
        fs::create_dir_all(&cache_dir).with_context(|| {
            format!(
                "Could not create artist artwork cache {}",
                cache_dir.display()
            )
        })?;
        migrate_png_cache(&cache_dir);
        migrate_legacy_artist_cache_files(&cache_dir);
        drop(_cache_guard);

        let (result_sender, receiver) = mpsc::channel::<ArtistResult>();
        let stopping = Arc::new(AtomicBool::new(false));
        let mut senders = Vec::with_capacity(ARTWORK_WORKERS);
        let mut workers = Vec::with_capacity(ARTWORK_WORKERS);

        for worker_index in 0..ARTWORK_WORKERS {
            let (sender, requests) = mpsc::sync_channel::<ArtistRequest>(REQUEST_CAPACITY);
            let worker_result_sender = result_sender.clone();
            let worker_cache_dir = cache_dir.clone();
            let worker_stopping = Arc::clone(&stopping);
            let worker = thread::Builder::new()
                .name(format!("neyva-artist-artwork-{worker_index}"))
                .spawn(move || {
                    let mut completed = 0_usize;
                    while let Ok(request) = requests.recv() {
                        if !wait_for_artwork_job_slot(&worker_stopping) {
                            break;
                        }
                        let (portrait, cacheable) = match load_or_fetch_portrait(
                            &request.name,
                            &request.key,
                            &worker_cache_dir,
                            &worker_stopping,
                            &request.cancelled,
                        ) {
                            Ok(result) => result,
                            Err(error) => {
                                tracing::debug!(
                                    artist = %request.name,
                                    %error,
                                    "Could not fetch an artist portrait"
                                );
                                (None, false)
                            }
                        };
                        completed = completed.saturating_add(1);
                        if completed.is_multiple_of(32) {
                            prune_disk_cache(&worker_cache_dir);
                        }
                        let _ = worker_result_sender.send(ArtistResult {
                            worker_index,
                            key: request.key,
                            name: request.name,
                            position: request.position,
                            portrait,
                            cacheable,
                            cancellation: request.cancelled,
                        });
                    }
                })
                .context("Failed to start the artist artwork worker")?;
            senders.push(sender);
            workers.push(worker);
        }
        drop(result_sender);

        Ok(Self {
            senders,
            receiver,
            workers,
            stopping,
            waiting: VecDeque::new(),
            in_flight: HashSet::new(),
            worker_busy: vec![false; ARTWORK_WORKERS],
            cache_dir,
            cache: ArtistArtworkCache::default(),
            pending: HashSet::new(),
            cancellations: HashMap::new(),
            known_requests: HashMap::new(),
            bindings: HashMap::new(),
            scheduled_retries: HashMap::new(),
            retry_attempts: HashMap::new(),
            next_id: 1,
        })
    }

    pub(crate) fn bind(&mut self, picture: &gtk::Picture, artist_name: &str, position: u32) {
        self.clear(picture);
        let key = normalize_artist_name(artist_name);
        if key.is_empty() || is_generic_artist_name(&key) {
            return;
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let binding_tag = format!("neyva-artist-artwork-{id}");
        picture.add_css_class(&binding_tag);

        let request = ArtistRequest {
            key: key.clone(),
            name: artist_name.trim().to_owned(),
            position,
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        if let Some(entry) = self.cache.get(&key) {
            apply_portrait(picture, entry.portrait.as_ref());
            if entry.portrait.is_some() || entry.loaded_at.elapsed() < NEGATIVE_CACHE_TTL {
                return;
            }
        } else if let Some(cached) = read_disk_cache(&self.cache_dir, &key) {
            apply_portrait(picture, cached.as_ref());
            self.cache.insert(
                key.clone(),
                CacheEntry {
                    portrait: cached,
                    loaded_at: Instant::now(),
                },
            );
            return;
        }

        self.known_requests.insert(key.clone(), request.clone());
        self.bindings
            .entry(key.clone())
            .or_default()
            .push(ImageBinding {
                id,
                picture: picture.downgrade(),
            });

        if self.scheduled_retries.contains_key(&key) || !self.pending.insert(key.clone()) {
            return;
        }

        self.cancellations
            .insert(key.clone(), Arc::clone(&request.cancelled));
        self.enqueue(request);
    }

    fn enqueue(&mut self, request: ArtistRequest) {
        insert_artist_request_ordered(&mut self.waiting, request);
    }

    fn dispatch_waiting(&mut self) {
        for worker_index in 0..self.senders.len() {
            if self.worker_busy[worker_index] {
                continue;
            }

            while let Some(request) = self.waiting.pop_front() {
                if !self.has_active_bindings(&request.key) {
                    self.pending.remove(&request.key);
                    self.cancellations.remove(&request.key);
                    self.known_requests.remove(&request.key);
                    self.retry_attempts.remove(&request.key);
                    continue;
                }

                let Some(sender) = self.senders.get(worker_index).cloned() else {
                    self.pending.remove(&request.key);
                    self.bindings.remove(&request.key);
                    self.cancellations.remove(&request.key);
                    break;
                };
                let key = request.key.clone();
                match sender.try_send(request) {
                    Ok(()) => {
                        self.worker_busy[worker_index] = true;
                        self.in_flight.insert(key);
                        break;
                    }
                    Err(TrySendError::Full(request)) => {
                        self.waiting.push_front(request);
                        break;
                    }
                    Err(TrySendError::Disconnected(request)) => {
                        self.pending.remove(&request.key);
                        self.bindings.remove(&request.key);
                        self.cancellations.remove(&request.key);
                        self.known_requests.remove(&request.key);
                    }
                }
            }
        }
    }

    pub(crate) fn request_shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    pub(crate) fn clear_memory_cache(&mut self) {
        self.cache.clear();
    }

    pub(crate) fn clear(&mut self, picture: &gtk::Picture) {
        let binding_ids = picture
            .css_classes()
            .iter()
            .filter_map(|class| {
                class
                    .strip_prefix("neyva-artist-artwork-")
                    .and_then(|id| id.parse::<u64>().ok())
            })
            .collect::<Vec<_>>();
        for class in picture.css_classes() {
            if class.starts_with("neyva-artist-artwork-") {
                picture.remove_css_class(&class);
            }
        }
        for binding_id in binding_ids {
            self.remove_binding(binding_id);
        }
        picture.set_visible(false);
        picture.set_tooltip_text(None);
    }

    fn remove_binding(&mut self, binding_id: u64) {
        let affected_keys = self
            .bindings
            .iter()
            .filter(|(_, bindings)| bindings.iter().any(|binding| binding.id == binding_id))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();

        for key in affected_keys {
            if let Some(bindings) = self.bindings.get_mut(&key) {
                bindings.retain(|binding| binding.id != binding_id);
            }
            if self.has_active_bindings(&key) {
                continue;
            }

            self.bindings.remove(&key);
            self.scheduled_retries.remove(&key);
            self.known_requests.remove(&key);
            self.retry_attempts.remove(&key);
            if self.in_flight.contains(&key) {
                if let Some(cancellation) = self.cancellations.get(&key) {
                    cancellation.store(true, Ordering::Relaxed);
                }
            } else {
                remove_waiting_artist_request(&mut self.waiting, &key);
                self.pending.remove(&key);
                self.cancellations.remove(&key);
            }
        }
    }

    pub(crate) fn poll(&mut self) {
        for _ in 0..MAX_RESULTS_PER_POLL {
            let Ok(result) = self.receiver.try_recv() else {
                break;
            };
            if let Some(worker_busy) = self.worker_busy.get_mut(result.worker_index) {
                *worker_busy = false;
            }
            self.in_flight.remove(&result.key);
            self.pending.remove(&result.key);
            self.cancellations.remove(&result.key);

            if result.cancellation.load(Ordering::Relaxed) {
                if !self.stopping.load(Ordering::Relaxed)
                    && self.has_active_bindings(&result.key)
                    && let Some(request) = self.known_requests.get(&result.key).cloned()
                {
                    self.retry_attempts.remove(&result.key);
                    self.scheduled_retries.remove(&result.key);
                    self.pending.insert(result.key.clone());
                    self.cancellations
                        .insert(result.key.clone(), Arc::clone(&request.cancelled));
                    self.enqueue(request);
                } else {
                    self.bindings.remove(&result.key);
                    self.known_requests.remove(&result.key);
                    self.retry_attempts.remove(&result.key);
                }
                continue;
            }

            self.known_requests.remove(&result.key);
            if result.cacheable {
                self.scheduled_retries.remove(&result.key);
                self.retry_attempts.remove(&result.key);
                self.cache.insert(
                    result.key.clone(),
                    CacheEntry {
                        portrait: result.portrait.clone(),
                        loaded_at: Instant::now(),
                    },
                );

                if let Some(bindings) = self.bindings.remove(&result.key) {
                    for binding in bindings {
                        if let Some(picture) = binding.picture.upgrade() {
                            let expected = format!("neyva-artist-artwork-{}", binding.id);
                            if picture.has_css_class(&expected) {
                                apply_portrait(&picture, result.portrait.as_ref());
                            }
                        }
                    }
                }
            } else if !self.stopping.load(Ordering::Relaxed)
                && self.has_active_bindings(&result.key)
            {
                let attempt = self.retry_attempts.entry(result.key.clone()).or_default();
                let delay = artwork_retry_delay(*attempt);
                *attempt = (*attempt).saturating_add(1);
                let retry_name = result.name;
                let _ = self.scheduled_retries.insert(
                    result.key.clone(),
                    ScheduledRetry {
                        request: ArtistRequest {
                            key: result.key.clone(),
                            name: retry_name.clone(),
                            position: result.position,
                            cancelled: Arc::new(AtomicBool::new(false)),
                        },
                        retry_at: Instant::now() + delay,
                    },
                );
                tracing::debug!(
                    artist = %retry_name,
                    retry_seconds = delay.as_secs(),
                    "Scheduled artist portrait retry after a transient failure"
                );
            } else {
                self.bindings.remove(&result.key);
                self.retry_attempts.remove(&result.key);
            }
        }

        self.dispatch_retries();
        self.dispatch_waiting();
    }

    fn has_active_bindings(&mut self, key: &str) -> bool {
        let Some(bindings) = self.bindings.get_mut(key) else {
            return false;
        };
        bindings.retain(|binding| {
            binding.picture.upgrade().is_some_and(|picture| {
                let expected = format!("neyva-artist-artwork-{}", binding.id);
                picture.has_css_class(&expected)
            })
        });
        !bindings.is_empty()
    }

    fn dispatch_retries(&mut self) {
        let now = Instant::now();
        let due = self
            .scheduled_retries
            .iter()
            .filter(|(_, retry)| retry.retry_at <= now)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();

        for key in due {
            let Some(retry) = self.scheduled_retries.remove(&key) else {
                continue;
            };
            if !self.has_active_bindings(&key) {
                self.bindings.remove(&key);
                self.retry_attempts.remove(&key);
                continue;
            }
            if self.pending.insert(key.clone()) {
                self.cancellations
                    .insert(key, Arc::clone(&retry.request.cancelled));
                self.enqueue(retry.request);
            }
        }
    }
}

impl Drop for ArtistArtworkLoader {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.senders.clear();
        self.workers.clear();
    }
}

fn insert_artist_request_ordered(waiting: &mut VecDeque<ArtistRequest>, request: ArtistRequest) {
    let index = waiting
        .iter()
        .position(|queued| {
            (queued.position, queued.key.as_str()) > (request.position, request.key.as_str())
        })
        .unwrap_or(waiting.len());
    waiting.insert(index, request);
}

fn remove_waiting_artist_request(waiting: &mut VecDeque<ArtistRequest>, key: &str) -> bool {
    let previous_len = waiting.len();
    waiting.retain(|request| request.key != key);
    waiting.len() != previous_len
}

fn artwork_retry_delay(attempt: u8) -> Duration {
    match attempt {
        0 => Duration::from_secs(2 * 60),
        1 => Duration::from_secs(10 * 60),
        _ => Duration::from_secs(30 * 60),
    }
}

fn wait_for_artwork_job_slot(stopping: &AtomicBool) -> bool {
    loop {
        if stopping.load(Ordering::Relaxed) {
            return false;
        }

        let mut gate = ARTWORK_JOB_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stopping.load(Ordering::Relaxed) {
            return false;
        }

        let wait = (*gate)
            .map(|last_started| {
                ARTWORK_JOB_START_INTERVAL
                    .saturating_sub(Instant::now().saturating_duration_since(last_started))
            })
            .unwrap_or_default();
        if wait.is_zero() {
            *gate = Some(Instant::now());
            return true;
        }

        drop(gate);
        thread::sleep(wait.min(Duration::from_millis(100)));
    }
}

fn client() -> &'static ureq::Agent {
    CLIENT.get_or_init(|| {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent(USER_AGENT)
            .build();
        ureq::Agent::new_with_config(config)
    })
}

fn request_gate(service: RemoteService) -> &'static Mutex<RequestGate> {
    match service {
        RemoteService::Wikimedia => &WIKIMEDIA_GATE,
        RemoteService::Openverse => &OPENVERSE_GATE,
        RemoteService::MusicBrainz => &MUSICBRAINZ_GATE,
        RemoteService::Deezer => &DEEZER_GATE,
        RemoteService::FanartTV => &FANART_GATE,
    }
}

fn request_interval(service: RemoteService) -> Duration {
    match service {
        RemoteService::Wikimedia => WIKIMEDIA_REQUEST_INTERVAL,
        RemoteService::Openverse => OPENVERSE_REQUEST_INTERVAL,
        RemoteService::MusicBrainz => MUSICBRAINZ_REQUEST_INTERVAL,
        RemoteService::Deezer => DEEZER_REQUEST_INTERVAL,
        RemoteService::FanartTV => FANART_REQUEST_INTERVAL,
    }
}

fn wait_for_request(
    gate: &mut RequestGate,
    service: RemoteService,
    deadline: ArtistLookupDeadline,
) -> Result<()> {
    let now = Instant::now();
    let retry_wait = gate
        .retry_after
        .map(|retry_after| retry_after.saturating_duration_since(now))
        .unwrap_or_default();
    if !retry_wait.is_zero() {
        return Err(anyhow!(
            "Image source is in rate-limit cooldown for {}s",
            retry_wait.as_secs()
        ));
    }

    let interval_wait = gate
        .last_request
        .map(|last| request_interval(service).saturating_sub(now.saturating_duration_since(last)))
        .unwrap_or_default();
    if !interval_wait.is_zero() {
        let remaining = deadline
            .expires_at
            .saturating_duration_since(Instant::now());
        if interval_wait >= remaining {
            return Err(anyhow!(
                "Artist portrait lookup deadline expired while waiting for the image source rate limit"
            ));
        }
        thread::sleep(interval_wait);
    }
    deadline.request_timeout()?;
    Ok(())
}

fn reserve_request_slot(service: RemoteService, deadline: ArtistLookupDeadline) -> Result<()> {
    let mut gate = request_gate(service)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    wait_for_request(&mut gate, service, deadline)?;
    gate.last_request = Some(Instant::now());
    Ok(())
}

fn record_response_status(
    service: RemoteService,
    status: u16,
    retry_after: Option<u64>,
) -> Result<()> {
    let mut gate = request_gate(service)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if status == 429 || status == 503 {
        let retry_after = retry_after.unwrap_or(30).min(600);
        gate.retry_after = Instant::now().checked_add(Duration::from_secs(retry_after));
        return Err(anyhow!(
            "Image source rate-limited the request (HTTP {status}); retry after {retry_after}s"
        ));
    }
    if status != 200 {
        return Err(anyhow!("Image source returned HTTP {status}"));
    }
    Ok(())
}

fn request_timeout_for_service(
    service: RemoteService,
    deadline: ArtistLookupDeadline,
) -> Result<Duration> {
    let remaining = deadline
        .expires_at
        .saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(anyhow!(
            "Artist portrait lookup exceeded its 20-second time budget"
        ));
    }
    let maximum = match service {
        RemoteService::Wikimedia
        | RemoteService::MusicBrainz
        | RemoteService::Deezer
        | RemoteService::FanartTV => REQUEST_TIMEOUT,
        RemoteService::Openverse => OPENVERSE_SEARCH_TIMEOUT,
    };
    Ok(remaining.min(maximum))
}

fn request_json(
    url: &str,
    service: RemoteService,
    deadline: ArtistLookupDeadline,
) -> Result<Value> {
    reserve_request_slot(service, deadline)?;

    let timeout = request_timeout_for_service(service, deadline)?;
    let mut response = match client()
        .get(url)
        .config()
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build()
        .call()
    {
        Ok(response) => response,
        Err(error) => {
            return Err(anyhow!(error.to_string()));
        }
    };
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    record_response_status(service, response.status().as_u16(), retry_after)?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_JSON_BYTES)
        .read_json::<Value>()
        .map_err(|error| anyhow!(error.to_string()))
}

fn request_fanart_json(url: &str, deadline: ArtistLookupDeadline) -> Result<Option<Value>> {
    let service = RemoteService::FanartTV;
    reserve_request_slot(service, deadline)?;

    let timeout = request_timeout_for_service(service, deadline)?;
    let mut response = match client()
        .get(url)
        .header("api-key", FANART_PROJECT_API_KEY)
        .config()
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build()
        .call()
    {
        Ok(response) => response,
        Err(error) => return Err(anyhow!(error.to_string())),
    };
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    record_response_status(service, response.status().as_u16(), retry_after)?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_JSON_BYTES)
        .read_json::<Value>()
        .map(Some)
        .map_err(|error| anyhow!(error.to_string()))
}

fn normalize_https_url_for_host(url: &str, expected_host: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, remainder) = if let Some((scheme, remainder)) = url.split_once("://") {
        (scheme, remainder)
    } else {
        ("https", url.strip_prefix("//")?)
    };

    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    if (!is_https && !is_http) || remainder.contains('\\') {
        return None;
    }

    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    let suffix = &remainder[authority_end..];
    if authority.is_empty()
        || !suffix.starts_with('/')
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
    let host = host.strip_suffix('.').unwrap_or(host);
    if !host.eq_ignore_ascii_case(expected_host) {
        return None;
    }

    let allowed_port = matches!(
        (is_https, port),
        (_, None) | (true, Some("443")) | (false, Some("80"))
    );
    if !allowed_port {
        return None;
    }

    Some(format!("https://{expected_host}{suffix}"))
}

fn normalize_fanart_thumbnail_url(url: &str, musicbrainz_id: &str) -> Option<String> {
    let normalized = normalize_https_url_for_host(url, "assets.fanart.tv")?;
    let path = normalized.split_once("://")?.1.split_once('/')?.1;
    let expected_prefix = format!("fanart/music/{musicbrainz_id}/artistthumb/");
    path.to_ascii_lowercase()
        .starts_with(&expected_prefix.to_ascii_lowercase())
        .then_some(normalized)
}

fn normalize_commons_thumbnail_url(url: &str) -> Option<String> {
    normalize_https_url_for_host(url, "thumb.wikimedia.org")
        .or_else(|| normalize_https_url_for_host(url, "upload.wikimedia.org"))
}

fn normalize_deezer_thumbnail_url(url: &str) -> Option<String> {
    let normalized = [
        "cdn-images.dzcdn.net",
        "cdns-images.dzcdn.net",
        "e-cdns-images.dzcdn.net",
    ]
    .iter()
    .find_map(|host| normalize_https_url_for_host(url, host))?;
    let path = normalized.split_once("://")?.1.split_once('/')?.1;
    let path = path.to_ascii_lowercase();
    if !path.starts_with("images/artist/")
        || path.starts_with("images/artist//")
        || path.starts_with("images/artist/0/")
        || path.contains("/placeholder")
        || path.contains("/default")
    {
        return None;
    }
    Some(normalized)
}

fn request_image(
    url: &str,
    service: RemoteService,
    deadline: ArtistLookupDeadline,
) -> Result<Vec<u8>> {
    let request_url = match service {
        RemoteService::Wikimedia => normalize_commons_thumbnail_url(url),
        RemoteService::Openverse => normalize_https_url_for_host(url, "api.openverse.org"),
        RemoteService::Deezer => normalize_deezer_thumbnail_url(url),
        RemoteService::FanartTV => {
            let normalized = normalize_https_url_for_host(url, "assets.fanart.tv");
            normalized.filter(|normalized| {
                normalized.contains("/fanart/music/") && normalized.contains("/artistthumb/")
            })
        }
        RemoteService::MusicBrainz => None,
    }
    .ok_or_else(|| anyhow!("Image URL did not match the selected provider"))?;

    reserve_request_slot(service, deadline)?;

    let timeout = deadline.request_timeout()?;
    let mut response = match client()
        .get(&request_url)
        .config()
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build()
        .call()
    {
        Ok(response) => response,
        Err(error) => {
            return Err(anyhow!(error.to_string()));
        }
    };
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    record_response_status(service, response.status().as_u16(), retry_after)?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    let generic_binary_type = matches!(
        media_type,
        "application/octet-stream" | "binary/octet-stream" | "application/binary"
    );
    if (!media_type.starts_with("image/") && !generic_binary_type)
        || media_type.contains("svg")
        || media_type.contains("gif")
    {
        return Err(anyhow!(
            "Image provider returned an unsupported media type: {content_type}"
        ));
    }

    response
        .body_mut()
        .with_config()
        .limit(MAX_IMAGE_BYTES)
        .read_to_vec()
        .map_err(|error| anyhow!(error.to_string()))
}

fn load_or_fetch_portrait(
    artist_name: &str,
    key: &str,
    cache_dir: &Path,
    stopping: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<(Option<ArtistPortrait>, bool)> {
    if stopping.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
        return Ok((None, false));
    }
    if let Some(cached) = read_disk_cache(cache_dir, key) {
        return Ok((cached, true));
    }
    if stopping.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
        return Ok((None, false));
    }
    let lookup_started = Instant::now();
    let deadline = ArtistLookupDeadline::new();
    let mut had_error = false;
    let mut portrait = None;

    for (source_name, lookup) in artist_artwork_sources() {
        if stopping.load(Ordering::Relaxed)
            || cancelled.load(Ordering::Relaxed)
            || deadline.is_expired()
        {
            break;
        }
        let Some(remote) = try_portrait_source(
            artist_name,
            source_name,
            lookup,
            deadline,
            stopping,
            cancelled,
            &mut had_error,
        ) else {
            continue;
        };
        if stopping.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
            break;
        }

        let download_started = Instant::now();
        match download_portrait(&remote, deadline) {
            Ok(downloaded)
                if !stopping.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) =>
            {
                tracing::debug!(
                    artist = %artist_name,
                    source = source_name,
                    candidate_score = remote.score.total(),
                    elapsed_ms = download_started.elapsed().as_millis(),
                    "Downloaded the highest-priority usable artist portrait"
                );
                portrait = Some(downloaded);
                break;
            }
            Ok(_) => break,
            Err(error) => {
                had_error = true;
                tracing::debug!(
                    artist = %artist_name,
                    source = source_name,
                    candidate_score = remote.score.total(),
                    elapsed_ms = download_started.elapsed().as_millis(),
                    %error,
                    "Could not download preferred artist portrait; trying the next source"
                );
            }
        }
    }
    if stopping.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
        return Ok((None, false));
    }

    tracing::debug!(
        artist = %artist_name,
        elapsed_ms = lookup_started.elapsed().as_millis(),
        budget_exhausted = deadline.is_expired(),
        portrait_found = portrait.is_some(),
        "Artist portrait lookup completed"
    );
    if let Some(portrait) = portrait {
        if let Err(error) = write_disk_cache(cache_dir, key, Some(&portrait)) {
            tracing::debug!(artist = %artist_name, %error, "Could not cache artist portrait");
        }
        return Ok((Some(portrait), true));
    }
    let cacheable = !had_error && !deadline.is_expired() && !stopping.load(Ordering::Relaxed);
    if cacheable && let Err(error) = write_disk_cache(cache_dir, key, None) {
        tracing::debug!(artist = %artist_name, %error, "Could not cache missing artist portrait");
    }
    Ok((None, cacheable))
}

fn try_portrait_source<F>(
    artist_name: &str,
    source_name: &str,
    lookup: F,
    deadline: ArtistLookupDeadline,
    stopping: &AtomicBool,
    cancelled: &AtomicBool,
    had_error: &mut bool,
) -> Option<RemoteImage>
where
    F: Fn(&str, ArtistLookupDeadline) -> Result<Option<RemoteImage>>,
{
    if stopping.load(Ordering::Relaxed)
        || cancelled.load(Ordering::Relaxed)
        || deadline.is_expired()
    {
        return None;
    }
    let lookup_started = Instant::now();
    match lookup(artist_name, deadline) {
        Ok(Some(remote)) => {
            tracing::debug!(
                artist = %artist_name,
                source = source_name,
                candidate_score = remote.score.total(),
                elapsed_ms = lookup_started.elapsed().as_millis(),
                "Artist portrait source returned a scored candidate"
            );
            if stopping.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
                None
            } else {
                Some(remote)
            }
        }
        Ok(None) => {
            tracing::debug!(
                artist = %artist_name,
                source = source_name,
                elapsed_ms = lookup_started.elapsed().as_millis(),
                "Artist portrait source returned no candidate"
            );
            None
        }
        Err(error) => {
            *had_error = true;
            tracing::debug!(
                artist = %artist_name,
                source = source_name,
                elapsed_ms = lookup_started.elapsed().as_millis(),
                %error,
                "Artist portrait source lookup failed"
            );
            None
        }
    }
}

fn normalize_provider_artist_name(value: &str) -> String {
    let normalized = normalize_artist_match_text(value).replace(" and ", " ");
    normalized
        .strip_prefix("the ")
        .unwrap_or(&normalized)
        .to_owned()
}

fn collaboration_primary_artist_name(value: &str) -> Option<&str> {
    for qualifier in [
        "feat ",
        "ft ",
        "featuring ",
        "with ",
        "vs ",
        "presents ",
        "x ",
    ] {
        if let Some((primary, collaborator)) = value.split_once(qualifier)
            && !primary.trim().is_empty()
            && !collaborator.trim().is_empty()
        {
            return Some(primary.trim());
        }
    }
    None
}

fn deezer_search_name(value: &str) -> String {
    let normalized = normalize_provider_artist_name(value);
    collaboration_primary_artist_name(&normalized)
        .map(str::to_owned)
        .unwrap_or_else(|| value.trim().to_owned())
}

fn artist_name_match_score(expected: &str, candidate: &str) -> u8 {
    let expected = normalize_provider_artist_name(expected);
    let candidate = normalize_provider_artist_name(candidate);
    if expected.is_empty() || candidate.is_empty() {
        return 0;
    }
    if expected == candidate {
        return 100;
    }
    if collaboration_primary_artist_name(&expected).is_some_and(|primary| primary == candidate) {
        return 90;
    }
    if expected.split_whitespace().count() < 2 {
        return 0;
    }
    for qualifier in [
        "feat ",
        "ft ",
        "featuring ",
        "with ",
        "vs ",
        "presents ",
        "x ",
    ] {
        let prefix = format!("{expected} {qualifier}");
        if candidate
            .strip_prefix(&prefix)
            .is_some_and(|suffix| !suffix.trim().is_empty())
        {
            return 95;
        }
    }
    0
}

fn musicbrainz_artist_match_score(artist: &Value, artist_name: &str) -> u8 {
    let name_score = artist
        .get("name")
        .and_then(Value::as_str)
        .map_or(0, |name| artist_name_match_score(artist_name, name));
    let alias_score = artist
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|alias| {
            alias
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| alias.as_str())
        })
        .map(|alias| artist_name_match_score(artist_name, alias))
        .max()
        .unwrap_or_default();
    name_score.max(alias_score)
}

fn is_valid_musicbrainz_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

fn is_valid_wikidata_qid(value: &str) -> bool {
    value.strip_prefix('Q').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn wikidata_qid_from_url(value: &str) -> Option<String> {
    let (scheme, remainder) = value.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") || remainder.contains('@') {
        return None;
    }
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    let authority = authority.strip_suffix(":443").unwrap_or(authority);
    if !authority.eq_ignore_ascii_case("www.wikidata.org")
        && !authority.eq_ignore_ascii_case("wikidata.org")
    {
        return None;
    }
    let path = remainder[authority_end..]
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let qid = path.rsplit('/').find(|segment| !segment.is_empty())?;
    is_valid_wikidata_qid(qid).then(|| qid.to_owned())
}

fn deezer_artist_id_from_url(value: &str) -> Option<u64> {
    let (scheme, remainder) = value.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") || remainder.contains('@') {
        return None;
    }
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = remainder[..authority_end]
        .strip_suffix(":443")
        .unwrap_or(&remainder[..authority_end]);
    if !authority.eq_ignore_ascii_case("www.deezer.com")
        && !authority.eq_ignore_ascii_case("deezer.com")
    {
        return None;
    }
    let path = remainder[authority_end..]
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let mut segments = path.trim_matches('/').split('/');
    if segments.next()? != "artist" {
        return None;
    }
    let id = segments.next()?;
    if segments.next().is_some() || id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let id = id.parse::<u64>().ok()?;
    (id > 0).then_some(id)
}

fn wikidata_entity_matches_artist_name(entity: &Value, artist_name: &str) -> bool {
    let label_matches = entity
        .get("labels")
        .and_then(|labels| labels.get("en"))
        .and_then(|label| label.get("value"))
        .and_then(Value::as_str)
        .is_some_and(|label| artist_name_match_score(artist_name, label) == 100);
    label_matches
        || entity
            .get("aliases")
            .and_then(|aliases| aliases.get("en"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|alias| alias.get("value").and_then(Value::as_str))
            .any(|alias| artist_name_match_score(artist_name, alias) == 100)
}

fn resolve_musicbrainz_artist_identity(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<MusicBrainzArtistIdentity>> {
    let cache_key = normalize_artist_match_text(artist_name);
    if cache_key.is_empty() {
        return Ok(None);
    }
    if let Some(cached) = crate::library::remote_cache::read::<MusicBrainzArtistIdentity>(
        MUSICBRAINZ_CACHE_NAMESPACE,
        &cache_key,
        MUSICBRAINZ_CACHE_TTL,
        MUSICBRAINZ_NEGATIVE_CACHE_TTL,
    ) {
        return Ok(cached);
    }

    let identity = find_musicbrainz_artist_identity(artist_name, deadline)?;
    if let Err(error) = crate::library::remote_cache::write::<MusicBrainzArtistIdentity>(
        MUSICBRAINZ_CACHE_NAMESPACE,
        &cache_key,
        identity.as_ref(),
    ) {
        tracing::debug!(
            artist = %artist_name,
            %error,
            "Could not cache MusicBrainz artist identity"
        );
    }
    Ok(identity)
}

fn find_musicbrainz_artist_identity(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<MusicBrainzArtistIdentity>> {
    let escaped_name = artist_name.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!("artist:\"{escaped_name}\" OR alias:\"{escaped_name}\"");
    let search_url = format!(
        "{MUSICBRAINZ_API}/artist/?query={}&fmt=json&limit={MAX_MUSICBRAINZ_CANDIDATES}",
        encode_query_component(&query)
    );
    let search = request_json(&search_url, RemoteService::MusicBrainz, deadline)?;
    let Some(artists) = search.get("artists").and_then(Value::as_array) else {
        if search.get("error").is_some() {
            return Err(anyhow!("MusicBrainz returned an API error"));
        }
        return Ok(None);
    };

    let mut matching_artists = HashMap::<String, u8>::new();
    for artist in artists {
        let Some(id) = artist.get("id").and_then(Value::as_str) else {
            continue;
        };
        let match_score = musicbrainz_artist_match_score(artist, artist_name);
        let match_score = if match_score == 0 { 85 } else { match_score };
        if is_valid_musicbrainz_id(id) {
            matching_artists
                .entry(id.to_owned())
                .and_modify(|score| *score = (*score).max(match_score))
                .or_insert(match_score);
        }
    }
    let Some(best_score) = matching_artists.values().copied().max() else {
        return Ok(None);
    };
    let mut best_matches = matching_artists
        .iter()
        .filter(|(_, score)| **score == best_score)
        .map(|(id, _)| id.as_str());
    let Some(mbid) = best_matches.next() else {
        return Ok(None);
    };
    if best_matches.next().is_some() {
        tracing::debug!(
            artist = %artist_name,
            best_match_score = best_score,
            "MusicBrainz artist identity is ambiguous"
        );
        return Ok(None);
    }

    let relations_cache = crate::library::remote_cache::read::<MusicBrainzArtistRelations>(
        MUSICBRAINZ_RELATIONS_CACHE_NAMESPACE,
        mbid,
        MUSICBRAINZ_CACHE_TTL,
        MUSICBRAINZ_NEGATIVE_CACHE_TTL,
    );
    let relations = if let Some(cached) = relations_cache {
        if best_score == 85 {
            let artist_url =
                format!("{MUSICBRAINZ_API}/artist/{mbid}?inc=aliases+url-rels&fmt=json");
            let artist = request_json(&artist_url, RemoteService::MusicBrainz, deadline)?;
            if musicbrainz_artist_match_score(&artist, artist_name) == 0 {
                tracing::debug!(
                    artist = %artist_name,
                    musicbrainz_id = %mbid,
                    "MusicBrainz artist lookup did not confirm an exact name or alias"
                );
                return Ok(None);
            }
        }
        cached
    } else {
        let artist_url = format!("{MUSICBRAINZ_API}/artist/{mbid}?inc=aliases+url-rels&fmt=json");
        let artist = request_json(&artist_url, RemoteService::MusicBrainz, deadline)?;
        if musicbrainz_artist_match_score(&artist, artist_name) == 0 {
            tracing::debug!(
                artist = %artist_name,
                musicbrainz_id = %mbid,
                "MusicBrainz artist lookup did not confirm an exact name or alias"
            );
            return Ok(None);
        }
        let relations = musicbrainz_artist_relations(&artist, artist_name);
        if let Err(error) = crate::library::remote_cache::write::<MusicBrainzArtistRelations>(
            MUSICBRAINZ_RELATIONS_CACHE_NAMESPACE,
            mbid,
            relations.as_ref(),
        ) {
            tracing::debug!(
                artist = %artist_name,
                musicbrainz_id = %mbid,
                %error,
                "Could not cache MusicBrainz URL relations"
            );
        }
        relations
    };

    Ok(Some(MusicBrainzArtistIdentity {
        musicbrainz_id: mbid.to_owned(),
        wikidata_qid: relations
            .as_ref()
            .and_then(|relations| relations.wikidata_qid.clone()),
        deezer_artist_id: relations
            .as_ref()
            .and_then(|relations| relations.deezer_artist_id),
    }))
}

fn musicbrainz_artist_relations(
    artist: &Value,
    artist_name: &str,
) -> Option<MusicBrainzArtistRelations> {
    let mut wikidata_ids = HashSet::new();
    let mut deezer_ids = HashSet::new();
    for relation in artist
        .get("relations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(resource) = relation
            .get("url")
            .and_then(|url| url.get("resource"))
            .and_then(Value::as_str)
        {
            if let Some(qid) = wikidata_qid_from_url(resource) {
                wikidata_ids.insert(qid);
            }
            if let Some(id) = deezer_artist_id_from_url(resource) {
                deezer_ids.insert(id);
            }
        }
    }

    let wikidata_qid = if wikidata_ids.len() == 1 {
        wikidata_ids.into_iter().next()
    } else {
        if wikidata_ids.len() > 1 {
            tracing::debug!(
                artist = %artist_name,
                wikidata_relation_count = wikidata_ids.len(),
                "MusicBrainz artist has ambiguous Wikidata relations"
            );
        }
        None
    };
    let deezer_artist_id = if deezer_ids.len() == 1 {
        deezer_ids.into_iter().next()
    } else {
        if deezer_ids.len() > 1 {
            tracing::debug!(
                artist = %artist_name,
                deezer_relation_count = deezer_ids.len(),
                "MusicBrainz artist has ambiguous Deezer relations"
            );
        }
        None
    };

    if wikidata_qid.is_none() && deezer_artist_id.is_none() {
        None
    } else {
        Some(MusicBrainzArtistRelations {
            wikidata_qid,
            deezer_artist_id,
        })
    }
}

fn find_musicbrainz_wikidata_portrait(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    let Some(qid) = resolve_musicbrainz_artist_identity(artist_name, deadline)?
        .and_then(|identity| identity.wikidata_qid)
    else {
        return Ok(None);
    };
    let entity_url = format!(
        "{WIKIDATA_API}?action=wbgetentities&ids={}&props=claims%7Cdescriptions%7Clabels%7Caliases&languages=en&format=json",
        encode_query_component(&qid)
    );
    let response = request_json(&entity_url, RemoteService::Wikimedia, deadline)?;
    let Some(entity) = response
        .get("entities")
        .and_then(|entities| entities.get(&qid))
    else {
        return Ok(None);
    };
    if !wikidata_entity_matches_artist_name(entity, artist_name) {
        tracing::debug!(
            artist = %artist_name,
            wikidata_id = %qid,
            "MusicBrainz-linked Wikidata entity failed artist name validation"
        );
        return Ok(None);
    }
    let image_names = claim_values(entity, "P18")
        .into_iter()
        .take(MAX_WIKIDATA_IMAGE_CLAIMS)
        .collect::<Vec<_>>();
    find_commons_file_portrait(artist_name, &image_names, deadline)
}

fn fanart_json_u64(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64).or_else(|| {
        value
            .get(field)
            .and_then(Value::as_str)?
            .parse::<u64>()
            .ok()
    })
}

fn fanart_artist_thumb_remote_image(response: &Value, musicbrainz_id: &str) -> Option<RemoteImage> {
    let thumbnails = response.get("artistthumb")?.as_array()?;
    let mut candidates = thumbnails
        .iter()
        .filter_map(|thumbnail| {
            let url = thumbnail
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| normalize_fanart_thumbnail_url(url, musicbrainz_id))?;
            let width = fanart_json_u64(thumbnail, "width");
            let height = fanart_json_u64(thumbnail, "height");
            let image_quality = thumbnail_quality_score(width, height);
            if image_quality == 0 {
                return None;
            }
            let likes = fanart_json_u64(thumbnail, "likes").unwrap_or_default();
            Some((
                likes,
                image_quality,
                RemoteImage {
                    url,
                    service: RemoteService::FanartTV,
                    score: ArtistArtworkScore {
                        artist_identity: 35,
                        music_identity: 20,
                        portrait_suitability: 20,
                        source_reliability: 15,
                        image_quality,
                    },
                },
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    candidates.into_iter().next().map(|(_, _, remote)| remote)
}

fn find_fanart_portrait(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    let Some(identity) = resolve_musicbrainz_artist_identity(artist_name, deadline)? else {
        return Ok(None);
    };
    if !is_valid_musicbrainz_id(&identity.musicbrainz_id) {
        return Ok(None);
    }

    let url = format!("{FANART_API}/{}", identity.musicbrainz_id);
    let Some(response) = request_fanart_json(&url, deadline)? else {
        return Ok(None);
    };
    Ok(fanart_artist_thumb_remote_image(
        &response,
        &identity.musicbrainz_id,
    ))
}

fn claim_values(entity: &Value, property: &str) -> Vec<String> {
    entity
        .get("claims")
        .and_then(|claims| claims.get(property))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|claim| {
            claim
                .get("mainsnak")
                .and_then(|snak| snak.get("datavalue"))
                .and_then(|datavalue| datavalue.get("value"))
                .and_then(|value| value.get("id").or(Some(value)))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn commons_file_titles_parameter(image_names: &[String]) -> String {
    image_names
        .iter()
        .map(|image_name| encode_query_component(&format!("File:{image_name}")))
        .collect::<Vec<_>>()
        .join("%7C")
}

fn commons_page_matches_file_title(page: &Value, image_name: &str) -> bool {
    let expected_title = normalize_search_text(&format!("File:{image_name}"));
    page.get("title")
        .and_then(Value::as_str)
        .is_some_and(|title| normalize_search_text(title) == expected_title)
}

fn find_commons_file_portrait(
    artist_name: &str,
    image_names: &[String],
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    if image_names.is_empty() {
        return Ok(None);
    }

    let titles = commons_file_titles_parameter(image_names);
    let url = format!(
        "{COMMONS_API}?action=query&format=json&prop=imageinfo%7Ccategories&titles={titles}&iiprop=url%7Cextmetadata&iiextmetadatafilter=ImageDescription%7CLicenseShortName&iiurlwidth={ARTWORK_SIZE}&cllimit=40"
    );
    let response = request_json(&url, RemoteService::Wikimedia, deadline)?;
    let Some(pages) = response
        .get("query")
        .and_then(|query| query.get("pages"))
        .and_then(Value::as_object)
    else {
        tracing::debug!(
            artist = %artist_name,
            requested_file_count = image_names.len(),
            "Wikidata Commons returned no image pages"
        );
        return Ok(None);
    };

    let returned_page_count = pages.len();
    let mut matched_file_count = 0_usize;
    let mut rejection_reasons = HashMap::<&'static str, usize>::new();

    let mut accepted_candidate_count = 0_usize;
    let mut best_candidate: Option<RemoteImage> = None;
    for image_name in image_names {
        let Some(page) = pages
            .values()
            .find(|page| commons_page_matches_file_title(page, image_name))
        else {
            continue;
        };
        matched_file_count = matched_file_count.saturating_add(1);

        match commons_remote_image_with_reason(page, false, false, false, artist_name) {
            Ok(remote) => {
                accepted_candidate_count = accepted_candidate_count.saturating_add(1);
                if best_candidate
                    .as_ref()
                    .is_none_or(|current| remote.score.total() > current.score.total())
                {
                    best_candidate = Some(remote);
                }
            }
            Err(reason) => {
                *rejection_reasons.entry(reason).or_default() += 1;
            }
        }
    }

    tracing::debug!(
        artist = %artist_name,
        requested_file_count = image_names.len(),
        returned_page_count,
        matched_file_count,
        accepted_candidate_count,
        best_score = best_candidate.as_ref().map(|candidate| candidate.score.total()),
        rejection_reasons = ?rejection_reasons,
        "Wikidata Commons image claims evaluated"
    );
    Ok(best_candidate)
}

fn commons_search_query(artist_name: &str) -> String {
    format!(
        "\"{artist_name}\" (musician OR singer OR vocalist OR band OR \"musical group\" OR composer OR songwriter OR rapper) (portrait OR headshot OR photograph OR photoshoot OR \"photo shoot\" OR wallpaper)"
    )
}

fn find_commons_portrait(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    let search_query = commons_search_query(artist_name);
    let url = format!(
        "{COMMONS_API}?action=query&format=json&generator=search&gsrnamespace=6&gsrsearch={}&gsrlimit=24&prop=imageinfo%7Ccategories&iiprop=url%7Cextmetadata&iiextmetadatafilter=ImageDescription%7CLicenseShortName&iiurlwidth={ARTWORK_SIZE}&cllimit=40",
        encode_query_component(&search_query)
    );
    let response = request_json(&url, RemoteService::Wikimedia, deadline)?;
    let Some(pages) = response
        .get("query")
        .and_then(|query| query.get("pages"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };

    let result_count = pages.len();
    let mut rejected_candidates = 0_usize;
    let mut accepted_candidate_count = 0_usize;
    let mut best_candidate: Option<RemoteImage> = None;
    let mut rejection_reasons = HashMap::<&'static str, usize>::new();
    for page in pages.values() {
        match commons_remote_image_with_reason(page, true, true, true, artist_name) {
            Ok(remote) => {
                accepted_candidate_count = accepted_candidate_count.saturating_add(1);
                if best_candidate
                    .as_ref()
                    .is_none_or(|current| remote.score.total() > current.score.total())
                {
                    best_candidate = Some(remote);
                }
            }
            Err(reason) => {
                rejected_candidates = rejected_candidates.saturating_add(1);
                *rejection_reasons.entry(reason).or_default() += 1;
            }
        }
    }
    tracing::debug!(
        artist = %artist_name,
        result_count,
        rejected_candidates,
        accepted_candidate_count,
        best_score = best_candidate.as_ref().map(|candidate| candidate.score.total()),
        rejection_reasons = ?rejection_reasons,
        "Wikimedia Commons artist portrait candidates evaluated"
    );
    Ok(best_candidate)
}

#[cfg(test)]
fn commons_remote_image(
    page: &Value,
    require_artist_match: bool,
    require_portrait_terms: bool,
    require_music_role: bool,
    artist_name: &str,
) -> Option<RemoteImage> {
    commons_remote_image_with_reason(
        page,
        require_artist_match,
        require_portrait_terms,
        require_music_role,
        artist_name,
    )
    .ok()
}

fn commons_image_url(image_info: &Value) -> std::result::Result<String, &'static str> {
    let thumbnail_url = image_info
        .get("thumburl")
        .and_then(Value::as_str)
        .ok_or("missing_thumbnail_url")?;
    normalize_commons_thumbnail_url(thumbnail_url).ok_or("untrusted_thumbnail_url")
}

fn thumbnail_quality_score(width: Option<u64>, height: Option<u64>) -> u8 {
    match (width, height) {
        (Some(width), Some(height)) if width >= 120 && height >= 120 => {
            let shorter = width.min(height);
            let longer = width.max(height);
            if longer as f64 / shorter as f64 <= MAX_PORTRAIT_ASPECT_RATIO {
                10
            } else {
                0
            }
        }
        (Some(_), Some(_)) => 0,
        _ => 8,
    }
}

fn has_reasonable_portrait_dimensions(image_info: &Value) -> bool {
    let width = image_info
        .get("thumbwidth")
        .or_else(|| image_info.get("width"))
        .and_then(Value::as_u64);
    let height = image_info
        .get("thumbheight")
        .or_else(|| image_info.get("height"))
        .and_then(Value::as_u64);
    thumbnail_quality_score(width, height) > 0
}

fn commons_remote_image_with_reason(
    page: &Value,
    require_artist_match: bool,
    require_portrait_terms: bool,
    require_music_role: bool,
    artist_name: &str,
) -> std::result::Result<RemoteImage, &'static str> {
    let title = page
        .get("title")
        .and_then(Value::as_str)
        .ok_or("missing_file_title")?;
    let image_info = page
        .get("imageinfo")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .ok_or("missing_image_info")?;
    let image_url = commons_image_url(image_info)?;
    if !has_reasonable_portrait_dimensions(image_info) {
        return Err("extreme_image_aspect_ratio");
    }

    let categories = page
        .get("categories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|category| category.get("title").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let metadata = image_info.get("extmetadata");
    let description = metadata
        .and_then(|metadata| metadata.get("ImageDescription"))
        .and_then(|value| value.get("value"))
        .and_then(Value::as_str)
        .map(plain_text)
        .unwrap_or_default();
    let context = format!("{title} {categories} {description}");
    if has_animal_subject_terms(&context)
        || has_rejected_image_terms(&context)
        || has_album_title_terms(title, artist_name)
    {
        return Err("rejected_visual_content");
    }
    if has_non_music_identity_context_in_fields([title, categories.as_str(), description.as_str()])
        || has_non_music_identity_terms(artist_name)
    {
        return Err("non_music_identity");
    }
    let artist_portrait_title = has_artist_portrait_title(artist_name, title);
    if require_portrait_terms && !has_portrait_evidence(&context) && !artist_portrait_title {
        return Err("missing_portrait_terms");
    }
    if require_artist_match && !contains_artist_name(artist_name, &context) {
        return Err("artist_name_mismatch");
    }
    if require_music_role
        && !has_music_role(&context)
        && (!artist_portrait_title || requires_music_role_for_image_search(artist_name))
    {
        return Err("missing_music_role");
    }

    let _license = metadata
        .and_then(|metadata| metadata.get("LicenseShortName"))
        .and_then(|value| value.get("value"))
        .and_then(Value::as_str)
        .map(plain_text)
        .filter(|value| !value.is_empty())
        .ok_or("missing_license_metadata")?;

    let title_match = contains_artist_name(artist_name, title);
    let description_match = contains_artist_name(artist_name, &description);
    let artist_identity = if !require_artist_match || title_match {
        35
    } else if description_match {
        33
    } else {
        31
    };
    let music_identity = if has_music_role(&context) { 20 } else { 18 };
    let portrait_suitability = if has_portrait_evidence(&context) {
        20
    } else if artist_portrait_title {
        18
    } else {
        14
    };
    let width = image_info
        .get("thumbwidth")
        .or_else(|| image_info.get("width"))
        .and_then(Value::as_u64);
    let height = image_info
        .get("thumbheight")
        .or_else(|| image_info.get("height"))
        .and_then(Value::as_u64);

    Ok(RemoteImage {
        url: image_url,
        service: RemoteService::Wikimedia,
        score: ArtistArtworkScore {
            artist_identity,
            music_identity,
            portrait_suitability,
            source_reliability: 15,
            image_quality: thumbnail_quality_score(width, height),
        },
    })
}

fn deezer_candidate_is_unambiguous(
    best_match_score: u8,
    best_fan_count: u64,
    second_match_score: u8,
    second_fan_count: u64,
) -> bool {
    best_match_score > second_match_score
        || (best_match_score == second_match_score
            && best_fan_count >= second_fan_count.saturating_mul(2).saturating_add(100))
}

fn deezer_picture_url(artist: &Value) -> Option<(String, u8)> {
    [
        ("picture_xl", 10),
        ("picture_big", 9),
        ("picture_medium", 8),
    ]
    .into_iter()
    .find_map(|(field, quality)| {
        artist
            .get(field)
            .and_then(Value::as_str)
            .and_then(normalize_deezer_thumbnail_url)
            .map(|url| (url, quality))
    })
}

fn deezer_artist_profile_by_id(
    artist_id: u64,
    deadline: ArtistLookupDeadline,
) -> Result<Option<Value>> {
    let cache_key = artist_id.to_string();
    if let Some(cached) = crate::library::remote_cache::read::<Value>(
        DEEZER_ARTIST_CACHE_NAMESPACE,
        &cache_key,
        MUSICBRAINZ_CACHE_TTL,
        MUSICBRAINZ_NEGATIVE_CACHE_TTL,
    ) {
        return Ok(cached);
    }

    let url = format!("{DEEZER_API}/artist/{artist_id}");
    let response = request_json(&url, RemoteService::Deezer, deadline)?;
    let artist = (response.get("id").and_then(Value::as_u64) == Some(artist_id)
        && response
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.trim().is_empty()))
    .then_some(response);
    if let Err(error) = crate::library::remote_cache::write::<Value>(
        DEEZER_ARTIST_CACHE_NAMESPACE,
        &cache_key,
        artist.as_ref(),
    ) {
        tracing::debug!(
            deezer_artist_id = artist_id,
            %error,
            "Could not cache Deezer artist profile"
        );
    }
    Ok(artist)
}

fn deezer_artist_remote_image(
    artist_name: &str,
    artist: &Value,
    identity_verified: bool,
) -> Option<RemoteImage> {
    let name = artist.get("name").and_then(Value::as_str)?;
    let match_score = artist_name_match_score(artist_name, name);
    if match_score == 0 {
        return None;
    }
    let (image_url, image_quality) = deezer_picture_url(artist)?;
    Some(RemoteImage {
        url: image_url,
        service: RemoteService::Deezer,
        score: ArtistArtworkScore {
            artist_identity: if identity_verified || match_score == 100 {
                35
            } else {
                33
            },
            music_identity: 20,
            portrait_suitability: 20,
            source_reliability: if identity_verified { 14 } else { 11 },
            image_quality,
        },
    })
}

fn find_deezer_portrait_by_id(
    artist_name: &str,
    artist_id: u64,
    musicbrainz_id: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    let Some(artist) = deezer_artist_profile_by_id(artist_id, deadline)? else {
        return Ok(None);
    };
    let Some(remote) = deezer_artist_remote_image(artist_name, &artist, true) else {
        tracing::debug!(
            artist = %artist_name,
            musicbrainz_id,
            deezer_artist_id = artist_id,
            "MusicBrainz-linked Deezer artist failed name or portrait validation"
        );
        return Ok(None);
    };
    Ok(Some(remote))
}

fn find_deezer_portrait(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    match resolve_musicbrainz_artist_identity(artist_name, deadline) {
        Ok(Some(identity)) => {
            if let Some(artist_id) = identity.deezer_artist_id {
                match find_deezer_portrait_by_id(
                    artist_name,
                    artist_id,
                    &identity.musicbrainz_id,
                    deadline,
                ) {
                    Ok(Some(remote)) => {
                        tracing::debug!(
                            artist = %artist_name,
                            musicbrainz_id = %identity.musicbrainz_id,
                            deezer_artist_id = artist_id,
                            "Using the MusicBrainz-linked Deezer artist portrait"
                        );
                        return Ok(Some(remote));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(
                            artist = %artist_name,
                            musicbrainz_id = %identity.musicbrainz_id,
                            deezer_artist_id = artist_id,
                            %error,
                            "MusicBrainz-linked Deezer lookup failed; trying exact-name search"
                        );
                    }
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(
                artist = %artist_name,
                %error,
                "Could not resolve MusicBrainz identity for Deezer artist lookup"
            );
        }
    }

    let search_name = deezer_search_name(artist_name);
    let url = format!(
        "{DEEZER_API}/search/artist?q={}&limit={MAX_DEEZER_CANDIDATES}",
        encode_query_component(&search_name)
    );
    let response = request_json(&url, RemoteService::Deezer, deadline)?;
    let Some(results) = response.get("data").and_then(Value::as_array) else {
        if response.get("error").is_some() {
            return Err(anyhow!("Deezer returned an API error"));
        }
        return Ok(None);
    };

    let mut candidates = results
        .iter()
        .filter_map(|artist| {
            let name = artist.get("name").and_then(Value::as_str)?;
            let match_score = artist_name_match_score(artist_name, name);
            if match_score == 0
                || artist
                    .get("id")
                    .and_then(Value::as_u64)
                    .is_none_or(|id| id == 0)
            {
                return None;
            }
            let fan_count = artist
                .get("nb_fan")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let album_count = artist
                .get("nb_album")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            Some((
                artist,
                match_score,
                fan_count,
                album_count,
                deezer_picture_url(artist),
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| right.3.cmp(&left.3))
    });
    tracing::debug!(
        artist = %artist_name,
        query = %search_name,
        result_count = results.len(),
        matching_candidates = candidates.len(),
        "Deezer artist search ranked matching candidates"
    );
    let Some((_, match_score, fan_count, _, Some(_))) = candidates.first() else {
        return Ok(None);
    };
    if let Some((_, second_match_score, second_fan_count, _, _)) = candidates.get(1)
        && !deezer_candidate_is_unambiguous(
            *match_score,
            *fan_count,
            *second_match_score,
            *second_fan_count,
        )
    {
        tracing::debug!(
            artist = %artist_name,
            best_fan_count = fan_count,
            second_fan_count,
            "Deezer artist results are ambiguous; skipping name-only image"
        );
        return Ok(None);
    }

    let Some((artist, _, _, _, _)) = candidates.first() else {
        return Ok(None);
    };
    Ok(deezer_artist_remote_image(artist_name, artist, false))
}

fn find_openverse_portrait(
    artist_name: &str,
    deadline: ArtistLookupDeadline,
) -> Result<Option<RemoteImage>> {
    let query = openverse_search_query(artist_name);
    if query.len() > 200 {
        return Ok(None);
    }
    let url = format!(
        "{OPENVERSE_API}?q={}&license=cc0%2Cby%2Cby-sa%2Cpdm&license_type=commercial&category=photograph&aspect_ratio=square%2Ctall%2Cwide&size=medium%2Clarge&filter_dead=true&mature=false&page_size=20",
        encode_query_component(&query)
    );
    let response = request_json(&url, RemoteService::Openverse, deadline)?;
    let Some(results) = response.get("results").and_then(Value::as_array) else {
        return Ok(None);
    };

    let result_count = results.len();
    let mut rejected_candidates = 0_usize;
    let mut accepted_candidate_count = 0_usize;
    let mut best_candidate: Option<RemoteImage> = None;
    let mut rejection_reasons = HashMap::<&'static str, usize>::new();
    for result in results {
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let landing_url = result
            .get("foreign_landing_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let tags = result
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|tag| tag.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let description = result
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let matched_fields = format!("{title} {tags} {landing_url}");
        let context = format!("{matched_fields} {description}");
        let license = result
            .get("license")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let allowed_license = matches!(license.as_str(), "cc0" | "by" | "by-sa" | "pdm");
        let category = result
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mature = result
            .get("mature")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let width = result
            .get("width")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let height = result
            .get("height")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let visible_artist_match = contains_artist_name(artist_name, &matched_fields);
        let description_matched = openverse_description_matched(result);
        let artist_matched = visible_artist_match || description_matched;
        let positive_photo_context = has_openverse_positive_context(artist_name, &context)
            || (description_matched && !requires_music_role_for_openverse(artist_name));
        let rejection_reason = if !allowed_license {
            Some("unsupported_license")
        } else if category != "photograph" {
            Some("not_a_photograph")
        } else if mature {
            Some("mature_image")
        } else if thumbnail_quality_score(Some(width), Some(height)) == 0 {
            Some("image_too_small_or_extreme_aspect_ratio")
        } else if has_animal_subject_terms(&context) {
            Some("non_human_subject")
        } else if !artist_matched {
            Some("artist_name_mismatch")
        } else if !positive_photo_context {
            Some("missing_music_or_portrait_context")
        } else if has_rejected_image_terms(&context) || has_album_title_terms(title, artist_name) {
            Some("rejected_visual_content")
        } else if has_non_music_identity_context(&context)
            || has_non_music_identity_terms(artist_name)
        {
            Some("non_music_identity")
        } else {
            None
        };
        if let Some(reason) = rejection_reason {
            rejected_candidates = rejected_candidates.saturating_add(1);
            *rejection_reasons.entry(reason).or_default() += 1;
            continue;
        }

        let Some(image_url) = result
            .get("thumbnail")
            .and_then(Value::as_str)
            .and_then(|url| normalize_https_url_for_host(url, "api.openverse.org"))
        else {
            rejected_candidates = rejected_candidates.saturating_add(1);
            *rejection_reasons
                .entry("invalid_thumbnail_url")
                .or_default() += 1;
            continue;
        };
        let artist_identity = if visible_artist_match { 35 } else { 28 };
        let music_identity = if has_music_role(&context) { 20 } else { 16 };
        let portrait_suitability = if has_portrait_evidence(&context) {
            20
        } else if description_matched {
            14
        } else {
            18
        };
        let candidate = RemoteImage {
            url: image_url.to_owned(),
            service: RemoteService::Openverse,
            score: ArtistArtworkScore {
                artist_identity,
                music_identity,
                portrait_suitability,
                source_reliability: 12,
                image_quality: thumbnail_quality_score(Some(width), Some(height)),
            },
        };
        accepted_candidate_count = accepted_candidate_count.saturating_add(1);
        if best_candidate
            .as_ref()
            .is_none_or(|current| candidate.score.total() > current.score.total())
        {
            best_candidate = Some(candidate);
        }
    }

    tracing::debug!(
        artist = %artist_name,
        result_count,
        rejected_candidates,
        accepted_candidate_count,
        best_score = best_candidate.as_ref().map(|candidate| candidate.score.total()),
        rejection_reasons = ?rejection_reasons,
        "Openverse artist portrait candidates evaluated"
    );
    Ok(best_candidate)
}

fn openverse_description_matched(result: &Value) -> bool {
    result
        .get("fields_matched")
        .and_then(Value::as_array)
        .is_some_and(|fields| {
            fields
                .iter()
                .any(|field| field.as_str() == Some("description"))
        })
}

fn openverse_search_query(artist_name: &str) -> String {
    format!("\"{}\"", artist_name.trim())
}

fn has_music_role(value: &str) -> bool {
    MUSIC_DESCRIPTION_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn requires_music_role_for_image_search(artist_name: &str) -> bool {
    let normalized = normalize_artist_match_text(artist_name);
    normalized.split_whitespace().count() == 1
        && (AMBIGUOUS_ANIMAL_ARTIST_NAMES.contains(&normalized.as_str())
            || AMBIGUOUS_MUSIC_ARTIST_NAMES.contains(&normalized.as_str()))
}

fn requires_music_role_for_openverse(artist_name: &str) -> bool {
    requires_music_role_for_image_search(artist_name)
}

fn has_openverse_positive_context(artist_name: &str, context: &str) -> bool {
    if requires_music_role_for_openverse(artist_name) {
        has_music_role(context)
    } else {
        has_music_role(context) || has_portrait_terms(context)
    }
}

fn has_animal_subject_terms(value: &str) -> bool {
    ANIMAL_SUBJECT_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn has_portrait_terms(value: &str) -> bool {
    PORTRAIT_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn has_photograph_terms(value: &str) -> bool {
    PHOTOGRAPH_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn has_portrait_evidence(value: &str) -> bool {
    has_portrait_terms(value) || (has_photograph_terms(value) && has_music_role(value))
}

fn has_artist_portrait_title(artist_name: &str, title: &str) -> bool {
    contains_artist_name(artist_name, title)
        && (has_portrait_terms(title) || has_photograph_terms(title))
}

fn has_rejected_image_terms(value: &str) -> bool {
    REJECTED_IMAGE_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn has_non_music_identity_terms(value: &str) -> bool {
    NON_MUSIC_IDENTITY_TERMS
        .iter()
        .any(|term| contains_normalized_phrase(value, term))
}

fn has_non_music_identity_context(value: &str) -> bool {
    has_non_music_identity_terms(value) && !has_music_role(value)
}

fn has_non_music_identity_context_in_fields<'a>(fields: impl IntoIterator<Item = &'a str>) -> bool {
    fields.into_iter().any(has_non_music_identity_context)
}

fn contains_artist_name(artist_name: &str, context: &str) -> bool {
    let normalized_context = normalize_artist_match_text(context);
    let normalized_name = normalize_artist_match_text(artist_name);
    let without_articles = normalized_name
        .split_once(' ')
        .filter(|(first, _)| matches!(*first, "the" | "a" | "an"))
        .map_or(normalized_name.as_str(), |(_, remainder)| remainder)
        .to_owned();
    let mut variants = vec![normalized_name, without_articles];
    if artist_name.contains('&') {
        variants.push(normalize_artist_match_text(
            &artist_name.replace('&', " and "),
        ));
    }
    if artist_name.contains(" and ") {
        variants.push(normalize_artist_match_text(
            &artist_name.replace(" and ", " & "),
        ));
    }

    variants
        .iter()
        .filter(|variant| !variant.is_empty())
        .any(|variant| contains_normalized_phrase(&normalized_context, variant))
}

fn normalize_artist_match_text(value: &str) -> String {
    normalize_search_text(&fold_artist_diacritics(value))
}

fn has_album_title_terms(title: &str, artist_name: &str) -> bool {
    !contains_normalized_phrase(artist_name, "album") && contains_normalized_phrase(title, "album")
}

fn contains_normalized_phrase(value: &str, phrase: &str) -> bool {
    let value = normalize_search_text(value);
    let phrase = normalize_search_text(phrase);
    let phrase_words = phrase.split_whitespace().collect::<Vec<_>>();
    if phrase_words.is_empty() {
        return false;
    }

    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(phrase_words.len())
        .any(|words| words == phrase_words.as_slice())
}

fn normalize_artist_name(value: &str) -> String {
    normalize_search_text(&fold_artist_diacritics(value))
}

fn normalize_search_text(value: &str) -> String {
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

fn is_generic_artist_name(key: &str) -> bool {
    matches!(
        key,
        "unknown" | "unknown artist" | "various artists" | "multiple artists" | "anonymous" | "va"
    ) || has_non_music_identity_terms(key)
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

fn plain_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut inside_tag = false;
    for character in value.chars() {
        match character {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => text.push(character),
            _ => {}
        }
    }
    text.replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_owned()
}

fn decoded_portrait_dimensions(width: i32, height: i32) -> Option<(i32, i32)> {
    if width < 120 || height < 120 || width.max(height) > MAX_DECODED_IMAGE_DIMENSION {
        return None;
    }

    let pixels = u64::try_from(width)
        .ok()?
        .checked_mul(u64::try_from(height).ok()?)?;
    if pixels > MAX_DECODED_IMAGE_PIXELS {
        return None;
    }

    let shorter = width.min(height);
    let longer = width.max(height);
    if f64::from(longer) / f64::from(shorter) > MAX_PORTRAIT_ASPECT_RATIO {
        return None;
    }

    let scale = (f64::from(ARTWORK_SIZE) / f64::from(shorter)).min(1.0);
    Some((
        (f64::from(width) * scale).round().max(1.0) as i32,
        (f64::from(height) * scale).round().max(1.0) as i32,
    ))
}

fn pixbuf_from_bytes(bytes: &[u8]) -> Option<gdk_pixbuf::Pixbuf> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    let dimensions = Rc::new(Cell::new(None));
    let callback_dimensions = Rc::clone(&dimensions);
    loader.connect_size_prepared(move |loader, width, height| {
        let scaled_dimensions = decoded_portrait_dimensions(width, height);
        callback_dimensions.set(Some(scaled_dimensions.is_some()));
        let (scaled_width, scaled_height) = scaled_dimensions.unwrap_or((1, 1));
        loader.set_size(scaled_width, scaled_height);
    });
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    if !dimensions.get()? {
        return None;
    }

    let pixbuf = loader.pixbuf()?;
    let width = pixbuf.width();
    let height = pixbuf.height();
    let shorter = width.min(height);
    let side = shorter;
    let crop_x = (width - side) / 2;
    let crop_y = if height > width {
        (height - side) / 4
    } else {
        (height - side) / 2
    };
    let square = pixbuf.new_subpixbuf(crop_x, crop_y, side, side);

    if side <= ARTWORK_SIZE {
        return Some(square);
    }

    square.scale_simple(ARTWORK_SIZE, ARTWORK_SIZE, gdk_pixbuf::InterpType::Bilinear)
}

fn pixels_from_pixbuf(pixbuf: &gdk_pixbuf::Pixbuf) -> Option<ArtistPortrait> {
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

    Some(ArtistPortrait {
        width,
        height,
        rgba: pixels.into(),
    })
}

fn download_portrait(
    remote: &RemoteImage,
    deadline: ArtistLookupDeadline,
) -> Result<ArtistPortrait> {
    deadline.request_timeout()?;
    let bytes = request_image(&remote.url, remote.service, deadline)?;
    deadline.request_timeout()?;
    let pixbuf = pixbuf_from_bytes(&bytes)
        .ok_or_else(|| anyhow!("Image could not be decoded as a portrait"))?;
    pixels_from_pixbuf(&pixbuf).ok_or_else(|| anyhow!("Image pixels could not be converted"))
}

fn prune_disk_cache(cache_dir: &Path) {
    let _guard = DISK_CACHE_PRUNE_LOCK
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

fn artist_image_cache_path(cache_dir: &Path, hash: &str) -> PathBuf {
    cache_dir.join(format!("{hash}-v{ARTWORK_QUALITY_VERSION}.jpg"))
}

fn negative_cache_path_for_hash(cache_dir: &Path, hash: u64) -> PathBuf {
    cache_dir.join(format!(
        "{hash:016x}-negative-v{NEGATIVE_CACHE_VERSION}.cache"
    ))
}

fn negative_cache_path(cache_dir: &Path, key: &str) -> PathBuf {
    negative_cache_path_for_hash(cache_dir, stable_hash(key))
}

fn touch_cache_file(path: &Path) {
    if let Ok(file) = fs::File::open(path)
        && let Err(error) = file.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))
    {
        tracing::debug!(path = %path.display(), %error, "Could not update artist artwork cache recency");
    }
}

fn read_disk_cache(cache_dir: &Path, key: &str) -> Option<Option<ArtistPortrait>> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let (image_path, _) = cache_paths(cache_dir, key);
    if let Ok(pixbuf) =
        gdk_pixbuf::Pixbuf::from_file_at_scale(&image_path, ARTWORK_SIZE, ARTWORK_SIZE, true)
        && let Some(portrait) = pixels_from_pixbuf(&pixbuf)
    {
        touch_cache_file(&image_path);
        return Some(Some(portrait));
    }
    if fs::symlink_metadata(&image_path).is_ok()
        && let Err(error) = fs::remove_file(&image_path)
    {
        tracing::debug!(path = %image_path.display(), %error, "Could not remove an invalid artist artwork cache image");
    }
    let marker = negative_cache_path(cache_dir, key);
    if let Some(age) = cache_file_age(&marker) {
        if age <= NEGATIVE_CACHE_TTL {
            return Some(None);
        }
        if let Err(error) = fs::remove_file(&marker) {
            tracing::debug!(path = %marker.display(), %error, "Could not remove an expired artist artwork cache marker");
        }
    } else if fs::symlink_metadata(&marker).is_ok()
        && let Err(error) = fs::remove_file(&marker)
    {
        tracing::debug!(path = %marker.display(), %error, "Could not remove an invalid artist artwork cache marker");
    }
    None
}

fn write_disk_cache(cache_dir: &Path, key: &str, portrait: Option<&ArtistPortrait>) -> Result<()> {
    let _cache_guard = crate::cache::cache_io_read_guard();
    let (image_path, _) = cache_paths(cache_dir, key);
    let _ = fs::remove_file(negative_cache_path(cache_dir, key));
    if let Some(portrait) = portrait {
        let bytes = glib::Bytes::from_owned(Arc::clone(&portrait.rgba));
        let pixbuf = gdk_pixbuf::Pixbuf::from_bytes(
            &bytes,
            gdk_pixbuf::Colorspace::Rgb,
            true,
            8,
            portrait.width,
            portrait.height,
            portrait.width.saturating_mul(4),
        );
        let temporary = image_path.with_extension(format!("jpg.tmp-{}", std::process::id()));
        if let Err(error) = save_pixbuf_as_jpeg(&pixbuf, &temporary) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary, &image_path) {
            let _ = fs::remove_file(&temporary);
            return Err(error).context("Could not finalize the artist artwork cache image");
        }
    } else {
        let _ = fs::remove_file(&image_path);
        fs::write(negative_cache_path(cache_dir, key), b"")
            .context("Could not write artist negative cache marker")?;
    }
    Ok(())
}

fn cache_paths(cache_dir: &Path, key: &str) -> (PathBuf, PathBuf) {
    let hash = stable_hash(key);
    (
        artist_image_cache_path(cache_dir, &format!("{hash:016x}")),
        negative_cache_path(cache_dir, key),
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

fn is_valid_artist_cached_image(path: &Path) -> bool {
    gdk_pixbuf::Pixbuf::from_file_at_scale(path, ARTWORK_SIZE, ARTWORK_SIZE, true)
        .ok()
        .is_some_and(|pixbuf| {
            pixbuf.width() > 0 && pixbuf.height() > 0 && pixels_from_pixbuf(&pixbuf).is_some()
        })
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

fn migrate_artist_jpeg_file(source: &Path, destination: &Path) -> Result<()> {
    let source_valid = is_valid_artist_cached_image(source);
    let destination_valid = is_valid_artist_cached_image(destination);

    match (source_valid, destination_valid) {
        (true, true) => {
            let source_modified = fs::metadata(source)
                .and_then(|metadata| metadata.modified())
                .context("Could not inspect legacy artist artwork cache recency")?;
            let destination_modified = fs::metadata(destination)
                .and_then(|metadata| metadata.modified())
                .context("Could not inspect current artist artwork cache recency")?;
            if source_modified > destination_modified {
                fs::rename(source, destination)
                    .context("Could not replace the older artist artwork cache image")?;
            } else {
                remove_cache_file_if_present(source)?;
            }
        }
        (true, false) => {
            remove_cache_file_if_present(destination)?;
            fs::rename(source, destination)
                .context("Could not migrate a validated artist cache image")?;
        }
        (false, true) => remove_cache_file_if_present(source)?,
        (false, false) => {
            remove_cache_file_if_present(source)?;
            remove_cache_file_if_present(destination)?;
        }
    }
    Ok(())
}

fn write_negative_cache_marker(path: &Path, checked_at_unix: u64) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }

    fs::write(path, b"").with_context(|| {
        format!(
            "Could not create negative artist cache marker {}",
            path.display()
        )
    })?;
    let timestamp = UNIX_EPOCH
        .checked_add(Duration::from_secs(checked_at_unix.min(unix_timestamp())))
        .context("Negative artist cache timestamp is outside the supported range")?;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(path);
            return Err(error).context("Could not open negative artist cache marker");
        }
    };
    if let Err(error) = file.set_times(fs::FileTimes::new().set_modified(timestamp)) {
        let _ = fs::remove_file(path);
        return Err(error).context("Could not preserve negative artist cache timestamp");
    }
    Ok(())
}

fn migrate_legacy_artist_cache_files(cache_dir: &Path) {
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
    }) {
        let stem = metadata_path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if stem.len() != 16 || !stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let bytes = match fs::read(metadata_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Could not read legacy artist cache metadata; keeping it for a later migration");
                continue;
            }
        };
        let metadata = match serde_json::from_slice::<LegacyDiskCacheMetadata>(&bytes) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Could not decode legacy artist cache metadata; keeping it and its image");
                continue;
            }
        };

        let image_path = cache_dir.join(format!("{stem}.jpg"));
        let migration = if metadata.found {
            if metadata.artwork_quality_version == ARTWORK_QUALITY_VERSION {
                let destination = artist_image_cache_path(cache_dir, stem);
                migrate_artist_jpeg_file(&image_path, &destination)
            } else {
                remove_cache_file_if_present(&image_path)
            }
        } else {
            let age =
                Duration::from_secs(unix_timestamp().saturating_sub(metadata.checked_at_unix));
            let marker_result = if age <= NEGATIVE_CACHE_TTL
                && metadata.negative_cache_version >= NEGATIVE_CACHE_VERSION
            {
                let hash = u64::from_str_radix(stem, 16).unwrap_or_default();
                let marker = negative_cache_path_for_hash(cache_dir, hash);
                write_negative_cache_marker(&marker, metadata.checked_at_unix)
            } else {
                Ok(())
            };
            marker_result.and_then(|()| remove_cache_file_if_present(&image_path))
        };

        match migration {
            Ok(()) => {
                if let Err(error) = fs::remove_file(metadata_path) {
                    tracing::debug!(path = %metadata_path.display(), %error, "Could not remove migrated legacy artist cache metadata");
                }
            }
            Err(error) => {
                tracing::debug!(path = %metadata_path.display(), %error, "Kept legacy artist cache metadata because its entry could not be migrated");
            }
        }
    }

    for path in entries.iter().filter(|path| {
        path.extension()
            .is_some_and(|extension| extension == "cache")
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("-negative-v") && name.contains("-local"))
    }) {
        if let Err(error) = fs::remove_file(path) {
            tracing::debug!(
                path = %path.display(),
                %error,
                "Could not remove an obsolete local image-search cache marker"
            );
        }
    }
}

fn replace_cache_file(source: &Path, destination: &Path) -> Result<()> {
    let attempt = LEGACY_CACHE_MERGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("Legacy artist cache destination has an invalid file name")?;
    let backup =
        destination.with_file_name(format!(".{name}.{}.{}.backup", std::process::id(), attempt));
    fs::rename(destination, &backup)
        .context("Could not preserve the previous artist cache entry before replacement")?;
    if let Err(error) = fs::rename(source, destination) {
        if let Err(restore_error) = fs::rename(&backup, destination) {
            tracing::error!(
                backup = %backup.display(),
                destination = %destination.display(),
                %restore_error,
                "Could not restore the previous artist cache entry after a failed migration"
            );
        }
        return Err(error)
            .context("Could not replace the artist cache entry with its newer version");
    }
    if let Err(error) = fs::remove_file(&backup) {
        tracing::debug!(path = %backup.display(), %error, "Could not remove the replaced artist cache backup");
    }
    Ok(())
}

fn same_file_contents(left: &Path, right: &Path) -> Result<bool> {
    let left_metadata = fs::metadata(left)?;
    let right_metadata = fs::metadata(right)?;
    if left_metadata.len() != right_metadata.len() {
        return Ok(false);
    }
    Ok(fs::read(left)? == fs::read(right)?)
}

fn merge_legacy_artist_cache_file(source: &Path, destination: &Path) -> Result<bool> {
    if !destination.exists() {
        fs::rename(source, destination).context("Could not move a legacy artist cache entry")?;
        return Ok(true);
    }

    let extension = source.extension().and_then(|extension| extension.to_str());
    match extension {
        Some("jpg") => {
            let source_valid = is_valid_artist_cached_image(source);
            let destination_valid = is_valid_artist_cached_image(destination);
            match (source_valid, destination_valid) {
                (true, true) => {
                    let source_modified = fs::metadata(source)?.modified()?;
                    let destination_modified = fs::metadata(destination)?.modified()?;
                    if source_modified > destination_modified {
                        replace_cache_file(source, destination)?;
                    } else {
                        remove_cache_file_if_present(source)?;
                    }
                    Ok(true)
                }
                (true, false) => {
                    remove_cache_file_if_present(destination)?;
                    fs::rename(source, destination).context(
                        "Could not replace a corrupt artist image with a valid legacy image",
                    )?;
                    Ok(true)
                }
                (false, true) => {
                    remove_cache_file_if_present(source)?;
                    Ok(true)
                }
                (false, false) => {
                    remove_cache_file_if_present(source)?;
                    remove_cache_file_if_present(destination)?;
                    Ok(true)
                }
            }
        }
        Some("json") => {
            let source_metadata = fs::read(source)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<LegacyDiskCacheMetadata>(&bytes).ok());
            let destination_metadata = fs::read(destination)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<LegacyDiskCacheMetadata>(&bytes).ok());
            match (source_metadata, destination_metadata) {
                (Some(source_metadata), Some(destination_metadata)) => {
                    if source_metadata.checked_at_unix > destination_metadata.checked_at_unix {
                        replace_cache_file(source, destination)?;
                    } else {
                        remove_cache_file_if_present(source)?;
                    }
                    Ok(true)
                }
                (Some(_), None) => {
                    replace_cache_file(source, destination)?;
                    Ok(true)
                }
                (None, Some(_)) => {
                    remove_cache_file_if_present(source)?;
                    Ok(true)
                }
                (None, None) if same_file_contents(source, destination)? => {
                    remove_cache_file_if_present(source)?;
                    Ok(true)
                }
                (None, None) => Ok(false),
            }
        }
        Some("cache") => {
            let source_metadata = fs::metadata(source)?;
            let destination_metadata = fs::metadata(destination)?;
            if source_metadata.len() == 0 && destination_metadata.len() == 0 {
                let source_modified = source_metadata.modified()?;
                let destination_modified = destination_metadata.modified()?;
                if source_modified > destination_modified {
                    replace_cache_file(source, destination)?;
                } else {
                    remove_cache_file_if_present(source)?;
                }
                Ok(true)
            } else if same_file_contents(source, destination)? {
                remove_cache_file_if_present(source)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        _ if same_file_contents(source, destination)? => {
            remove_cache_file_if_present(source)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn migrate_legacy_cache_directory(cache_root: &Path, cache_dir: &Path) {
    let legacy_dir = cache_root.join("artist-artwork-v4");
    if !legacy_dir.is_dir() {
        return;
    }

    if !cache_dir.exists() {
        if let Err(error) = fs::rename(&legacy_dir, cache_dir) {
            tracing::debug!(
                path = %legacy_dir.display(),
                destination = %cache_dir.display(),
                %error,
                "Could not move the previous artist artwork cache"
            );
        }
        return;
    }

    let Ok(entries) = fs::read_dir(&legacy_dir) else {
        return;
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(path = %legacy_dir.display(), %error, "Could not read a legacy artist cache entry");
                continue;
            }
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }

        let source = entry.path();
        let Some(name) = source.file_name() else {
            continue;
        };
        let destination = cache_dir.join(name);
        match merge_legacy_artist_cache_file(&source, &destination) {
            Ok(true) => {}
            Ok(false) => tracing::debug!(
                path = %source.display(),
                destination = %destination.display(),
                "Kept both artist cache entries because their contents could not be safely merged"
            ),
            Err(error) => tracing::debug!(
                path = %source.display(),
                destination = %destination.display(),
                %error,
                "Could not migrate a legacy artist cache entry"
            ),
        }
    }

    if let Err(error) = fs::remove_dir(&legacy_dir) {
        tracing::debug!(path = %legacy_dir.display(), %error, "Kept the previous artist artwork cache directory because it still contains unmerged entries");
    }
}

fn save_pixbuf_as_jpeg(pixbuf: &gdk_pixbuf::Pixbuf, path: &Path) -> Result<()> {
    let width = pixbuf.width();
    let height = pixbuf.height();
    let channels =
        usize::try_from(pixbuf.n_channels()).context("Invalid artist artwork channel count")?;
    let row_stride =
        usize::try_from(pixbuf.rowstride()).context("Invalid artist artwork row stride")?;
    let width_usize = usize::try_from(width).context("Invalid artist artwork width")?;
    let height_usize = usize::try_from(height).context("Invalid artist artwork height")?;
    if width <= 0 || height <= 0 || channels < 3 || (pixbuf.has_alpha() && channels < 4) {
        return Err(anyhow!("Artist artwork has an invalid pixel format"));
    }

    let source_row_length = width_usize
        .checked_mul(channels)
        .ok_or_else(|| anyhow!("Artist artwork row is too large"))?;
    let required_source_length = height_usize
        .saturating_sub(1)
        .checked_mul(row_stride)
        .and_then(|offset| offset.checked_add(source_row_length))
        .ok_or_else(|| anyhow!("Artist artwork buffer is too large"))?;
    let source = pixbuf.read_pixel_bytes();
    let source = source.as_ref();
    if source.len() < required_source_length {
        return Err(anyhow!("Artist artwork pixel buffer is truncated"));
    }

    let output_length = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| anyhow!("Artist artwork output is too large"))?;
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
        .context("Could not encode the artist artwork cache as JPEG")?;
    Ok(())
}

fn migrate_artist_png_file(source: &Path, destination: &Path) -> Result<()> {
    if is_valid_artist_cached_image(destination) {
        fs::remove_file(source)
            .context("Could not remove a verified duplicate legacy artist PNG cache")?;
        return Ok(());
    }

    if fs::symlink_metadata(destination).is_ok() {
        remove_cache_file_if_present(destination)?;
    }

    let temporary = destination.with_extension(format!("jpg.migrate-{}", std::process::id()));
    let migrated = gdk_pixbuf::Pixbuf::from_file_at_scale(source, ARTWORK_SIZE, ARTWORK_SIZE, true)
        .context("Could not read legacy artist PNG cache")
        .and_then(|pixbuf| {
            if pixbuf.width() <= 0 || pixbuf.height() <= 0 || pixels_from_pixbuf(&pixbuf).is_none()
            {
                anyhow::bail!("Legacy artist PNG cache has invalid image pixels");
            }
            save_pixbuf_as_jpeg(&pixbuf, &temporary)
        })
        .and_then(|()| {
            fs::rename(&temporary, destination)
                .context("Could not finalize legacy artist JPEG cache")
        });

    match migrated {
        Ok(()) => {
            fs::remove_file(source).context("Could not remove migrated artist PNG cache")?;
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
        {
            continue;
        }

        let jpg_path = png_path.with_extension("jpg");
        if let Err(error) = migrate_artist_png_file(&png_path, &jpg_path) {
            tracing::debug!(path = %png_path.display(), %error, "Could not migrate legacy artist PNG cache");
        }
    }
}

fn stable_hash(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn apply_portrait(picture: &gtk::Picture, portrait: Option<&ArtistPortrait>) {
    let Some(portrait) = portrait else {
        picture.set_visible(false);
        picture.set_tooltip_text(None);
        return;
    };

    let bytes = glib::Bytes::from_owned(Arc::clone(&portrait.rgba));
    let texture = gdk::MemoryTexture::new(
        portrait.width,
        portrait.height,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        portrait.width as usize * 4,
    );
    picture.set_paintable(Some(&texture));
    picture.set_tooltip_text(None);
    picture.set_visible(true);
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::{Instant, UNIX_EPOCH};

    use super::{
        ARTIST_LOOKUP_TIMEOUT, ARTWORK_QUALITY_VERSION, ArtistArtworkScore, ArtistLookupDeadline,
        ArtistRequest, NEGATIVE_CACHE_TTL, NEGATIVE_CACHE_VERSION, OPENVERSE_SEARCH_TIMEOUT,
        REQUEST_TIMEOUT, RemoteService, artwork_retry_delay, cache_paths,
        commons_file_titles_parameter, commons_image_url, commons_page_matches_file_title,
        commons_remote_image, commons_remote_image_with_reason, commons_search_query,
        contains_artist_name, has_album_title_terms, has_animal_subject_terms, has_music_role,
        has_non_music_identity_context, has_non_music_identity_terms,
        has_openverse_positive_context, has_portrait_evidence, has_portrait_terms,
        has_rejected_image_terms, insert_artist_request_ordered, is_generic_artist_name,
        migrate_legacy_artist_cache_files, migrate_legacy_cache_directory, migrate_png_cache,
        normalize_artist_match_text, normalize_artist_name, normalize_commons_thumbnail_url,
        normalize_https_url_for_host, openverse_search_query, read_disk_cache,
        remove_waiting_artist_request, request_timeout_for_service,
        requires_music_role_for_image_search, requires_music_role_for_openverse, stable_hash,
        thumbnail_quality_score, wait_for_artwork_job_slot, write_disk_cache,
    };

    #[test]
    fn artist_artwork_scoring_uses_the_agreed_weights_and_thumbnail_sized_quality() {
        let perfect = ArtistArtworkScore {
            artist_identity: 35,
            music_identity: 20,
            portrait_suitability: 20,
            source_reliability: 15,
            image_quality: 10,
        };
        let openverse_photo = ArtistArtworkScore {
            artist_identity: 35,
            music_identity: 20,
            portrait_suitability: 20,
            source_reliability: 12,
            image_quality: 10,
        };
        let weaker_identity = ArtistArtworkScore {
            artist_identity: 31,
            music_identity: 16,
            portrait_suitability: 20,
            source_reliability: 15,
            image_quality: 10,
        };

        assert_eq!(perfect.total(), 100);
        assert!(openverse_photo.total() < perfect.total());
        assert!(openverse_photo.total() > weaker_identity.total());
        assert_eq!(thumbnail_quality_score(Some(120), Some(120)), 10);
        assert_eq!(thumbnail_quality_score(Some(2400), Some(1600)), 10);
        assert_eq!(thumbnail_quality_score(None, None), 8);
        assert_eq!(thumbnail_quality_score(Some(119), Some(300)), 0);
        assert_eq!(thumbnail_quality_score(Some(400), Some(100)), 0);
    }

    #[test]
    fn rejects_portrait_dimensions_that_exceed_decode_limits() {
        assert_eq!(
            super::decoded_portrait_dimensions(2_000, 1_000),
            Some((512, 256))
        );
        assert_eq!(
            super::decoded_portrait_dimensions(800, 800),
            Some((256, 256))
        );
        assert_eq!(
            super::decoded_portrait_dimensions(120, 240),
            Some((120, 240))
        );
        assert_eq!(super::decoded_portrait_dimensions(100, 200), None);
        assert_eq!(super::decoded_portrait_dimensions(20_000, 20_000), None);
        assert_eq!(super::decoded_portrait_dimensions(8_192, 4_097), None);
        assert_eq!(
            super::decoded_portrait_dimensions(1_000, 600),
            Some((427, 256))
        );
    }

    #[test]
    fn artist_memory_cache_evicts_least_recently_used_portraits_within_its_byte_limit() {
        let mut cache = super::ArtistArtworkCache::default();
        let portrait = || super::ArtistPortrait {
            width: 1,
            height: 1,
            rgba: vec![0; super::ARTIST_MEMORY_CACHE_LIMIT / 3].into(),
        };
        let loaded_at = Instant::now();

        cache.insert(
            "first".to_owned(),
            super::CacheEntry {
                portrait: Some(portrait()),
                loaded_at,
            },
        );
        cache.insert(
            "second".to_owned(),
            super::CacheEntry {
                portrait: Some(portrait()),
                loaded_at,
            },
        );
        assert!(cache.get("first").is_some());
        cache.insert(
            "third".to_owned(),
            super::CacheEntry {
                portrait: Some(portrait()),
                loaded_at,
            },
        );

        assert!(cache.get("first").is_some());
        assert!(cache.get("second").is_none());
        assert!(cache.get("third").is_some());
        assert!(cache.bytes <= super::ARTIST_MEMORY_CACHE_LIMIT);
    }

    #[test]
    fn provider_url_validation_normalizes_safe_urls_and_rejects_spoofed_hosts() {
        assert_eq!(
            normalize_https_url_for_host(
                "HTTPS://UPLOAD.WIKIMEDIA.ORG:443/wikipedia/commons/thumb/example.jpg",
                "upload.wikimedia.org"
            ),
            Some("https://upload.wikimedia.org/wikipedia/commons/thumb/example.jpg".to_owned())
        );
        assert_eq!(
            normalize_https_url_for_host(
                "http://upload.wikimedia.org:80/wikipedia/commons/example.jpg",
                "upload.wikimedia.org"
            ),
            Some("https://upload.wikimedia.org/wikipedia/commons/example.jpg".to_owned())
        );
        assert_eq!(
            normalize_commons_thumbnail_url(
                "https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg"
            ),
            Some("https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg".to_owned())
        );
        assert_eq!(
            normalize_commons_thumbnail_url("https://upload.wikimedia.org/legacy-example.jpg"),
            Some("https://upload.wikimedia.org/legacy-example.jpg".to_owned())
        );
        assert_eq!(
            normalize_commons_thumbnail_url(
                "https://thumb.wikimedia.org.attacker.example/image.jpg"
            ),
            None
        );
        assert_eq!(
            normalize_https_url_for_host(
                "//api.openverse.org/image/example/thumb/",
                "api.openverse.org"
            ),
            Some("https://api.openverse.org/image/example/thumb/".to_owned())
        );
        assert_eq!(
            normalize_https_url_for_host(
                "https://upload.wikimedia.org.attacker.example/image.jpg",
                "upload.wikimedia.org"
            ),
            None
        );
        assert_eq!(
            normalize_https_url_for_host(
                "https://upload.wikimedia.org@attacker.example/image.jpg",
                "upload.wikimedia.org"
            ),
            None
        );
        assert_eq!(
            normalize_https_url_for_host(
                "http://upload.wikimedia.org:8080/image.jpg",
                "upload.wikimedia.org"
            ),
            None
        );
        assert_eq!(
            normalize_https_url_for_host(
                "https://attacker.example/upload.wikimedia.org/image.jpg",
                "upload.wikimedia.org"
            ),
            None
        );
    }

    #[test]
    fn artist_artwork_uses_two_background_workers() {
        assert_eq!(super::ARTWORK_WORKERS, 2);
    }

    #[test]
    fn artist_artwork_requests_follow_library_position_order() {
        let mut waiting = VecDeque::new();
        for (position, name) in [
            (3, "Delta"),
            (1, "Bravo"),
            (4, "Echo"),
            (0, "Alpha"),
            (2, "Charlie"),
        ] {
            insert_artist_request_ordered(
                &mut waiting,
                ArtistRequest {
                    key: normalize_artist_name(name),
                    name: name.to_owned(),
                    position,
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
            );
        }

        let names = waiting
            .into_iter()
            .map(|request| request.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["Alpha", "Bravo", "Charlie", "Delta", "Echo"]
                .map(str::to_owned)
                .to_vec()
        );
    }

    #[test]
    fn artist_artwork_queue_discards_requests_after_their_last_binding_is_removed() {
        let mut waiting = VecDeque::new();
        for (position, name) in [(0, "Visible Artist"), (1, "Scrolled Away Artist")] {
            insert_artist_request_ordered(
                &mut waiting,
                ArtistRequest {
                    key: normalize_artist_name(name),
                    name: name.to_owned(),
                    position,
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
            );
        }

        assert!(remove_waiting_artist_request(
            &mut waiting,
            "scrolled away artist"
        ));
        assert_eq!(waiting.len(), 1);
        assert_eq!(
            waiting.front().map(|request| request.name.as_str()),
            Some("Visible Artist")
        );
        assert!(!remove_waiting_artist_request(
            &mut waiting,
            "missing artist"
        ));
    }

    #[test]
    fn cancelled_artist_portrait_lookup_stops_before_provider_requests() {
        let cache_dir = tempfile::tempdir().unwrap();
        let stopping = std::sync::atomic::AtomicBool::new(false);
        let cancelled = std::sync::atomic::AtomicBool::new(true);

        let result = super::load_or_fetch_portrait(
            "Example Artist",
            "example artist",
            cache_dir.path(),
            &stopping,
            &cancelled,
        )
        .unwrap();

        assert!(result.0.is_none());
        assert!(!result.1);
    }

    #[test]
    fn batches_wikidata_commons_file_titles_and_matches_returned_pages() {
        let image_names = vec![
            "Karen O.jpg".to_owned(),
            "Gustavo Santaolalla.png".to_owned(),
        ];

        assert_eq!(
            commons_file_titles_parameter(&image_names),
            "File%3AKaren%20O.jpg%7CFile%3AGustavo%20Santaolalla.png"
        );
        assert!(commons_page_matches_file_title(
            &serde_json::json!({"title": "File:Karen_O.jpg"}),
            "Karen O.jpg"
        ));
        assert!(commons_page_matches_file_title(
            &serde_json::json!({"title": "File:Gustavo Santaolalla.png"}),
            "Gustavo Santaolalla.png"
        ));
        assert!(!commons_page_matches_file_title(
            &serde_json::json!({"title": "File:Different Artist.jpg"}),
            "Karen O.jpg"
        ));
    }

    #[test]
    fn artist_lookup_requests_are_limited_to_seven_seconds_and_the_remaining_budget() {
        let deadline = ArtistLookupDeadline::new();
        assert_eq!(deadline.request_timeout().unwrap(), REQUEST_TIMEOUT);
        assert_eq!(REQUEST_TIMEOUT, std::time::Duration::from_secs(7));
        assert_eq!(ARTIST_LOOKUP_TIMEOUT, std::time::Duration::from_secs(20));

        let short_deadline = ArtistLookupDeadline {
            expires_at: Instant::now() + std::time::Duration::from_secs(2),
        };
        let timeout = short_deadline.request_timeout().unwrap();
        assert!(timeout <= std::time::Duration::from_secs(2));
        assert!(!timeout.is_zero());
    }

    #[test]
    fn openverse_search_timeout_allows_a_longer_provider_response() {
        let deadline = ArtistLookupDeadline {
            expires_at: Instant::now() + std::time::Duration::from_secs(15),
        };
        assert_eq!(
            request_timeout_for_service(RemoteService::Openverse, deadline).unwrap(),
            OPENVERSE_SEARCH_TIMEOUT
        );
        assert_eq!(
            request_timeout_for_service(RemoteService::Wikimedia, deadline).unwrap(),
            REQUEST_TIMEOUT
        );
        assert_eq!(OPENVERSE_SEARCH_TIMEOUT, std::time::Duration::from_secs(10));

        let short_deadline = ArtistLookupDeadline {
            expires_at: Instant::now() + std::time::Duration::from_secs(2),
        };
        let remaining_timeout =
            request_timeout_for_service(RemoteService::Openverse, short_deadline).unwrap();
        assert!(remaining_timeout <= std::time::Duration::from_secs(2));
        assert!(remaining_timeout > std::time::Duration::from_secs(1));
    }

    #[test]
    fn expired_artist_lookup_deadline_rejects_more_requests() {
        let deadline = ArtistLookupDeadline {
            expires_at: Instant::now() - std::time::Duration::from_millis(1),
        };
        assert!(deadline.request_timeout().is_err());
    }

    #[test]
    fn artwork_retry_backoff_is_bounded() {
        assert_eq!(artwork_retry_delay(0), std::time::Duration::from_secs(120));
        assert_eq!(artwork_retry_delay(1), std::time::Duration::from_secs(600));
        assert_eq!(
            artwork_retry_delay(2),
            std::time::Duration::from_secs(1_800)
        );
        assert_eq!(
            artwork_retry_delay(20),
            std::time::Duration::from_secs(1_800)
        );
    }

    #[test]
    fn artist_negative_cache_uses_empty_versioned_marker_files() {
        let directory = tempfile::tempdir().unwrap();
        let key = "Example Artist";

        write_disk_cache(directory.path(), key, None).unwrap();
        assert!(read_disk_cache(directory.path(), key).is_some_and(|entry| entry.is_none()));

        let marker_path = super::negative_cache_path(directory.path(), key);
        assert_eq!(
            marker_path.extension().and_then(|value| value.to_str()),
            Some("cache")
        );
        assert_eq!(fs::metadata(marker_path).unwrap().len(), 0);
        assert!(
            !directory
                .path()
                .join(format!("{:016x}.json", stable_hash(key)))
                .exists()
        );
    }

    #[test]
    fn removes_corrupt_artist_images_and_expired_negative_markers() {
        use std::time::{Duration, SystemTime};

        let directory = tempfile::tempdir().unwrap();
        let key = "Cache Cleanup Artist";
        let (image_path, marker_path) = cache_paths(directory.path(), key);
        fs::write(&image_path, b"not a jpeg").unwrap();
        assert!(read_disk_cache(directory.path(), key).is_none());
        assert!(!image_path.exists());

        write_disk_cache(directory.path(), key, None).unwrap();
        let file = fs::File::open(&marker_path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(
            SystemTime::now() - Duration::from_secs(NEGATIVE_CACHE_TTL.as_secs() + 1),
        ))
        .unwrap();
        assert!(read_disk_cache(directory.path(), key).is_none());
        assert!(!marker_path.exists());
    }

    #[test]
    fn artwork_job_pacing_stops_after_shutdown() {
        let stopping = std::sync::atomic::AtomicBool::new(true);
        assert!(!wait_for_artwork_job_slot(&stopping));
    }

    #[test]
    fn migrates_previous_artist_cache_to_stable_directory() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_root = std::env::temp_dir().join(format!(
            "neyva-artist-cache-directory-{}-{unique}",
            std::process::id()
        ));
        let legacy_dir = cache_root.join("artist-artwork-v4");
        let cache_dir = cache_root.join("artist-artwork");
        fs::create_dir_all(&legacy_dir).unwrap();
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy portrait should allocate");
        image.fill(0x336699ff);
        image
            .savev(legacy_dir.join("0123456789abcdef.jpg"), "jpeg", &[])
            .unwrap();
        fs::write(
            legacy_dir.join("0123456789abcdef.json"),
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": super::unix_timestamp(),
                "found": true,
                "artwork_quality_version": ARTWORK_QUALITY_VERSION
            }))
            .unwrap(),
        )
        .unwrap();
        let negative_key = "Negative Artist";
        let negative_hash = format!("{:016x}", super::stable_hash(negative_key));
        fs::write(
            legacy_dir.join(format!("{negative_hash}.json")),
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": super::unix_timestamp(),
                "found": false,
                "negative_cache_version": NEGATIVE_CACHE_VERSION
            }))
            .unwrap(),
        )
        .unwrap();

        migrate_legacy_cache_directory(&cache_root, &cache_dir);
        migrate_legacy_artist_cache_files(&cache_dir);

        assert!(
            cache_dir
                .join(format!("0123456789abcdef-v{ARTWORK_QUALITY_VERSION}.jpg"))
                .exists()
        );
        assert!(!cache_dir.join("0123456789abcdef.jpg").exists());
        assert!(!cache_dir.join("0123456789abcdef.json").exists());
        assert!(read_disk_cache(&cache_dir, negative_key).is_some_and(|entry| entry.is_none()));
        assert!(!cache_dir.join(format!("{negative_hash}.json")).exists());
        assert!(!legacy_dir.exists());

        fs::remove_dir_all(cache_root).unwrap();
    }

    #[test]
    fn legacy_directory_migration_keeps_conflicting_unrecognized_files() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_dir = directory.path().join("artist-artwork-v4");
        let current_dir = directory.path().join("artist-artwork");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&current_dir).unwrap();
        fs::write(legacy_dir.join("custom.bin"), b"legacy value").unwrap();
        fs::write(current_dir.join("custom.bin"), b"current value").unwrap();

        migrate_legacy_cache_directory(directory.path(), &current_dir);

        assert_eq!(
            fs::read(legacy_dir.join("custom.bin")).unwrap(),
            b"legacy value"
        );
        assert_eq!(
            fs::read(current_dir.join("custom.bin")).unwrap(),
            b"current value"
        );
        assert!(legacy_dir.is_dir());
    }

    #[test]
    fn legacy_directory_migration_replaces_a_corrupt_current_image() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_dir = directory.path().join("artist-artwork-v4");
        let current_dir = directory.path().join("artist-artwork");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&current_dir).unwrap();
        let name = format!("0123456789abcdef-v{ARTWORK_QUALITY_VERSION}.jpg");
        let source = legacy_dir.join(&name);
        let destination = current_dir.join(&name);
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy portrait should allocate");
        image.fill(0x336699ff);
        image.savev(&source, "jpeg", &[]).unwrap();
        fs::write(&destination, b"corrupt image").unwrap();

        migrate_legacy_cache_directory(directory.path(), &current_dir);

        assert!(!source.exists());
        assert!(super::is_valid_artist_cached_image(&destination));
        assert!(!legacy_dir.exists());
    }

    #[test]
    fn keeps_legacy_artist_images_when_the_metadata_sidecar_is_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let stem = "0123456789abcdef";
        let image_path = directory.path().join(format!("{stem}.jpg"));
        let metadata_path = directory.path().join(format!("{stem}.json"));
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy portrait should allocate");
        image.fill(0x336699ff);
        image.savev(&image_path, "jpeg", &[]).unwrap();
        fs::write(&metadata_path, b"broken json").unwrap();

        migrate_legacy_artist_cache_files(directory.path());

        assert!(image_path.is_file());
        assert!(metadata_path.is_file());
        assert!(
            !directory
                .path()
                .join(format!("{stem}-v{ARTWORK_QUALITY_VERSION}.jpg"))
                .exists()
        );
    }

    #[test]
    fn legacy_artist_negative_migration_preserves_the_original_expiry_time() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("negative.cache");
        let checked_at = super::unix_timestamp().saturating_sub(3_600);

        super::write_negative_cache_marker(&marker, checked_at).unwrap();

        let modified = fs::metadata(&marker)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(modified, checked_at);
    }

    #[test]
    fn replaces_a_corrupt_current_artist_image_with_a_valid_legacy_image() {
        let directory = tempfile::tempdir().unwrap();
        let stem = "0123456789abcdef";
        let source = directory.path().join(format!("{stem}.jpg"));
        let destination = directory
            .path()
            .join(format!("{stem}-v{ARTWORK_QUALITY_VERSION}.jpg"));
        let image = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 320, 320)
            .expect("legacy portrait should allocate");
        image.fill(0x336699ff);
        image.savev(&source, "jpeg", &[]).unwrap();
        fs::write(
            directory.path().join(format!("{stem}.json")),
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": super::unix_timestamp(),
                "found": true,
                "artwork_quality_version": ARTWORK_QUALITY_VERSION
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(&destination, b"corrupt image").unwrap();

        migrate_legacy_artist_cache_files(directory.path());

        assert!(!source.exists());
        assert!(!directory.path().join(format!("{stem}.json")).exists());
        assert!(super::is_valid_artist_cached_image(&destination));
    }

    #[test]
    fn removes_obsolete_local_image_search_negative_cache_markers() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_dir = std::env::temp_dir().join(format!(
            "neyva-artist-cache-local-marker-cleanup-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&cache_dir).unwrap();

        let hash = format!("{:016x}", super::stable_hash("Artist"));
        let old_enabled_marker = cache_dir.join(format!(
            "{hash}-negative-v{}-local11.cache",
            NEGATIVE_CACHE_VERSION
        ));
        let old_disabled_marker = cache_dir.join(format!(
            "{hash}-negative-v{}-local0.cache",
            NEGATIVE_CACHE_VERSION
        ));
        let current_marker =
            cache_dir.join(format!("{hash}-negative-v{}.cache", NEGATIVE_CACHE_VERSION));

        fs::write(&old_enabled_marker, b"").unwrap();
        fs::write(&old_disabled_marker, b"").unwrap();
        fs::write(&current_marker, b"").unwrap();

        migrate_legacy_artist_cache_files(&cache_dir);

        assert!(!old_enabled_marker.exists());
        assert!(!old_disabled_marker.exists());
        assert!(current_marker.exists());

        fs::remove_dir_all(cache_dir).unwrap();
    }

    #[test]
    fn artist_cache_uses_jpeg_files() {
        let (image_path, _) = cache_paths(Path::new("/tmp/artist-cache"), "Example Artist");
        assert_eq!(
            image_path
                .extension()
                .and_then(|extension| extension.to_str()),
            Some("jpg")
        );
    }

    #[test]
    fn migrates_legacy_png_artist_cache_to_jpeg() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_dir = std::env::temp_dir().join(format!(
            "neyva-artist-cache-migration-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&cache_dir).unwrap();

        let png_path = cache_dir.join("0123456789abcdef.png");
        let jpg_path = cache_dir.join("0123456789abcdef.jpg");
        let pixbuf = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 8, 8).unwrap();
        pixbuf.fill(0x336699ff);
        pixbuf.savev(&png_path, "png", &[]).unwrap();
        fs::write(
            cache_dir.join("0123456789abcdef.json"),
            serde_json::to_vec(&serde_json::json!({
                "checked_at_unix": super::unix_timestamp(),
                "found": true,
                "artwork_quality_version": ARTWORK_QUALITY_VERSION
            }))
            .unwrap(),
        )
        .unwrap();

        migrate_png_cache(&cache_dir);
        migrate_legacy_artist_cache_files(&cache_dir);

        let migrated_path =
            cache_dir.join(format!("0123456789abcdef-v{ARTWORK_QUALITY_VERSION}.jpg"));
        assert!(!png_path.exists());
        assert!(!jpg_path.exists());
        assert!(migrated_path.exists());
        let migrated = gdk_pixbuf::Pixbuf::from_file(&migrated_path).unwrap();
        assert!(!migrated.has_alpha());

        fs::remove_dir_all(cache_dir).unwrap();
    }

    #[test]
    fn rejects_company_and_video_game_metadata_as_artist_names() {
        for name in [
            "Valve (Gaming company)",
            "Capcom Team (gaming)",
            "Halo (video game)",
        ] {
            let normalized = normalize_artist_name(name);
            assert!(is_generic_artist_name(&normalized), "{name}");
        }
        assert!(!is_generic_artist_name("the game"));
        assert!(!is_generic_artist_name("the album leaf"));
    }

    #[test]
    fn requires_contiguous_artist_name_and_positive_portrait_evidence() {
        assert!(contains_artist_name(
            "Doom:VS",
            "Doom:VS portrait photograph"
        ));
        assert!(contains_artist_name(
            "The Weeknd",
            "Weeknd portrait photograph"
        ));
        assert!(!contains_artist_name(
            "Jimi Hendrix",
            "Halo video game - Jimi soundtrack and Hendrix interview"
        ));
        assert!(has_music_role("Swedish funeral doom metal band"));
        assert!(has_portrait_terms("official artist portrait photograph"));
        assert!(!has_portrait_terms("Adele wallpaper"));
        assert!(has_portrait_evidence("Adele photoshoot"));
        assert!(has_portrait_evidence("Edenbridge official band image"));
        assert!(!has_portrait_evidence("Adele generic image"));
        assert!(requires_music_role_for_image_search("Halo"));
        assert!(requires_music_role_for_image_search("Kansas"));
        assert!(requires_music_role_for_openverse("Camel"));
        assert!(!requires_music_role_for_openverse("Black Label Society"));
        assert!(!has_openverse_positive_context(
            "Camel",
            "Camel portrait photograph"
        ));
        assert!(has_openverse_positive_context(
            "Camel",
            "Camel progressive rock band portrait photograph"
        ));
        assert!(has_openverse_positive_context(
            "Black Label Society",
            "Black Label Society portrait photograph"
        ));
        assert!(has_animal_subject_terms(
            "Camel animal portrait photographed in the Sahara"
        ));
        assert!(has_animal_subject_terms(
            "Bactrian camel wildlife photograph"
        ));
        assert!(!has_animal_subject_terms(
            "Camel progressive rock band portrait photograph"
        ));
        assert!(has_portrait_evidence("Adele musician photograph"));
        assert!(!has_portrait_evidence("Adele musician landscape"));
        assert!(has_rejected_image_terms("Adele wallpaper"));
        assert!(!has_portrait_terms("album cover artwork"));
        assert!(!has_album_title_terms(
            "The Album Leaf portrait photograph",
            "The Album Leaf"
        ));
        assert!(has_album_title_terms(
            "Example Artist - New Album",
            "Example Artist"
        ));
    }

    #[test]
    fn normalizes_artist_names_without_losing_unicode_letters() {
        assert_eq!(normalize_artist_name("Björk"), "bjork");
        assert_eq!(normalize_artist_name("Bjork"), "bjork");
        assert_eq!(normalize_artist_name("The  Weeknd"), "the weeknd");
        assert_eq!(
            normalize_artist_match_text("Daniel Änghede"),
            "daniel anghede"
        );
    }

    #[test]
    fn matches_artist_names_across_accents_and_conjunction_variants() {
        assert!(contains_artist_name(
            "Daniel Änghede",
            "Daniel Anghede portrait photograph"
        ));
        assert!(contains_artist_name(
            "José González",
            "Jose Gonzalez official musician photo"
        ));
        assert!(contains_artist_name(
            "Colin & Caroline",
            "Colin and Caroline portrait photograph"
        ));
        assert!(contains_artist_name(
            "Hall and Oates",
            "Hall & Oates official photo"
        ));
        assert!(!contains_artist_name(
            "Jimi Hendrix",
            "Halo video game - Jimi soundtrack and Hendrix interview"
        ));
    }

    #[test]
    fn rejects_non_music_identity_descriptions() {
        assert!(has_music_role("American singer-songwriter"));
        assert!(has_music_role("British rock band"));
        assert!(has_music_role("Musical artist and producer"));
        assert!(has_music_role("Recording artist"));
        assert!(!has_music_role("American actor and film director"));
        assert!(!has_music_role("Visual artist"));
    }

    #[test]
    fn game_soundtrack_metadata_does_not_disqualify_music_creators() {
        let composer_context = "Dutch video game soundtrack composer";
        assert!(has_non_music_identity_terms(composer_context));
        assert!(has_music_role(composer_context));
        assert!(!has_non_music_identity_context(composer_context));
        assert!(has_non_music_identity_context(
            "Science fiction video game franchise"
        ));
    }

    #[test]
    fn artist_image_search_requires_matching_name_and_portrait_context() {
        let context = "Portrait photographs of David Bowie musicians";
        assert!(contains_artist_name("David Bowie", context));
        assert!(has_portrait_terms(context));
        assert!(has_music_role(context));
        assert!(!contains_artist_name("David Byrne", context));
    }

    #[test]
    fn provider_artist_matching_handles_articles_accents_and_collaboration_suffixes() {
        assert_eq!(super::artist_name_match_score("The Weeknd", "Weeknd"), 100);
        assert_eq!(super::artist_name_match_score("Björk", "Bjork"), 100);
        assert_eq!(
            super::artist_name_match_score("Simon & Garfunkel", "Simon and Garfunkel"),
            100
        );
        assert_eq!(
            super::artist_name_match_score("The Black Keys", "Black Keys feat. Example Artist"),
            95
        );
        assert_eq!(
            super::artist_name_match_score("The Black Keys feat. Example Artist", "Black Keys"),
            90
        );
        assert_eq!(
            super::artist_name_match_score("Halo featuring Guest Artist", "Halo"),
            90
        );
        assert_eq!(super::artist_name_match_score("Nirvana", "Nirvana UK"), 0);
        assert_eq!(
            super::artist_name_match_score("Halo", "Halo feat. Example Artist"),
            0
        );
    }

    #[test]
    fn deezer_search_uses_the_primary_artist_for_collaboration_tags() {
        assert_eq!(
            super::deezer_search_name("The Black Keys feat. Example Artist"),
            "black keys"
        );
        assert_eq!(
            super::deezer_search_name("Artist One featuring Guest Artist"),
            "artist one"
        );
        assert_eq!(
            super::deezer_search_name("Simon & Garfunkel"),
            "Simon & Garfunkel"
        );
    }

    #[test]
    fn musicbrainz_artist_matching_accepts_exact_aliases_only() {
        let alias_match = serde_json::json!({
            "name": "Avril Ramona Lavigne",
            "aliases": [{"name": "Avril Lavigne"}]
        });
        let unrelated = serde_json::json!({
            "name": "Avril Ramona Lavigne",
            "aliases": [{"name": "Avril Ramona"}]
        });

        assert_eq!(
            super::musicbrainz_artist_match_score(&alias_match, "Avril Lavigne"),
            100
        );
        assert_eq!(
            super::musicbrainz_artist_match_score(&unrelated, "Avril Lavigne"),
            0
        );
    }

    #[test]
    fn validates_musicbrainz_ids_and_wikidata_relation_urls() {
        assert!(super::is_valid_musicbrainz_id(
            "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d"
        ));
        assert!(!super::is_valid_musicbrainz_id(
            "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600z"
        ));
        assert!(super::is_valid_wikidata_qid("Q42"));
        assert!(!super::is_valid_wikidata_qid("Q"));
        assert!(!super::is_valid_wikidata_qid("Q42?redirect=no"));

        assert_eq!(
            super::wikidata_qid_from_url("https://www.wikidata.org/wiki/Q42"),
            Some("Q42".to_owned())
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://www.deezer.com/artist/123456"),
            Some(123456)
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://deezer.com/artist/987654/"),
            Some(987654)
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://www.deezer.com/album/123456"),
            None
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://www.deezer.com.attacker.invalid/artist/123"),
            None
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://www.deezer.com@attacker.invalid/artist/123"),
            None
        );
        assert_eq!(
            super::deezer_artist_id_from_url("http://www.deezer.com/artist/123"),
            None
        );
        assert_eq!(
            super::deezer_artist_id_from_url("https://www.deezer.com/artist/0"),
            None
        );
        assert_eq!(
            super::wikidata_qid_from_url("https://wikidata.org/entity/Q12345"),
            Some("Q12345".to_owned())
        );
        assert_eq!(
            super::wikidata_qid_from_url("https://www.wikidata.org.attacker.invalid/wiki/Q42"),
            None
        );
        assert_eq!(
            super::wikidata_qid_from_url("https://www.wikidata.org@attacker.invalid/wiki/Q42"),
            None
        );
        assert_eq!(
            super::wikidata_qid_from_url("http://www.wikidata.org/wiki/Q42"),
            None
        );
    }

    #[test]
    fn musicbrainz_relations_accept_unique_wikidata_and_deezer_ids_independently() {
        let artist = serde_json::json!({
            "relations": [
                {"url": {"resource": "https://www.wikidata.org/wiki/Q42"}},
                {"url": {"resource": "https://www.deezer.com/artist/123456"}},
                {"url": {"resource": "https://www.deezer.com/artist/123456/"}}
            ]
        });
        let relations = super::musicbrainz_artist_relations(&artist, "Example Artist").unwrap();
        assert_eq!(relations.wikidata_qid.as_deref(), Some("Q42"));
        assert_eq!(relations.deezer_artist_id, Some(123456));

        let ambiguous_wikidata = serde_json::json!({
            "relations": [
                {"url": {"resource": "https://www.wikidata.org/wiki/Q42"}},
                {"url": {"resource": "https://www.wikidata.org/wiki/Q43"}},
                {"url": {"resource": "https://www.deezer.com/artist/123456"}}
            ]
        });
        let relations =
            super::musicbrainz_artist_relations(&ambiguous_wikidata, "Example Artist").unwrap();
        assert_eq!(relations.wikidata_qid, None);
        assert_eq!(relations.deezer_artist_id, Some(123456));

        let ambiguous_deezer = serde_json::json!({
            "relations": [
                {"url": {"resource": "https://www.wikidata.org/wiki/Q42"}},
                {"url": {"resource": "https://www.deezer.com/artist/123456"}},
                {"url": {"resource": "https://www.deezer.com/artist/654321"}}
            ]
        });
        let relations =
            super::musicbrainz_artist_relations(&ambiguous_deezer, "Example Artist").unwrap();
        assert_eq!(relations.wikidata_qid.as_deref(), Some("Q42"));
        assert_eq!(relations.deezer_artist_id, None);
    }

    #[test]
    fn validates_deezer_artist_image_hosts_and_rejects_placeholders() {
        assert_eq!(
            super::normalize_deezer_thumbnail_url(
                "https://cdn-images.dzcdn.net/images/artist/12345/1000x1000-000000-80-0-0.jpg"
            ),
            Some(
                "https://cdn-images.dzcdn.net/images/artist/12345/1000x1000-000000-80-0-0.jpg"
                    .to_owned()
            )
        );
        assert_eq!(
            super::normalize_deezer_thumbnail_url(
                "https://e-cdns-images.dzcdn.net/images/artist/12345/500x500.jpg"
            ),
            Some("https://e-cdns-images.dzcdn.net/images/artist/12345/500x500.jpg".to_owned())
        );
        assert_eq!(
            super::normalize_deezer_thumbnail_url(
                "https://cdn-images.dzcdn.net/images/artist//500x500.jpg"
            ),
            None
        );
        assert_eq!(
            super::normalize_deezer_thumbnail_url(
                "https://cdn-images.dzcdn.net/images/artist/0/500x500.jpg"
            ),
            None
        );
        assert_eq!(
            super::normalize_deezer_thumbnail_url(
                "https://attacker.invalid/images/artist/123/portrait.jpg"
            ),
            None
        );
    }

    #[test]
    fn deezer_artist_portrait_requires_the_musicbrainz_linked_artist_name() {
        let matching = serde_json::json!({
            "name": "The Black Keys",
            "picture_xl": "https://cdn-images.dzcdn.net/images/artist/12345/1000x1000.jpg"
        });
        let unrelated = serde_json::json!({
            "name": "Black Keys Tribute",
            "picture_xl": "https://cdn-images.dzcdn.net/images/artist/12345/1000x1000.jpg"
        });

        assert!(super::deezer_artist_remote_image("The Black Keys", &matching, true).is_some());
        assert!(super::deezer_artist_remote_image("The Black Keys", &unrelated, true).is_none());
    }

    #[test]
    fn deezer_fan_counts_only_resolve_equal_name_matches_when_dominant() {
        assert!(super::deezer_candidate_is_unambiguous(
            100, 5_000, 95, 4_900
        ));
        assert!(super::deezer_candidate_is_unambiguous(
            100, 5_000, 100, 1_000
        ));
        assert!(!super::deezer_candidate_is_unambiguous(
            100, 5_000, 100, 4_900
        ));
        assert!(!super::deezer_candidate_is_unambiguous(100, 0, 100, 0));
    }

    #[test]
    fn wikidata_mb_linked_entities_must_match_the_artist_name() {
        let matching = serde_json::json!({
            "labels": {"en": {"value": "Avril Ramona Lavigne"}},
            "aliases": {"en": [{"value": "Avril Lavigne"}]}
        });
        let unrelated = serde_json::json!({
            "labels": {"en": {"value": "Avril Ramona Lavigne"}},
            "aliases": {"en": [{"value": "Avril Ramona"}]}
        });

        assert!(super::wikidata_entity_matches_artist_name(
            &matching,
            "Avril Lavigne"
        ));
        assert!(!super::wikidata_entity_matches_artist_name(
            &unrelated,
            "Avril Lavigne"
        ));
    }

    #[test]
    fn rejects_album_art_and_logos_from_image_search_results() {
        assert!(has_rejected_image_terms("David Bowie album cover artwork"));
        assert!(has_rejected_image_terms("Portrait logo of a band"));
        assert!(has_rejected_image_terms("David Bowie fan art"));
        assert!(has_rejected_image_terms("David Bowie fanart portrait"));
        assert!(has_rejected_image_terms(
            "generic artist profile placeholder"
        ));
        assert!(has_rejected_image_terms("default avatar image"));
        assert!(has_rejected_image_terms("Digital painting of a musician"));
        assert!(has_rejected_image_terms(
            "AI generated portrait illustration"
        ));
        assert!(!has_rejected_image_terms("Portrait photograph of a singer"));
        assert!(has_rejected_image_terms("Adele wallpaper"));
        assert!(has_rejected_image_terms("Nirvana tribute band portrait"));
        assert!(has_rejected_image_terms("Artist impersonator photograph"));
        assert!(has_rejected_image_terms("Celebrity lookalike portrait"));
    }

    #[test]
    fn openverse_description_matches_are_available_as_lower_confidence_evidence() {
        let description_match = serde_json::json!({
            "fields_matched": ["description"]
        });
        let title_match = serde_json::json!({
            "fields_matched": ["title"]
        });
        let missing_match = serde_json::json!({});

        assert!(super::openverse_description_matched(&description_match));
        assert!(!super::openverse_description_matched(&title_match));
        assert!(!super::openverse_description_matched(&missing_match));
    }

    #[test]
    fn openverse_query_uses_only_the_exact_artist_phrase() {
        let query = openverse_search_query("Citizen Soldier");
        assert_eq!(query, "\"Citizen Soldier\"");
        assert!(!query.contains("musician"));
        assert!(!query.contains("portrait"));
        assert!(query.len() <= 200);

        let long_artist_name = "A".repeat(120);
        let broad_query = openverse_search_query(&long_artist_name);
        assert!(broad_query.contains(&long_artist_name));
        assert_eq!(broad_query.len(), long_artist_name.len() + 2);
        assert!(broad_query.len() <= 200);
    }

    #[test]
    fn commons_search_requires_the_exact_artist_and_photo_context() {
        let query = commons_search_query("Example Artist");
        assert!(query.starts_with("\"Example Artist\""));
        assert!(query.contains("musician"));
        assert!(query.contains("portrait"));
        assert!(query.contains("photoshoot"));
    }

    #[test]
    fn artist_portrait_sources_follow_identity_and_provider_priority() {
        let sources = super::artist_artwork_sources().map(|(name, _)| name);
        assert_eq!(
            sources,
            [
                "MusicBrainz → Wikidata P18",
                "Fanart.tv (MusicBrainz ID)",
                "Deezer (MusicBrainz ID first)",
                "Wikimedia Commons search",
                "Openverse",
            ]
        );
    }

    #[test]
    fn fanart_artist_portraits_use_only_trusted_artistthumb_images() {
        let musicbrainz_id = "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d";
        let other_musicbrainz_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let artist_base_url = format!("https://assets.fanart.tv/fanart/music/{musicbrainz_id}");
        let other_artist_base_url =
            format!("https://assets.fanart.tv/fanart/music/{other_musicbrainz_id}");
        let untrusted_base_url =
            format!("https://cdn.example.invalid/fanart/music/{musicbrainz_id}");
        let response = serde_json::json!({
            "artistthumb": [
                {
                    "url": format!("{artist_base_url}/artistthumb/low.jpg"),
                    "likes": "99",
                    "width": 80,
                    "height": 80
                },
                {
                    "url": format!("{artist_base_url}/artistthumb/high.jpg"),
                    "likes": "12",
                    "width": 1000,
                    "height": 1000
                },
                {
                    "url": format!("{untrusted_base_url}/artistthumb/untrusted.jpg"),
                    "likes": "1000",
                    "width": 1000,
                    "height": 1000
                },
                {
                    "url": format!("{other_artist_base_url}/artistthumb/wrong-artist.jpg"),
                    "likes": "1000",
                    "width": 1000,
                    "height": 1000
                }
            ],
            "artistbackground": [{
                "url": format!("{artist_base_url}/artistbackground/background.jpg"),
                "likes": "10000",
                "width": 1920,
                "height": 1080
            }]
        });

        let remote = super::fanart_artist_thumb_remote_image(&response, musicbrainz_id).unwrap();
        assert!(remote.url.ends_with("/high.jpg"));
        assert!(matches!(remote.service, super::RemoteService::FanartTV));
        assert_eq!(remote.score.artist_identity, 35);
        assert_eq!(remote.score.image_quality, 10);
    }

    #[test]
    fn fanart_thumbnail_url_requires_the_expected_artist_and_trusted_host() {
        let musicbrainz_id = "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d";
        let other_musicbrainz_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let valid =
            format!("https://assets.fanart.tv/fanart/music/{musicbrainz_id}/artistthumb/123.jpg");
        let wrong_artist_url = format!(
            "https://assets.fanart.tv/fanart/music/{other_musicbrainz_id}/artistthumb/123.jpg"
        );
        let untrusted_host_url =
            format!("https://attacker.invalid/fanart/music/{musicbrainz_id}/artistthumb/123.jpg");
        let non_thumbnail_url = format!(
            "https://assets.fanart.tv/fanart/music/{musicbrainz_id}/artistbackground/123.jpg"
        );

        assert_eq!(
            super::normalize_fanart_thumbnail_url(&valid, musicbrainz_id),
            Some(valid)
        );
        assert_eq!(
            super::normalize_fanart_thumbnail_url(&non_thumbnail_url, musicbrainz_id),
            None
        );
        assert_eq!(
            super::normalize_fanart_thumbnail_url(&untrusted_host_url, musicbrainz_id),
            None
        );
        assert_eq!(
            super::normalize_fanart_thumbnail_url(&wrong_artist_url, musicbrainz_id),
            None
        );
    }

    #[test]
    fn ignores_generic_artist_placeholders() {
        assert!(is_generic_artist_name("various artists"));
        assert!(is_generic_artist_name("unknown artist"));
        assert!(!is_generic_artist_name("The Example Band"));
    }

    #[test]
    fn commons_image_url_requires_a_trusted_thumbnail_without_original_fallback() {
        let image_info = serde_json::json!({
            "thumburl": "https://thumb.wikimedia.org/wikipedia/commons/thumb/thumbnail.jpg",
            "url": "https://upload.wikimedia.org/wikipedia/commons/original.jpg"
        });
        assert_eq!(
            commons_image_url(&image_info).as_deref(),
            Ok("https://thumb.wikimedia.org/wikipedia/commons/thumb/thumbnail.jpg")
        );

        let legacy_thumbnail = serde_json::json!({
            "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/legacy-thumbnail.jpg"
        });
        assert_eq!(
            commons_image_url(&legacy_thumbnail).as_deref(),
            Ok("https://upload.wikimedia.org/wikipedia/commons/thumb/legacy-thumbnail.jpg")
        );

        let original_only = serde_json::json!({
            "url": "https://upload.wikimedia.org/wikipedia/commons/original.jpg"
        });
        assert_eq!(
            commons_image_url(&original_only),
            Err("missing_thumbnail_url")
        );

        let untrusted_thumbnail = serde_json::json!({
            "thumburl": "https://cdn.example.invalid/thumbnail.jpg",
            "url": "https://upload.wikimedia.org/wikipedia/commons/original.jpg"
        });
        assert_eq!(
            commons_image_url(&untrusted_thumbnail),
            Err("untrusted_thumbnail_url")
        );

        assert_eq!(
            commons_image_url(&serde_json::json!({})),
            Err("missing_thumbnail_url")
        );
    }

    #[test]
    fn commons_portrait_uses_a_raster_thumbnail_regardless_of_original_file_suffix() {
        for extension in ["tiff", "svg"] {
            let page = serde_json::json!({
                "title": format!("File:Example Artist portrait.{extension}"),
                "imageinfo": [{
                    "thumburl": "https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg",
                    "url": format!("https://upload.wikimedia.org/wikipedia/commons/example.{extension}"),
                    "descriptionurl": "https://commons.wikimedia.org/wiki/File:Example_Artist_portrait",
                    "extmetadata": {
                        "ImageDescription": {"value": "Portrait photograph of Example Artist, an American musician"},
                        "LicenseShortName": {"value": "CC BY-SA 4.0"},
                        "Artist": {"value": "Example Photographer"},
                        "LicenseUrl": {"value": "https://creativecommons.org/licenses/by-sa/4.0/"}
                    }
                }]
            });

            let remote =
                commons_remote_image(&page, false, false, false, "Example Artist").unwrap();
            assert_eq!(
                remote.url,
                "https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg"
            );
        }
    }

    #[test]
    fn commons_candidate_rejection_reports_missing_license_metadata() {
        let page = serde_json::json!({
            "title": "File:Example Artist portrait.jpg",
            "imageinfo": [{
                "thumburl": "https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg",
                "url": "https://upload.wikimedia.org/wikipedia/commons/example.jpg",
                "descriptionurl": "https://commons.wikimedia.org/wiki/File:Example_Artist_portrait.jpg",
                "extmetadata": {}
            }]
        });

        assert_eq!(
            commons_remote_image_with_reason(&page, false, false, false, "Example Artist").err(),
            Some("missing_license_metadata")
        );
    }

    #[test]
    fn commons_portrait_matching_requires_music_identity_and_portrait_terms() {
        let page = serde_json::json!({
            "title": "File:Example Artist 2024.jpg",
            "categories": [{"title": "Category:Example Artist"}],
            "imageinfo": [{
                "thumburl": "https://thumb.wikimedia.org/wikipedia/commons/thumb/example.jpg",
                "url": "https://upload.wikimedia.org/wikipedia/commons/example.jpg",
                "descriptionurl": "https://commons.wikimedia.org/wiki/File:Example_Artist_2024.jpg",
                "extmetadata": {
                    "ImageDescription": {"value": "Portrait photograph of Example Artist, an American musician at a recording studio"},
                    "LicenseShortName": {"value": "CC BY-SA 4.0"},
                    "Artist": {"value": "Example Photographer"},
                    "LicenseUrl": {"value": "https://creativecommons.org/licenses/by-sa/4.0/"}
                }
            }]
        });

        assert!(commons_remote_image(&page, true, false, true, "Example Artist").is_some());
        assert!(commons_remote_image(&page, true, true, true, "Example Artist").is_some());

        let mut sparse_photo_metadata = page.clone();
        sparse_photo_metadata["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Example Artist, an American musician".to_owned());
        assert!(
            commons_remote_image(&sparse_photo_metadata, true, false, false, "Example Artist")
                .is_some()
        );
        assert!(
            commons_remote_image(&sparse_photo_metadata, true, true, false, "Example Artist")
                .is_none()
        );
        assert!(
            commons_remote_image(
                &sparse_photo_metadata,
                false,
                false,
                false,
                "Example Artist"
            )
            .is_some()
        );

        let mut metadata_without_artist_name = page.clone();
        metadata_without_artist_name["title"] =
            serde_json::Value::String("File:Studio portrait 2024.jpg".to_owned());
        metadata_without_artist_name["categories"] =
            serde_json::json!([{"title": "Category:Portrait photographs"}]);
        metadata_without_artist_name["imageinfo"][0]["extmetadata"]["ImageDescription"] =
            serde_json::Value::String(
                "Portrait photograph of an American musician at a recording studio".to_owned(),
            );
        assert!(
            commons_remote_image(
                &metadata_without_artist_name,
                false,
                false,
                false,
                "Example Artist"
            )
            .is_some()
        );
        assert!(
            commons_remote_image(
                &metadata_without_artist_name,
                true,
                false,
                false,
                "Example Artist"
            )
            .is_none()
        );

        let mut unrelated_animal = page.clone();
        unrelated_animal["title"] =
            serde_json::Value::String("File:Camel portrait photograph.jpg".to_owned());
        unrelated_animal["categories"] = serde_json::json!([{"title": "Category:Camel"}]);
        unrelated_animal["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Camel photographed in the Sahara desert".to_owned());
        assert!(commons_remote_image(&unrelated_animal, true, true, true, "Camel").is_none());

        let mut fan_art = page.clone();
        fan_art["title"] = serde_json::Value::String("File:Example Artist fanart.jpg".to_owned());
        fan_art["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Fan-made digital painting".to_owned());
        assert!(commons_remote_image(&fan_art, true, false, true, "Example Artist").is_none());

        let mut game_image = page.clone();
        game_image["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Portrait from a video game franchise".to_owned());
        assert!(commons_remote_image(&game_image, true, false, true, "Example Artist").is_none());

        let mut titled_artist_portrait = page.clone();
        titled_artist_portrait["title"] =
            serde_json::Value::String("File:Example Artist official portrait.jpg".to_owned());
        titled_artist_portrait["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Official press image".to_owned());
        assert!(
            commons_remote_image(&titled_artist_portrait, true, true, true, "Example Artist")
                .is_some()
        );

        let mut ambiguous_halo = page.clone();
        ambiguous_halo["title"] =
            serde_json::Value::String("File:Halo portrait photograph.jpg".to_owned());
        ambiguous_halo["categories"] = serde_json::json!([{"title": "Category:Halo"}]);
        ambiguous_halo["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String("Portrait photograph of Halo".to_owned());
        assert!(commons_remote_image(&ambiguous_halo, true, true, true, "Halo").is_none());

        let mut game_composer = page.clone();
        game_composer["title"] =
            serde_json::Value::String("File:Joris de Man portrait.jpg".to_owned());
        game_composer["categories"] = serde_json::json!([{"title": "Category:Joris de Man"}]);
        game_composer["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String(
                "Portrait photograph of Joris de Man, Dutch video game soundtrack composer"
                    .to_owned(),
            );
        assert!(commons_remote_image(&game_composer, true, true, true, "Joris de Man").is_some());

        let mut unrelated_game = page.clone();
        unrelated_game["title"] =
            serde_json::Value::String("File:Halo video game portrait.jpg".to_owned());
        unrelated_game["categories"] = serde_json::json!([{"title": "Category:Halo"}]);
        unrelated_game["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
            serde_json::Value::String(
                "Portrait photograph of Jimi Hendrix, an English musician".to_owned(),
            );
        assert!(commons_remote_image(&unrelated_game, true, true, true, "Halo").is_none());

        for subject in [
            "landscape photograph",
            "airplane photograph",
            "statue portrait",
            "tombstone photograph",
            "compact disc scan",
            "DVD cover",
        ] {
            let mut unrelated = page.clone();
            unrelated["imageinfo"][0]["extmetadata"]["ImageDescription"]["value"] =
                serde_json::Value::String(format!(
                    "Portrait photograph of Example Artist, an American musician; {subject}"
                ));
            assert!(
                commons_remote_image(&unrelated, true, true, true, "Example Artist").is_none(),
                "unexpectedly accepted {subject}"
            );
        }
    }

    #[test]
    fn clearing_artist_artwork_cache_releases_cached_portraits() {
        let mut cache = super::ArtistArtworkCache::default();
        cache.insert(
            "example artist".to_owned(),
            super::CacheEntry {
                portrait: Some(super::ArtistPortrait {
                    width: 1,
                    height: 1,
                    rgba: Arc::from([1_u8, 2, 3, 4]),
                }),
                loaded_at: Instant::now(),
            },
        );
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.bytes > 0);

        cache.clear();

        assert!(cache.entries.is_empty());
        assert!(cache.recency.is_empty());
        assert_eq!(cache.bytes, 0);
    }
}
