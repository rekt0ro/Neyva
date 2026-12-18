use std::borrow::Cow;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use lofty::TextEncoding;
use lofty::config::{ParsingMode, WriteOptions};
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::id3::v2::{
    BinaryFrame, Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame,
    TimestampFormat,
};
use lofty::picture::{Picture, PictureType};
use lofty::tag::{ItemKey, Tag, TagType};

use crate::database::ScannedTrack;

const MAX_LYRICS_BYTES: usize = 2 * 1024 * 1024;
const MAX_ARTWORK_BYTES: usize = 12 * 1024 * 1024;
const MAX_EXTENDED_ATTRIBUTE_BYTES: usize = 1024 * 1024;

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static LYRICS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static TEMPORARY_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

pub(crate) fn read_embedded_ttml(path: &Path) -> Option<String> {
    let tagged_file = lofty::read_from_path(path).ok();
    if tagged_file
        .as_ref()
        .is_some_and(|tagged_file| tagged_file.primary_tag_type() != TagType::Id3v2)
        && let Some(ttml) = read_ttml_sidecar(path)
    {
        return Some(ttml);
    }

    if let Some(tagged_file) = tagged_file
        && let Some(tag) = tagged_file.tag(TagType::Id3v2)
    {
        let id3_tag: Id3v2Tag = tag.clone().into();
        if let Some(ttml) = id3_tag
            .get_user_text("NEYVA_TTML")
            .filter(|ttml| !ttml.trim().is_empty() && ttml.len() <= MAX_LYRICS_BYTES)
        {
            return Some(ttml.to_owned());
        }
    }

    read_ttml_sidecar(path)
}

fn read_ttml_sidecar(path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_str()?;
    let sidecar = path.with_file_name(format!("{file_name}.ttml"));
    let metadata = fs::metadata(&sidecar).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LYRICS_BYTES as u64 {
        return None;
    }
    fs::read_to_string(sidecar)
        .ok()
        .filter(|ttml| !ttml.trim().is_empty())
}

pub(crate) fn read_embedded_lyrics(path: &Path) -> Option<String> {
    let tagged_file = match lofty::read_from_path(path) {
        Ok(tagged_file) => tagged_file,
        Err(error) => {
            tracing::debug!(%error, "Could not read embedded lyrics metadata");
            return None;
        }
    };

    if let Some(tag) = tagged_file.tag(TagType::Id3v2) {
        let id3_tag: Id3v2Tag = tag.clone().into();
        for frame in id3_tag.iter() {
            let Frame::Binary(binary) = frame else {
                continue;
            };
            if frame.id_str() != "SYLT" {
                continue;
            }

            let Ok(synchronized) = SynchronizedTextFrame::parse(
                &binary.data,
                ParsingMode::BestAttempt,
                binary.flags(),
            ) else {
                continue;
            };
            if synchronized.content_type != SyncTextContentType::Lyrics
                || synchronized.timestamp_format != TimestampFormat::MS
            {
                continue;
            }
            if let Some(lyrics) = format_lrc_entries(&synchronized.content) {
                return Some(lyrics);
            }
        }
    }

    let tag = tagged_file.primary_tag()?;
    tag.get_strings(ItemKey::Lyrics)
        .chain(tag.get_strings(ItemKey::UnsyncLyrics))
        .find(|lyrics| !lyrics.trim().is_empty())
        .map(str::to_owned)
}

fn tag_has_lyrics(tagged_file: &TaggedFile, tag: &Tag) -> bool {
    if tag
        .get_strings(ItemKey::Lyrics)
        .chain(tag.get_strings(ItemKey::UnsyncLyrics))
        .any(|lyrics| !lyrics.trim().is_empty())
    {
        return true;
    }

    tagged_file.tag(TagType::Id3v2).is_some_and(|tag| {
        let id3_tag: Id3v2Tag = tag.clone().into();
        id3_tag.iter().any(|frame| frame.id_str() == "SYLT")
    })
}

