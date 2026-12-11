use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use lofty::prelude::*;

const MAX_EMBEDDED_ARTWORK_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHE_PICTURE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Default)]
pub(crate) struct TaggedMetadata {
    pub(crate) read_succeeded: bool,
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) picture: Option<EmbeddedPicture>,
}

#[derive(Clone)]
pub(crate) struct EmbeddedPicture {
    pub(crate) data: Arc<[u8]>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    path: PathBuf,
    file_size: u64,
    modified: Option<SystemTime>,
}

struct CacheEntry {
    value: Arc<OnceLock<Arc<TaggedMetadata>>>,
    picture_bytes: usize,
}

#[derive(Default)]
struct MetadataCache {
    entries: HashMap<CacheKey, CacheEntry>,
    order: VecDeque<CacheKey>,
    picture_bytes: usize,
}

impl MetadataCache {
    fn touch(&mut self, key: &CacheKey) {
        self.order.retain(|entry| entry != key);
        self.order.push_back(key.clone());
    }

    fn trim(&mut self) {
        while self.entries.len() > MAX_CACHE_ENTRIES || self.picture_bytes > MAX_CACHE_PICTURE_BYTES
        {
            let Some(index) = self.order.iter().position(|key| {
                self.entries
                    .get(key)
                    .is_some_and(|entry| Arc::strong_count(&entry.value) == 1)
            }) else {
                break;
            };
            let Some(key) = self.order.remove(index) else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.picture_bytes = self.picture_bytes.saturating_sub(entry.picture_bytes);
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.picture_bytes = 0;
    }
}

fn metadata_cache() -> &'static Mutex<MetadataCache> {
    static CACHE: OnceLock<Mutex<MetadataCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(MetadataCache::default()))
}

