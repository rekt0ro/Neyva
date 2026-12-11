pub(crate) mod artist_artwork;
pub(crate) mod artist_identity;
pub(crate) mod artwork;
pub(crate) mod identification;
pub(crate) mod lyrics;
pub(crate) mod metadata;
pub(crate) mod metadata_write;
pub(crate) mod remote_cache;
pub(crate) mod scanner;
pub(crate) mod tagged_metadata;
mod watcher;
pub(crate) mod worker;

pub(crate) use watcher::LibraryMonitor;