fn normalized_lyrics_text(lyrics: &str) -> String {
    lyrics
        .lines()
        .map(|line| {
            let mut remaining = line.trim();
            while let Some(after_open) = remaining.strip_prefix('[') {
                let Some((timestamp, after_timestamp)) = after_open.split_once(']') else {
                    break;
                };
                if parse_lrc_timestamp(timestamp).is_none() {
                    break;
                }
                remaining = after_timestamp.trim_start();
            }
            remaining
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn lyrics_text_changed(existing: Option<&str>, incoming: &str) -> bool {
    existing
        .is_none_or(|existing| normalized_lyrics_text(existing) != normalized_lyrics_text(incoming))
}

fn tag_has_synchronized_lyrics(tagged_file: &TaggedFile) -> bool {
    let id3_synchronized = tagged_file.tag(TagType::Id3v2).is_some_and(|tag| {
        let id3_tag: Id3v2Tag = tag.clone().into();
        id3_tag.iter().any(|frame| {
            let Frame::Binary(binary) = frame else {
                return false;
            };
            if frame.id_str() != "SYLT" {
                return false;
            }
            let Ok(synchronized) = SynchronizedTextFrame::parse(
                &binary.data,
                ParsingMode::BestAttempt,
                binary.flags(),
            ) else {
                return false;
            };
            synchronized.content_type == SyncTextContentType::Lyrics
                && synchronized.timestamp_format == TimestampFormat::MS
                && !synchronized.content.is_empty()
        })
    });
    id3_synchronized
        || tagged_file.primary_tag().is_some_and(|tag| {
            tag.get_strings(ItemKey::Lyrics)
                .chain(tag.get_strings(ItemKey::UnsyncLyrics))
                .any(|lyrics| parse_lrc_entries(lyrics).is_ok())
        })
}

pub(crate) fn save_online_lyrics(path: &Path, lyrics: &str, synchronized: bool) -> Result<bool> {
    save_online_lyrics_internal(path, lyrics, synchronized, None)
}

pub(crate) fn save_online_lyrics_with_ttml(path: &Path, lyrics: &str, ttml: &str) -> Result<bool> {
    save_online_lyrics_internal(path, lyrics, true, Some(ttml))
}

fn synchronized_lyrics_need_update(
    tag_type: TagType,
    ttml_available: bool,
    rich_timing_changed: bool,
    lyric_text_changed: bool,
) -> bool {
    if !ttml_available {
        return false;
    }
    if tag_type == TagType::Id3v2 {
        rich_timing_changed || lyric_text_changed
    } else {
        lyric_text_changed
    }
}

fn save_online_lyrics_internal(
    path: &Path,
    lyrics: &str,
    synchronized: bool,
    ttml: Option<&str>,
) -> Result<bool> {
    let started = Instant::now();
    if lyrics.trim().is_empty() || lyrics.len() > MAX_LYRICS_BYTES {
        bail!("The online lyrics have an unsupported size");
    }
    if synchronized {
        let _ = parse_lrc_entries(lyrics)?;
    }
    if let Some(ttml) = ttml
        && (!synchronized || ttml.trim().is_empty() || ttml.len() > MAX_LYRICS_BYTES)
    {
        bail!("The rich synchronized lyrics have an unsupported TTML value");
    }

    let _write_guard = LYRICS_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let existing_ttml = read_embedded_ttml(path);
    let existing_lyrics = read_embedded_lyrics(path);
    let rich_timing_changed = ttml.is_some_and(|new| existing_ttml.as_deref() != Some(new));
    let lyric_text_changed = lyrics_text_changed(existing_lyrics.as_deref(), lyrics);
    let lyrics = lyrics.to_owned();
    let ttml = ttml.map(str::to_owned);
    let mut rich_timing_embedded = false;

    let changed = update_track_metadata(path, |tagged_file| {
        let tag_type = tagged_file.primary_tag_type();
        rich_timing_embedded = tag_type == TagType::Id3v2 && ttml.is_some();
        if !tagged_file.tag_support(tag_type).is_writable() {
            bail!("The audio format does not support writing its primary metadata tag");
        }
        if synchronized
            && tag_has_synchronized_lyrics(tagged_file)
            && !synchronized_lyrics_need_update(
                tag_type,
                ttml.is_some(),
                rich_timing_changed,
                lyric_text_changed,
            )
        {
            return Ok(false);
        }

        let existing = tagged_file
            .primary_tag()
            .cloned()
            .unwrap_or_else(|| Tag::new(tag_type));
        if !synchronized && tag_has_lyrics(tagged_file, &existing) {
            return Ok(false);
        }

        if tag_type == TagType::Id3v2 && synchronized {
            let entries = parse_lrc_entries(&lyrics)?;
            let mut id3_tag: Id3v2Tag = existing.into();
            let unsynchronized_frame_id = FrameId::Valid(Cow::Borrowed("USLT"));
            let synchronized_frame_id = FrameId::Valid(Cow::Borrowed("SYLT"));
            let _ = id3_tag.remove(&unsynchronized_frame_id);
            let _ = id3_tag.remove(&synchronized_frame_id);
            let synchronized = SynchronizedTextFrame::new(
                TextEncoding::UTF8,
                *b"eng",
                TimestampFormat::MS,
                SyncTextContentType::Lyrics,
                None,
                entries,
            );
            let data = synchronized.as_bytes(WriteOptions::default())?;
            let frame_id = FrameId::Valid(Cow::Borrowed("SYLT"));
            let _ = id3_tag.insert(Frame::Binary(BinaryFrame::new(frame_id, data)));
            if let Some(ttml) = ttml.as_ref() {
                let _ = id3_tag.insert_user_text("NEYVA_TTML".to_owned(), ttml.clone());
            }
            let _ = tagged_file.insert_tag(Tag::from(id3_tag));
            return Ok(true);
        }

        let mut tag = existing;
        if synchronized {
            tag.remove_key(ItemKey::Lyrics);
            tag.remove_key(ItemKey::UnsyncLyrics);
        }
        let key = if tag_type == TagType::Id3v2 {
            ItemKey::UnsyncLyrics
        } else {
            ItemKey::Lyrics
        };
        if !tag.insert_text(key, lyrics.clone()) {
            bail!("The audio format does not provide a writable lyrics field");
        }
        let _ = tagged_file.insert_tag(tag);
        Ok(true)
    })?;

    tracing::debug!(
        operation = "online_lyrics",
        synchronized,
        rich_timing_embedded,
        changed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Audio metadata write completed"
    );
    Ok(changed)
}

fn insert_missing_text(tag: &mut Tag, key: ItemKey, value: Option<&str>) -> bool {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    if tag
        .get_strings(key)
        .any(|existing| !existing.trim().is_empty())
    {
        return false;
    }
    tag.insert_text(key, value.to_owned())
}

pub(crate) fn save_identified_tags(path: &Path, track: &ScannedTrack) -> Result<bool> {
    let started = Instant::now();
    let changed = update_track_metadata(path, |tagged_file| {
        let tag = ensure_primary_tag(tagged_file)?;
        let mut changed = false;
        let filename_title = path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(str::trim);
        let identified_title = (!track.title.trim().is_empty()
            && !filename_title
                .is_some_and(|filename| filename.eq_ignore_ascii_case(track.title.trim())))
        .then_some(track.title.as_str());
        changed |= insert_missing_text(tag, ItemKey::TrackTitle, identified_title);

        let has_album_artist = tag
            .get_strings(ItemKey::AlbumArtist)
            .any(|value| !value.trim().is_empty());
        if !has_album_artist {
            changed |= insert_missing_text(tag, ItemKey::TrackArtist, track.artist.as_deref());
        }
        changed |= insert_missing_text(tag, ItemKey::AlbumArtist, track.album_artist.as_deref());
        changed |= insert_missing_text(tag, ItemKey::AlbumTitle, track.album.as_deref());

        if let Some(year) = track.release_year {
            let has_year = [ItemKey::ReleaseDate, ItemKey::RecordingDate, ItemKey::Year]
                .into_iter()
                .any(|key| tag.get_strings(key).any(|value| !value.trim().is_empty()));
            if !has_year {
                changed |= tag.insert_text(ItemKey::Year, year.to_string());
            }
        }

        Ok(changed)
    })?;
    tracing::debug!(
        operation = "identified_tags",
        changed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Audio metadata write completed"
    );
    Ok(changed)
}

pub(crate) fn save_online_artwork(path: &Path, image: &[u8]) -> Result<bool> {
    let started = Instant::now();
    if image.is_empty() || image.len() > MAX_ARTWORK_BYTES {
        bail!("The online artwork image has an unsupported size");
    }

    let mut cursor = Cursor::new(image);
    let mut picture = Picture::from_reader(&mut cursor)
        .context("Could not decode online artwork for audio metadata")?;
    picture.set_pic_type(PictureType::CoverFront);

    let changed = update_track_metadata(path, move |tagged_file| {
        let tag = ensure_primary_tag(tagged_file)?;
        if tag.get_picture_type(PictureType::CoverFront).is_some() {
            return Ok(false);
        }

        tag.push_picture(picture);
        Ok(true)
    })?;
    tracing::debug!(
        operation = "online_artwork",
        changed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Audio metadata write completed"
    );
    Ok(changed)
}

fn ensure_primary_tag(tagged_file: &mut TaggedFile) -> Result<&mut Tag> {
    let tag_type = tagged_file.primary_tag_type();
    if !tagged_file.tag_support(tag_type).is_writable() {
        bail!("The audio format does not support writing its primary metadata tag");
    }

    if tagged_file.primary_tag().is_none() {
        let _ = tagged_file.insert_tag(Tag::new(tag_type));
    }

    tagged_file
        .primary_tag_mut()
        .context("Could not access the audio file's primary metadata tag")
}

fn update_track_metadata(
    path: &Path,
    update: impl FnOnce(&mut TaggedFile) -> Result<bool>,
) -> Result<bool> {
    let _write_guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target = path
        .canonicalize()
        .with_context(|| format!("Could not resolve audio file {}", path.display()))?;
    let source = File::open(&target)
        .with_context(|| format!("Could not read audio file {}", target.display()))?;
    let original_metadata = source
        .metadata()
        .with_context(|| format!("Could not inspect audio file {}", target.display()))?;
    if !original_metadata.is_file() {
        bail!("The metadata target is not a regular file");
    }
    if original_metadata.nlink() > 1 {
        bail!(
            "Cannot safely update metadata for {} because it has multiple hard links",
            target.display()
        );
    }

    let (temporary_path, mut temporary_file) = create_temporary_file(&target)?;
    let prepare_result = (|| -> Result<()> {
        let mut source_reader = &source;
        let copied = io::copy(&mut source_reader, &mut temporary_file)
            .with_context(|| format!("Could not copy audio file {}", target.display()))?;
        if copied != original_metadata.len() {
            bail!("The audio file changed while its metadata copy was being created");
        }
        temporary_file
            .sync_all()
            .context("Could not flush the temporary audio file")?;
        Ok(())
    })();
    drop(temporary_file);

    if let Err(error) = prepare_result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }

    let result = (|| -> Result<bool> {
        let mut tagged_file = lofty::read_from_path(&temporary_path)
            .with_context(|| format!("Could not read metadata from {}", target.display()))?;
        if !update(&mut tagged_file)? {
            return Ok(false);
        }

        tagged_file
            .save_to_path(&temporary_path, WriteOptions::default())
            .with_context(|| format!("Could not update metadata in {}", target.display()))?;
        let temporary_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&temporary_path)
            .with_context(|| {
                format!(
                    "Could not reopen temporary audio file {}",
                    temporary_path.display()
                )
            })?;
        preserve_file_metadata(&source, &temporary_file, &original_metadata)?;
        temporary_file
            .sync_all()
            .context("Could not flush updated audio metadata")?;

        let current_metadata = fs::metadata(&target)
            .with_context(|| format!("Could not recheck audio file {}", target.display()))?;
        if current_metadata.dev() != original_metadata.dev()
            || current_metadata.ino() != original_metadata.ino()
            || current_metadata.nlink() != original_metadata.nlink()
            || current_metadata.uid() != original_metadata.uid()
            || current_metadata.gid() != original_metadata.gid()
            || current_metadata.mode() != original_metadata.mode()
            || current_metadata.len() != original_metadata.len()
            || current_metadata.modified().ok() != original_metadata.modified().ok()
            || current_metadata.ctime() != original_metadata.ctime()
            || current_metadata.ctime_nsec() != original_metadata.ctime_nsec()
        {
            bail!("The audio file changed while its metadata was being updated");
        }

        fs::rename(&temporary_path, &target)
            .with_context(|| format!("Could not atomically replace {}", target.display()))?;
        Ok(true)
    })();

    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

fn preserve_file_metadata(
    source: &File,
    destination: &File,
    source_metadata: &fs::Metadata,
) -> Result<()> {
    let destination_metadata = destination
        .metadata()
        .context("Could not inspect the temporary audio file")?;
    if (destination_metadata.uid() != source_metadata.uid()
        || destination_metadata.gid() != source_metadata.gid())
        && unsafe {
            libc::fchown(
                destination.as_raw_fd(),
                source_metadata.uid(),
                source_metadata.gid(),
            )
        } != 0
    {
        return Err(io::Error::last_os_error()).context("Could not preserve audio file ownership");
    }

    copy_extended_attributes(source, destination)
        .context("Could not preserve audio file extended attributes")?;

    if unsafe {
        libc::fchmod(
            destination.as_raw_fd(),
            (source_metadata.mode() & 0o7777) as libc::mode_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error())
            .context("Could not preserve audio file permissions");
    }

    Ok(())
}

fn copy_extended_attributes(source: &File, destination: &File) -> Result<()> {
    let source_attributes = read_extended_attributes(source)?;
    let destination_attributes = read_extended_attributes(destination)?;

    for (name, _) in &destination_attributes {
        if source_attributes
            .iter()
            .any(|(source_name, _)| source_name.as_bytes() == name.as_bytes())
        {
            continue;
        }
        if unsafe { libc::fremovexattr(destination.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "Could not remove inherited extended attribute {}",
                    name.to_string_lossy()
                )
            });
        }
    }

    for (name, value) in &source_attributes {
        if destination_attributes
            .iter()
            .any(|(destination_name, destination_value)| {
                destination_name.as_bytes() == name.as_bytes() && destination_value == value
            })
        {
            continue;
        }
        if unsafe {
            libc::fsetxattr(
                destination.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "Could not copy extended attribute {}",
                    name.to_string_lossy()
                )
            });
        }
    }

    Ok(())
}