pub(crate) fn clear_cache() {
    metadata_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

pub(crate) fn read(path: &Path) -> Arc<TaggedMetadata> {
    let Ok(file_metadata) = fs::metadata(path) else {
        return Arc::new(read_uncached(path));
    };
    let key = CacheKey {
        path: path.to_path_buf(),
        file_size: file_metadata.len(),
        modified: file_metadata.modified().ok(),
    };
    cached_with_loader(key, || read_uncached(path))
}

fn cached_with_loader<F>(key: CacheKey, loader: F) -> Arc<TaggedMetadata>
where
    F: FnOnce() -> TaggedMetadata,
{
    let value = {
        let mut cache = metadata_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.entries.get(&key) {
            let value = Arc::clone(&entry.value);
            cache.touch(&key);
            value
        } else {
            let value = Arc::new(OnceLock::new());
            cache.entries.insert(
                key.clone(),
                CacheEntry {
                    value: Arc::clone(&value),
                    picture_bytes: 0,
                },
            );
            cache.touch(&key);
            cache.trim();
            value
        }
    };

    let metadata = Arc::clone(value.get_or_init(|| Arc::new(loader())));
    let picture_bytes = metadata
        .picture
        .as_ref()
        .map_or(0, |picture| picture.data.len());

    let mut cache = metadata_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut previous_picture_bytes = None;
    if let Some(entry) = cache.entries.get_mut(&key)
        && Arc::ptr_eq(&entry.value, &value)
    {
        previous_picture_bytes = Some(entry.picture_bytes);
        entry.picture_bytes = picture_bytes;
    }
    if let Some(previous_picture_bytes) = previous_picture_bytes {
        cache.picture_bytes = cache
            .picture_bytes
            .saturating_sub(previous_picture_bytes)
            .saturating_add(picture_bytes);
    }
    drop(value);
    cache.trim();

    metadata
}

fn read_uncached(path: &Path) -> TaggedMetadata {
    let Ok(tagged_file) = lofty::read_from_path(path) else {
        return TaggedMetadata::default();
    };
    let mut metadata = TaggedMetadata {
        read_succeeded: true,
        ..Default::default()
    };
    let Some(tag) = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
    else {
        return metadata;
    };

    metadata.title = tag
        .title()
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());
    metadata.artist = tag
        .artist()
        .map(|artist| artist.trim().to_owned())
        .filter(|artist| !artist.is_empty());

    let picture = tag
        .pictures()
        .iter()
        .find(|picture| picture.pic_type() == lofty::picture::PictureType::CoverFront)
        .or_else(|| tag.pictures().first());
    if let Some(picture) = picture
        && !picture.data().is_empty()
        && picture.data().len() <= MAX_EMBEDDED_ARTWORK_BYTES
    {
        metadata.picture = Some(EmbeddedPicture {
            data: Arc::from(picture.data()),
        });
    }

    metadata
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, SystemTime};

    use super::{CacheKey, MAX_CACHE_ENTRIES, TaggedMetadata, cached_with_loader};

    #[test]
    fn shares_a_single_parse_between_concurrent_readers() {
        let parse_count = std::sync::Arc::new(AtomicUsize::new(0));
        let key = CacheKey {
            path: std::env::temp_dir().join(format!(
                "neyva-tagged-metadata-cache-test-{}",
                std::process::id()
            )),
            file_size: 1,
            modified: Some(SystemTime::now()),
        };
        let workers = (0..8)
            .map(|_| {
                let key = key.clone();
                let parse_count = std::sync::Arc::clone(&parse_count);
                thread::spawn(move || {
                    cached_with_loader(key, || {
                        parse_count.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        TaggedMetadata {
                            read_succeeded: true,
                            ..Default::default()
                        }
                    })
                })
            })
            .collect::<Vec<_>>();

        for worker in workers {
            assert!(
                worker
                    .join()
                    .expect("metadata reader should finish")
                    .read_succeeded
            );
        }
        assert_eq!(parse_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn keeps_in_flight_entries_when_trimming_the_cache() {
        use std::sync::OnceLock;

        use super::{CacheEntry, MetadataCache};

        let mut cache = MetadataCache::default();
        for index in 0..64 {
            let key = CacheKey {
                path: PathBuf::from(format!("ready-{index}")),
                file_size: 1,
                modified: Some(SystemTime::UNIX_EPOCH),
            };
            let value = std::sync::Arc::new(OnceLock::new());
            assert!(
                value
                    .set(std::sync::Arc::new(TaggedMetadata::default()))
                    .is_ok()
            );
            cache.entries.insert(
                key.clone(),
                CacheEntry {
                    value: std::sync::Arc::clone(&value),
                    picture_bytes: 0,
                },
            );
            cache.order.push_back(key);
        }

        let in_flight_key = CacheKey {
            path: PathBuf::from("in-flight"),
            file_size: 1,
            modified: Some(SystemTime::UNIX_EPOCH),
        };
        let in_flight_value = std::sync::Arc::new(OnceLock::new());
        cache.entries.insert(
            in_flight_key.clone(),
            CacheEntry {
                value: std::sync::Arc::clone(&in_flight_value),
                picture_bytes: 0,
            },
        );
        cache.order.push_back(in_flight_key.clone());

        cache.trim();

        assert!(cache.entries.contains_key(&in_flight_key));
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
    }

    #[test]
    fn rereads_metadata_after_the_file_revision_changes() {
        let parse_count = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "neyva-tagged-metadata-revision-test-{}",
            std::process::id()
        ));
        let first_key = CacheKey {
            path: path.clone(),
            file_size: 1,
            modified: Some(SystemTime::UNIX_EPOCH),
        };
        let second_key = CacheKey {
            path,
            file_size: 2,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
        };

        cached_with_loader(first_key, || {
            parse_count.fetch_add(1, Ordering::SeqCst);
            TaggedMetadata {
                read_succeeded: true,
                ..Default::default()
            }
        });
        cached_with_loader(second_key, || {
            parse_count.fetch_add(1, Ordering::SeqCst);
            TaggedMetadata {
                read_succeeded: true,
                ..Default::default()
            }
        });

        assert_eq!(parse_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn clearing_tagged_metadata_cache_resets_entries_and_picture_bytes() {
        use std::sync::OnceLock;

        let mut cache = super::MetadataCache::default();
        let key = CacheKey {
            path: PathBuf::from("embedded-cover.flac"),
            file_size: 128,
            modified: Some(SystemTime::UNIX_EPOCH),
        };
        let value = std::sync::Arc::new(OnceLock::new());
        assert!(
            value
                .set(std::sync::Arc::new(TaggedMetadata {
                    picture: Some(super::EmbeddedPicture {
                        data: std::sync::Arc::from([1_u8; 8]),
                    }),
                    ..Default::default()
                }))
                .is_ok()
        );
        cache.entries.insert(
            key.clone(),
            super::CacheEntry {
                value,
                picture_bytes: 8,
            },
        );
        cache.order.push_back(key);
        cache.picture_bytes = 8;

        cache.clear();

        assert!(cache.entries.is_empty());
        assert!(cache.order.is_empty());
        assert_eq!(cache.picture_bytes, 0);
    }
}