fn read_extended_attributes(file: &File) -> Result<Vec<(CString, Vec<u8>)>> {
    let descriptor = file.as_raw_fd();
    let list_size = unsafe { libc::flistxattr(descriptor, std::ptr::null_mut(), 0) };
    if list_size < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(Vec::new());
        }
        return Err(error).context("Could not list audio file extended attributes");
    }

    let list_size = usize::try_from(list_size)
        .context("Audio file extended attribute list has an invalid size")?;
    if list_size > MAX_EXTENDED_ATTRIBUTE_BYTES {
        bail!("Audio file extended attribute list exceeds the safety limit");
    }
    if list_size == 0 {
        return Ok(Vec::new());
    }

    let mut names = vec![0_u8; list_size];
    let actual_list_size =
        unsafe { libc::flistxattr(descriptor, names.as_mut_ptr().cast(), names.len()) };
    if actual_list_size < 0 {
        return Err(io::Error::last_os_error())
            .context("Could not read audio file extended attribute names");
    }
    let actual_list_size = usize::try_from(actual_list_size)
        .context("Audio file extended attribute list has an invalid length")?;
    if actual_list_size > names.len() {
        bail!("Audio file extended attribute list changed while being read");
    }
    names.truncate(actual_list_size);

    let mut attributes = Vec::new();
    let mut total_value_bytes = 0_usize;
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name =
            CString::new(name).context("Audio file contains an invalid extended attribute name")?;
        let value_size =
            unsafe { libc::fgetxattr(descriptor, name.as_ptr(), std::ptr::null_mut(), 0) };
        if value_size < 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!(
                    "Could not inspect extended attribute {}",
                    name.to_string_lossy()
                )
            });
        }
        let value_size = usize::try_from(value_size)
            .context("Audio file extended attribute has an invalid size")?;
        total_value_bytes = total_value_bytes
            .checked_add(value_size)
            .context("Audio file extended attributes are too large")?;
        if total_value_bytes > MAX_EXTENDED_ATTRIBUTE_BYTES {
            bail!("Audio file extended attributes exceed the safety limit");
        }

        let mut value = vec![0_u8; value_size];
        if value_size > 0 {
            let actual_value_size = unsafe {
                libc::fgetxattr(
                    descriptor,
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if actual_value_size < 0 {
                return Err(io::Error::last_os_error()).with_context(|| {
                    format!(
                        "Could not read extended attribute {}",
                        name.to_string_lossy()
                    )
                });
            }
            let actual_value_size = usize::try_from(actual_value_size)
                .context("Audio file extended attribute has an invalid length")?;
            if actual_value_size > value.len() {
                bail!("Audio file extended attribute changed while being read");
            }
            value.truncate(actual_value_size);
        }
        attributes.push((name, value));
    }

    Ok(attributes)
}

fn create_temporary_file(target: &Path) -> Result<(PathBuf, File)> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("track");
    let extension = target
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();

    for _ in 0..32 {
        let sequence = TEMPORARY_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            ".{stem}.neyva-{}-{sequence}.tmp{extension}",
            std::process::id()
        );
        let temporary_path = parent.join(name);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => return Ok((temporary_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Could not create temporary file beside {}",
                        target.display()
                    )
                });
            }
        }
    }

    bail!("Could not allocate a unique temporary audio file")
}

fn parse_lrc_entries(contents: &str) -> Result<Vec<(u32, String)>> {
    if contents.len() > MAX_LYRICS_BYTES {
        bail!("Synchronized lyrics exceed the metadata size limit");
    }

    let mut entries = Vec::new();
    for source_line in contents.lines() {
        let mut remaining = source_line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = remaining.strip_prefix('[') {
            let Some((timestamp, after_timestamp)) = after_open.split_once(']') else {
                break;
            };
            let Some(milliseconds) = parse_lrc_timestamp(timestamp) else {
                break;
            };
            timestamps.push(milliseconds);
            remaining = after_timestamp;
        }

        let text = remaining.trim();
        if text.is_empty() {
            continue;
        }
        for timestamp in timestamps {
            entries.push((timestamp, text.to_owned()));
        }
    }

    entries.sort_by_key(|(timestamp, _)| *timestamp);
    if entries.is_empty() {
        bail!("The lyrics do not contain valid synchronized timestamps");
    }
    Ok(entries)
}

fn parse_lrc_timestamp(value: &str) -> Option<u32> {
    let (minutes, seconds) = value.split_once(':')?;
    let minutes = minutes.parse::<u32>().ok()?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let seconds = seconds.parse::<u32>().ok()?;
    if seconds >= 60 {
        return None;
    }

    let milliseconds = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u32>().ok()?.saturating_mul(100),
        2 => fraction.parse::<u32>().ok()?.saturating_mul(10),
        _ => fraction.get(..3)?.parse::<u32>().ok()?,
    };
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(milliseconds)
}

pub(crate) fn format_lrc_entries(entries: &[(u32, String)]) -> Option<String> {
    use std::fmt::Write as _;

    let mut lyrics = String::new();
    for (milliseconds, text) in entries {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let centiseconds = milliseconds / 10;
        let minutes = centiseconds / 6_000;
        let seconds = (centiseconds / 100) % 60;
        let fraction = centiseconds % 100;
        writeln!(
            &mut lyrics,
            "[{minutes:02}:{seconds:02}.{fraction:02}]{text}"
        )
        .ok()?;
    }

    (!lyrics.is_empty()).then_some(lyrics)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    use super::{
        format_lrc_entries, lyrics_text_changed, parse_lrc_entries, preserve_file_metadata,
        read_ttml_sidecar, synchronized_lyrics_need_update, update_track_metadata,
    };
    use lofty::id3::v2::Id3v2Tag;
    use lofty::tag::TagType;
    use tempfile::tempdir;

    #[cfg(target_os = "linux")]
    #[test]
    fn preserves_file_permissions_and_extended_attributes() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir()?;
        let source_path = directory.path().join("source.flac");
        let destination_path = directory.path().join("destination.flac");
        fs::write(&source_path, b"source audio data")?;
        fs::write(&destination_path, b"temporary audio data")?;
        fs::set_permissions(&source_path, fs::Permissions::from_mode(0o640))?;

        let source = File::open(&source_path)?;
        let destination = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&destination_path)?;
        let preserved_name = std::ffi::CString::new("user.neyva-preserved")?;
        let inherited_name = std::ffi::CString::new("user.neyva-inherited")?;
        let preserved_value = b"keep this attribute";
        let inherited_value = b"remove this attribute";

        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    source.as_raw_fd(),
                    preserved_name.as_ptr(),
                    preserved_value.as_ptr().cast(),
                    preserved_value.len(),
                    0,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    destination.as_raw_fd(),
                    inherited_name.as_ptr(),
                    inherited_value.as_ptr().cast(),
                    inherited_value.len(),
                    0,
                )
            },
            0
        );

        let source_metadata = source.metadata()?;
        preserve_file_metadata(&source, &destination, &source_metadata)?;

        let destination_metadata = destination.metadata()?;
        assert_eq!(destination_metadata.permissions().mode() & 0o777, 0o640);
        assert_eq!(destination_metadata.uid(), source_metadata.uid());
        assert_eq!(destination_metadata.gid(), source_metadata.gid());

        let mut preserved_output = [0_u8; 64];
        let preserved_size = unsafe {
            libc::fgetxattr(
                destination.as_raw_fd(),
                preserved_name.as_ptr(),
                preserved_output.as_mut_ptr().cast(),
                preserved_output.len(),
            )
        };
        assert_eq!(preserved_size, preserved_value.len() as isize);
        assert_eq!(
            &preserved_output[..preserved_size as usize],
            preserved_value
        );

        let inherited_size = unsafe {
            libc::fgetxattr(
                destination.as_raw_fd(),
                inherited_name.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(inherited_size, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODATA)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_replace_a_file_with_multiple_hard_links() -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let directory = tempdir()?;
        let original = directory.path().join("track.flac");
        let linked = directory.path().join("track-copy.flac");
        let original_contents = b"shared audio content";
        fs::write(&original, original_contents)?;
        fs::hard_link(&original, &linked)?;
        let original_metadata = fs::metadata(&original)?;

        let result = update_track_metadata(&original, |_| Ok(true));

        assert!(result.is_err());
        assert!(format!("{:#}", result.unwrap_err()).contains("multiple hard links"));
        assert_eq!(fs::read(&original)?, original_contents);
        assert_eq!(fs::read(&linked)?, original_contents);
        assert_eq!(fs::metadata(&original)?.ino(), original_metadata.ino());
        assert_eq!(fs::metadata(&linked)?.ino(), original_metadata.ino());
        Ok(())
    }

    #[test]
    fn parses_and_formats_synchronized_lyrics() -> anyhow::Result<()> {
        let entries =
            parse_lrc_entries("[00:01.2][00:02.34]First line\n[01:02.345]Second line\nPlain text")?;
        assert_eq!(
            entries,
            vec![
                (1_200, "First line".to_owned()),
                (2_340, "First line".to_owned()),
                (62_345, "Second line".to_owned()),
            ]
        );
        assert_eq!(
            format_lrc_entries(&entries).as_deref(),
            Some("[00:01.20]First line\n[00:02.34]First line\n[01:02.34]Second line\n")
        );
        Ok(())
    }

    #[test]
    fn rejects_plain_text_as_synchronized_lyrics() {
        assert!(parse_lrc_entries("A plain line\nAnother plain line").is_err());
    }

    #[test]
    fn compares_saved_synchronized_lyrics_without_blank_lines_or_whitespace_noise() {
        assert!(!lyrics_text_changed(
            Some("[00:01.00]First line\n\n[00:02.00]Second line\n"),
            "[00:01.00]First line\n[00:02.00]Second line"
        ));
        assert!(lyrics_text_changed(
            Some("[00:01.00]Old line"),
            "[00:01.00]Updated line"
        ));
        assert!(lyrics_text_changed(None, "[00:01.00]First line"));
    }

    #[test]
    fn compares_lyrics_content_without_lrc_timestamp_precision_noise() {
        assert!(!lyrics_text_changed(
            Some("[00:01.00]First line"),
            "[00:01.20]First line"
        ));
        assert!(lyrics_text_changed(
            Some("[00:01.00]Don't stop"),
            "[00:01.00]dont stop"
        ));
    }

    #[test]
    fn reads_legacy_rich_ttml_sidecars() -> anyhow::Result<()> {
        let directory = tempdir()?;
        let audio_path = directory.path().join("song.flac");
        let sidecar_path = directory.path().join("song.flac.ttml");
        let ttml = r#"<tt><body><div>
            <p begin="00:00:01.000" end="00:00:02.000">Line</p>
        </div></body></tt>"#;
        fs::write(&audio_path, b"audio placeholder")?;
        fs::write(&sidecar_path, ttml)?;
        assert_eq!(read_ttml_sidecar(&audio_path).as_deref(), Some(ttml));
        Ok(())
    }

    #[test]
    fn rich_timing_updates_id3_metadata_but_not_non_id3_files() {
        assert!(synchronized_lyrics_need_update(
            TagType::Id3v2,
            true,
            true,
            false
        ));
        assert!(!synchronized_lyrics_need_update(
            TagType::VorbisComments,
            true,
            true,
            false
        ));
        assert!(synchronized_lyrics_need_update(
            TagType::VorbisComments,
            true,
            false,
            true
        ));
        assert!(!synchronized_lyrics_need_update(
            TagType::VorbisComments,
            false,
            true,
            true
        ));
    }

    #[test]
    fn id3_ttml_user_text_replaces_the_existing_description() {
        let mut tag = Id3v2Tag::new();
        let _ = tag.insert_user_text("NEYVA_TTML".to_owned(), "<tt>Old</tt>".to_owned());
        let _ = tag.insert_user_text("NEYVA_TTML".to_owned(), "<tt>New</tt>".to_owned());
        assert_eq!(tag.get_user_text("NEYVA_TTML"), Some("<tt>New</tt>"));
    }
}
