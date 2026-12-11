use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TrySendError},
};
use std::thread::{self, JoinHandle};

use anyhow::{Result, anyhow};

use crate::library::scanner::{self, ScanSummary};

enum MonitorCommand {
    UpdateRoots(PathBufList, SyncSender<std::result::Result<usize, String>>),
    Refresh(SyncSender<std::result::Result<ScanSummary, String>>),
    RefreshStandaloneFiles,
    ClearLibrary(SyncSender<std::result::Result<usize, String>>),
}

type PathBufList = Vec<PathBuf>;

pub struct LibraryMonitor {
    stop: Arc<AtomicBool>,
    commands: SyncSender<MonitorCommand>,
    worker: Option<JoinHandle<()>>,
}

impl LibraryMonitor {
    pub fn start(database_file: PathBuf, roots: Vec<PathBuf>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (commands, receiver) = mpsc::sync_channel(8);
        let worker = thread::Builder::new()
            .name("neyva-library".to_owned())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                linux::run(database_file, roots, worker_stop, receiver);
                #[cfg(not(target_os = "linux"))]
                fallback::run(database_file, roots, worker_stop, receiver);
            })?;

        Ok(Self {
            stop,
            commands,
            worker: Some(worker),
        })
    }

    pub(crate) fn update_roots(
        &self,
        roots: Vec<PathBuf>,
    ) -> Result<Receiver<std::result::Result<usize, String>>> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.commands
            .try_send(MonitorCommand::UpdateRoots(roots, reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("Library monitor is busy; retry shortly"),
                TrySendError::Disconnected(_) => anyhow!("Library monitor has stopped"),
            })?;
        Ok(receiver)
    }

    pub(crate) fn refresh(&self) -> Result<Receiver<std::result::Result<ScanSummary, String>>> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.commands
            .try_send(MonitorCommand::Refresh(reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("Library monitor is busy; retry shortly"),
                TrySendError::Disconnected(_) => anyhow!("Library monitor has stopped"),
            })?;
        Ok(receiver)
    }

    pub(crate) fn refresh_standalone_files(&self) -> Result<()> {
        self.commands
            .try_send(MonitorCommand::RefreshStandaloneFiles)
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("Library monitor is busy; retry shortly"),
                TrySendError::Disconnected(_) => anyhow!("Library monitor has stopped"),
            })?;
        Ok(())
    }

    pub(crate) fn clear_library(&self) -> Result<Receiver<std::result::Result<usize, String>>> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.commands
            .try_send(MonitorCommand::ClearLibrary(reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("Library monitor is busy; retry shortly"),
                TrySendError::Disconnected(_) => anyhow!("Library monitor has stopped"),
            })?;
        Ok(receiver)
    }
}

impl Drop for LibraryMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.worker.take());
    }
}

fn refresh_roots(database: &mut crate::database::Database, roots: &[PathBuf]) -> ScanSummary {
    let mut total = ScanSummary::default();
    for root in roots {
        match scanner::refresh_root(database, root) {
            Ok(summary) => {
                total.discovered += summary.discovered;
                total.indexed += summary.indexed;
                total.failed += summary.failed;
                total.unchanged += summary.unchanged;
                total.removed += summary.removed;
            }
            Err(error) => {
                total.failed += 1;
                tracing::warn!(root = %root.display(), %error, "Could not refresh a music folder");
            }
        }
    }
    total
}

fn register_existing_standalone_files(
    database: &mut crate::database::Database,
    roots: &[PathBuf],
) -> Result<usize> {
    let mut registered = 0;
    for path in database.tracks_without_standalone_monitoring()? {
        if roots.iter().any(|root| path.starts_with(root)) {
            continue;
        }
        let file_metadata = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        let Some(parent) = path.parent() else {
            continue;
        };
        let parent_metadata = match fs::metadata(parent) {
            Ok(metadata) if metadata.dev() == file_metadata.dev() => metadata,
            _ => continue,
        };
        database.add_standalone_library_file(&path, parent_metadata.dev())?;
        registered += 1;
    }
    Ok(registered)
}

fn reconcile_standalone_files(
    database: &mut crate::database::Database,
    roots: &[PathBuf],
) -> Result<HashMap<PathBuf, u64>> {
    let mut monitored = HashMap::new();
    for (path, expected_device_id) in database.standalone_library_files()? {
        if roots.iter().any(|root| path.starts_with(root)) {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };

        match fs::metadata(parent) {
            Ok(parent_metadata) if parent_metadata.dev() == expected_device_id => {
                match fs::metadata(&path) {
                    Ok(metadata) if metadata.is_file() && metadata.dev() == expected_device_id => {
                        monitored.insert(path, expected_device_id);
                    }
                    Ok(_) => {
                        if let Err(error) =
                            crate::library::scanner::remove_path(database, &path, false)
                        {
                            tracing::warn!(
                                path = %path.display(),
                                %error,
                                "Could not remove a replaced standalone Library track"
                            );
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if let Err(remove_error) =
                            crate::library::scanner::remove_path(database, &path, false)
                        {
                            tracing::warn!(
                                path = %path.display(),
                                error = %remove_error,
                                "Could not remove a deleted standalone Library track"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            path = %path.display(),
                            %error,
                            "Standalone Library track is temporarily inaccessible"
                        );
                        monitored.insert(path, expected_device_id);
                    }
                }
            }
            Ok(_) => {
                monitored.insert(path, expected_device_id);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut ancestor = parent.parent();
                let same_filesystem = loop {
                    let Some(candidate) = ancestor else {
                        break false;
                    };
                    match fs::metadata(candidate) {
                        Ok(metadata) => break metadata.dev() == expected_device_id,
                        Err(candidate_error)
                            if candidate_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            ancestor = candidate.parent();
                        }
                        Err(_) => break false,
                    }
                };
                if same_filesystem {
                    if let Err(remove_error) =
                        crate::library::scanner::remove_path(database, &path, false)
                    {
                        tracing::warn!(
                            path = %path.display(),
                            error = %remove_error,
                            "Could not remove a standalone Library track from a deleted directory"
                        );
                    }
                } else {
                    monitored.insert(path, expected_device_id);
                }
            }
            Err(_) => {
                monitored.insert(path, expected_device_id);
            }
        }
    }
    Ok(monitored)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    };

    use super::{
        MonitorCommand, reconcile_standalone_files, refresh_roots,
        register_existing_standalone_files,
    };
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};

    use crate::database::Database;
    use crate::library::scanner;

    const IN_NONBLOCK: c_int = 0x800;
    const IN_CLOEXEC: c_int = 0x80000;
    const IN_CLOSE_WRITE: u32 = 0x00000008;
    const IN_ATTRIB: u32 = 0x00000004;
    const IN_MOVED_FROM: u32 = 0x00000040;
    const IN_MOVED_TO: u32 = 0x00000080;
    const IN_CREATE: u32 = 0x00000100;
    const IN_DELETE: u32 = 0x00000200;
    const IN_DELETE_SELF: u32 = 0x00000400;
    const IN_Q_OVERFLOW: u32 = 0x00004000;
    const IN_IGNORED: u32 = 0x00008000;
    const IN_ISDIR: u32 = 0x40000000;
    const WATCH_MASK: u32 = IN_ATTRIB
        | IN_CLOSE_WRITE
        | IN_MOVED_FROM
        | IN_MOVED_TO
        | IN_CREATE
        | IN_DELETE
        | IN_DELETE_SELF;

    fn is_file_change_event(mask: u32) -> bool {
        mask & (IN_ATTRIB | IN_CLOSE_WRITE | IN_MOVED_TO) != 0
    }
    const BUFFER_SIZE: usize = 64 * 1024;
    const EVENT_DEBOUNCE: Duration = Duration::from_millis(150);
    const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(25);
    const MAX_PENDING_EVENTS: usize = 8_192;
    const PERIODIC_SCAN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
    const PERIODIC_FULL_SCAN_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const STANDALONE_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

    unsafe extern "C" {
        fn inotify_init1(flags: c_int) -> c_int;
        fn inotify_add_watch(fd: c_int, pathname: *const c_char, mask: u32) -> c_int;
        fn inotify_rm_watch(fd: c_int, wd: c_int) -> c_int;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InotifyEvent {
        wd: i32,
        mask: u32,
        cookie: u32,
        len: u32,
    }

    struct Watcher {
        file: File,
        directories: HashMap<i32, PathBuf>,
        root_directories: HashSet<PathBuf>,
        standalone_directories: HashSet<PathBuf>,
    }

    impl Watcher {
        fn new() -> Result<Self> {
            let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error())
                    .context("Failed to initialize Linux filesystem monitoring");
            }
            let file = unsafe { File::from_raw_fd(fd) };
            Ok(Self {
                file,
                directories: HashMap::new(),
                root_directories: HashSet::new(),
                standalone_directories: HashSet::new(),
            })
        }

        fn add_tree(&mut self, root: &Path) -> Result<()> {
            let metadata = fs::symlink_metadata(root).with_context(|| {
                format!("Failed to inspect library directory {}", root.display())
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Ok(());
            }

            self.add_root_directory(root)?;
            let entries = fs::read_dir(root)
                .with_context(|| format!("Failed to read library directory {}", root.display()))?;
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    self.add_tree(&path)?;
                }
            }
            Ok(())
        }

        fn add_root_directory(&mut self, path: &Path) -> Result<()> {
            self.add_directory(path)?;
            self.standalone_directories.remove(path);
            self.root_directories.insert(path.to_path_buf());
            Ok(())
        }

        fn add_standalone_directory(&mut self, path: &Path) -> Result<()> {
            if self.root_directories.contains(path) {
                return Ok(());
            }
            self.add_directory(path)?;
            self.standalone_directories.insert(path.to_path_buf());
            Ok(())
        }

        fn sync_standalone_directories(&mut self, desired: &HashSet<PathBuf>) {
            let obsolete = self
                .standalone_directories
                .difference(desired)
                .cloned()
                .collect::<Vec<_>>();
            for path in obsolete {
                if let Some(wd) = self
                    .directories
                    .iter()
                    .find_map(|(wd, watched)| (watched == &path).then_some(*wd))
                {
                    self.directories.remove(&wd);
                    unsafe {
                        inotify_rm_watch(self.file.as_raw_fd(), wd);
                    }
                }
                self.standalone_directories.remove(&path);
            }

            for path in desired {
                if let Err(error) = self.add_standalone_directory(path) {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "Could not watch a standalone Library track directory"
                    );
                }
            }
        }

        fn add_directory(&mut self, path: &Path) -> Result<()> {
            if self.directories.values().any(|watched| watched == path) {
                return Ok(());
            }
            let path_string = CString::new(path.as_os_str().as_bytes()).with_context(|| {
                format!("Library directory contains a NUL byte: {}", path.display())
            })?;
            let wd = unsafe {
                inotify_add_watch(self.file.as_raw_fd(), path_string.as_ptr(), WATCH_MASK)
            };
            if wd < 0 {
                return Err(io::Error::last_os_error()).with_context(|| {
                    format!("Failed to watch library directory {}", path.display())
                });
            }
            self.directories.insert(wd, path.to_path_buf());
            Ok(())
        }

        fn remove_tree(&mut self, root: &Path) {
            let removed = self
                .directories
                .iter()
                .filter_map(|(wd, path)| path.starts_with(root).then_some(*wd))
                .collect::<Vec<_>>();
            for wd in removed {
                drop(self.directories.remove(&wd));
                unsafe {
                    inotify_rm_watch(self.file.as_raw_fd(), wd);
                }
            }
            self.root_directories.retain(|path| !path.starts_with(root));
            self.standalone_directories
                .retain(|path| !path.starts_with(root));
        }

        fn clear(&mut self) {
            let watches = self.directories.keys().copied().collect::<Vec<_>>();
            self.directories.clear();
            self.root_directories.clear();
            self.standalone_directories.clear();
            for wd in watches {
                unsafe {
                    inotify_rm_watch(self.file.as_raw_fd(), wd);
                }
            }

            loop {
                match self.read_events() {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        tracing::warn!(%error, "Could not drain stale filesystem monitor events");
                        break;
                    }
                }
            }
        }

        fn read_events(&mut self) -> io::Result<Vec<(PathBuf, u32)>> {
            let mut buffer = [0_u8; BUFFER_SIZE];
            let count = (&self.file).read(&mut buffer)?;
            let mut events = Vec::new();
            let mut offset = 0;

            while offset + std::mem::size_of::<InotifyEvent>() <= count {
                let event = unsafe {
                    std::ptr::read_unaligned(buffer.as_ptr().add(offset).cast::<InotifyEvent>())
                };
                offset += std::mem::size_of::<InotifyEvent>();
                let name_length = event.len as usize;
                if event.wd == -1 && event.mask & IN_Q_OVERFLOW != 0 {
                    events.push((PathBuf::new(), IN_Q_OVERFLOW));
                    offset = offset.saturating_add(name_length);
                    continue;
                }
                let Some(parent) = self.directories.get(&event.wd).cloned() else {
                    offset = offset.saturating_add(name_length);
                    continue;
                };
                let path = if name_length == 0 {
                    parent.clone()
                } else {
                    let end = (offset + name_length).min(count);
                    let name = &buffer[offset..end];
                    let name_end = name
                        .iter()
                        .position(|byte| *byte == 0)
                        .unwrap_or(name.len());
                    parent.join(std::ffi::OsStr::from_bytes(&name[..name_end]))
                };
                offset = offset.saturating_add(name_length);
                if event.mask & IN_IGNORED != 0 {
                    self.directories.remove(&event.wd);
                    self.root_directories.remove(&parent);
                    self.standalone_directories.remove(&parent);
                }
                events.push((path, event.mask));
            }
            Ok(events)
        }
    }

    pub(super) fn run(
        database_file: PathBuf,
        initial_roots: Vec<PathBuf>,
        stop: Arc<AtomicBool>,
        commands: Receiver<MonitorCommand>,
    ) {
        lower_background_priority();

        let mut database = match Database::open(&database_file) {
            Ok(database) => database,
            Err(error) => {
                tracing::error!(error = %error, "Library monitor could not open the database");
                return;
            }
        };
        let mut roots = normalize_roots(initial_roots);
        let (mut watcher, mut watcher_complete) = match Watcher::new() {
            Ok(mut watcher) => {
                let complete = add_root_watches(&mut watcher, &roots);
                (Some(watcher), complete)
            }
            Err(error) => {
                tracing::error!(error = %error, "Library filesystem monitoring is unavailable; using manual scans");
                (None, false)
            }
        };
        tracing::info!(
            filesystem_monitoring = watcher.is_some(),
            "Library monitor started"
        );
        scan_all(&mut database, &roots);
        if let Err(error) = register_existing_standalone_files(&mut database, &roots) {
            tracing::warn!(%error, "Could not register existing Library tracks for monitoring");
        }
        let mut standalone_files = match reconcile_standalone_files(&mut database, &roots) {
            Ok(files) => files,
            Err(error) => {
                tracing::warn!(%error, "Could not initialize standalone Library monitoring");
                HashMap::new()
            }
        };
        if let Some(watcher) = watcher.as_mut() {
            add_standalone_watches(watcher, &standalone_files, &roots);
        }

        let mut pending_events = BTreeMap::new();
        let mut pending_since = None;
        let mut next_periodic_scan = Instant::now() + PERIODIC_SCAN_INTERVAL;
        let mut next_full_scan = Instant::now() + PERIODIC_FULL_SCAN_INTERVAL;
        let mut next_standalone_reconcile = Instant::now() + STANDALONE_RECONCILE_INTERVAL;

        while !stop.load(Ordering::Acquire) {
            loop {
                match commands.try_recv() {
                    Ok(MonitorCommand::UpdateRoots(requested_roots, reply)) => {
                        let update_result = update_roots(
                            &mut database,
                            watcher.as_mut(),
                            &mut roots,
                            requested_roots,
                            &mut watcher_complete,
                        );
                        if update_result.is_ok() {
                            tracing::info!("Library folder monitoring updated");
                            if let Err(error) =
                                register_existing_standalone_files(&mut database, &roots)
                            {
                                tracing::warn!(
                                    %error,
                                    "Could not register existing Library tracks for monitoring"
                                );
                            }
                            standalone_files = reconcile_standalone_files(&mut database, &roots)
                                .unwrap_or_else(|error| {
                                    tracing::warn!(
                                        %error,
                                        "Could not refresh standalone Library monitoring"
                                    );
                                    HashMap::new()
                                });
                            if let Some(watcher) = watcher.as_mut() {
                                add_standalone_watches(watcher, &standalone_files, &roots);
                            }
                        }
                        let result = update_result.map_err(|error| format!("{error:#}"));
                        pending_events.clear();
                        pending_since = None;
                        let _ = reply.send(result);
                    }
                    Ok(MonitorCommand::Refresh(reply)) => {
                        let result = Ok(refresh_roots(&mut database, &roots));
                        if let Err(error) =
                            register_existing_standalone_files(&mut database, &roots)
                        {
                            tracing::warn!(
                                %error,
                                "Could not register existing Library tracks for monitoring"
                            );
                        }
                        standalone_files = reconcile_standalone_files(&mut database, &roots)
                            .unwrap_or_else(|error| {
                                tracing::warn!(
                                    %error,
                                    "Could not reconcile standalone Library tracks"
                                );
                                standalone_files.clone()
                            });
                        if let Some(watcher) = watcher.as_mut() {
                            add_standalone_watches(watcher, &standalone_files, &roots);
                        }
                        let _ = reply.send(result);
                    }
                    Ok(MonitorCommand::RefreshStandaloneFiles) => {
                        if let Err(error) =
                            register_existing_standalone_files(&mut database, &roots)
                        {
                            tracing::warn!(
                                %error,
                                "Could not register existing Library tracks for monitoring"
                            );
                        }
                        standalone_files = reconcile_standalone_files(&mut database, &roots)
                            .unwrap_or_else(|error| {
                                tracing::warn!(
                                    %error,
                                    "Could not reconcile standalone Library tracks"
                                );
                                standalone_files.clone()
                            });
                        if let Some(watcher) = watcher.as_mut() {
                            add_standalone_watches(watcher, &standalone_files, &roots);
                        }
                    }
                    Ok(MonitorCommand::ClearLibrary(reply)) => {
                        let result = database.clear_library().inspect(|_| {
                            tracing::info!("Music library cleared");
                            if let Some(watcher) = watcher.as_mut() {
                                watcher.clear();
                            }
                            roots.clear();
                            standalone_files.clear();
                            pending_events.clear();
                            pending_since = None;
                        });
                        let result = result.map_err(|error| format!("{error:#}"));
                        let _ = reply.send(result);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }

            let mut watcher_failed = false;
            if let Some(active_watcher) = watcher.as_mut() {
                match active_watcher.read_events() {
                    Ok(events) => {
                        if merge_pending_events(&mut pending_events, events) {
                            tracing::warn!(
                                "Filesystem monitor queue overflowed or exceeded the pending event limit; rescanning music folders"
                            );
                            pending_events.clear();
                            pending_since = None;
                            active_watcher.clear();
                            watcher_complete = add_root_watches(active_watcher, &roots);
                            scan_all(&mut database, &roots);
                            standalone_files = reconcile_standalone_files(&mut database, &roots)
                                .unwrap_or_else(|error| {
                                    tracing::warn!(
                                        %error,
                                        "Could not reconcile standalone Library tracks"
                                    );
                                    standalone_files.clone()
                                });
                            add_standalone_watches(active_watcher, &standalone_files, &roots);
                            next_periodic_scan = Instant::now() + PERIODIC_SCAN_INTERVAL;
                            next_full_scan = Instant::now() + PERIODIC_FULL_SCAN_INTERVAL;
                            next_standalone_reconcile =
                                Instant::now() + STANDALONE_RECONCILE_INTERVAL;
                            continue;
                        }
                        if !pending_events.is_empty() && pending_since.is_none() {
                            pending_since = Some(Instant::now());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        tracing::error!(error = %error, "Filesystem monitor stopped after a read error");
                        active_watcher.clear();
                        watcher_failed = true;
                    }
                }

                if !watcher_failed
                    && pending_since.is_some_and(|started| started.elapsed() >= EVENT_DEBOUNCE)
                {
                    let events = std::mem::take(&mut pending_events);
                    pending_since = None;
                    watcher_complete &= process_pending_events(
                        &mut database,
                        active_watcher,
                        events,
                        &roots,
                        &standalone_files,
                    );
                }
            }

            if watcher_failed {
                watcher = None;
                watcher_complete = false;
                pending_events.clear();
                pending_since = None;
                scan_all(&mut database, &roots);
                next_periodic_scan = Instant::now() + PERIODIC_SCAN_INTERVAL;
                next_full_scan = Instant::now() + PERIODIC_FULL_SCAN_INTERVAL;
            }

            if Instant::now() >= next_periodic_scan {
                if let Some(active_watcher) = watcher.as_mut() {
                    watcher_complete = add_root_watches(active_watcher, &roots);
                    add_standalone_watches(active_watcher, &standalone_files, &roots);
                }
                if watcher.is_some() && watcher_complete && Instant::now() < next_full_scan {
                    scan_all_incremental(&mut database, &roots);
                    tracing::debug!("Completed the periodic incremental library scan");
                } else {
                    scan_all(&mut database, &roots);
                    next_full_scan = Instant::now() + PERIODIC_FULL_SCAN_INTERVAL;
                    tracing::debug!("Completed the periodic full library reconciliation scan");
                }
                next_periodic_scan = Instant::now() + PERIODIC_SCAN_INTERVAL;
            }

            if Instant::now() >= next_standalone_reconcile {
                standalone_files = reconcile_standalone_files(&mut database, &roots)
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Could not reconcile standalone Library tracks");
                        standalone_files.clone()
                    });
                if let Some(active_watcher) = watcher.as_mut() {
                    add_standalone_watches(active_watcher, &standalone_files, &roots);
                }
                next_standalone_reconcile = Instant::now() + STANDALONE_RECONCILE_INTERVAL;
            }

            if pending_events.is_empty() {
                thread::sleep(if watcher.is_some() {
                    EVENT_POLL_INTERVAL
                } else {
                    Duration::from_millis(200)
                });
            } else {
                thread::sleep(EVENT_POLL_INTERVAL);
            }
        }
    }

    fn lower_background_priority() {
        let thread_id = unsafe { libc::syscall(libc::SYS_gettid) as libc::id_t };
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, thread_id, 10) } != 0 {
            tracing::debug!(
                error = %io::Error::last_os_error(),
                "Could not lower the library monitor thread priority"
            );
        }

        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE: libc::c_long = 3;
        let io_priority = IOPRIO_CLASS_IDLE << 13;
        if unsafe {
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                thread_id as libc::c_long,
                io_priority,
            )
        } == -1
        {
            tracing::debug!(
                error = %io::Error::last_os_error(),
                "Could not set idle I/O priority for the library monitor thread"
            );
        }
    }

    fn merge_pending_events(
        pending: &mut BTreeMap<PathBuf, u32>,
        events: Vec<(PathBuf, u32)>,
    ) -> bool {
        for (path, mask) in events {
            if mask & IN_Q_OVERFLOW != 0 {
                return true;
            }
            if mask & IN_IGNORED != 0 {
                continue;
            }
            pending
                .entry(path)
                .and_modify(|existing| *existing |= mask)
                .or_insert(mask);
            if pending.len() > MAX_PENDING_EVENTS {
                return true;
            }
        }
        false
    }

    fn collapse_dirty_directories(directories: BTreeSet<PathBuf>) -> Vec<PathBuf> {
        let mut selected = Vec::new();
        for directory in directories {
            if selected
                .iter()
                .any(|parent: &PathBuf| directory.starts_with(parent))
            {
                continue;
            }
            selected.push(directory);
        }
        selected
    }

    fn process_pending_events(
        database: &mut Database,
        watcher: &mut Watcher,
        events: BTreeMap<PathBuf, u32>,
        roots: &[PathBuf],
        standalone_files: &HashMap<PathBuf, u64>,
    ) -> bool {
        let mut watch_coverage_complete = true;
        let mut dirty_directories = BTreeSet::new();
        let mut dirty_files = BTreeSet::new();
        let mut dirty_standalone_files = BTreeSet::new();

        for (path, mask) in events {
            if path.as_os_str().is_empty() {
                continue;
            }

            if !roots.iter().any(|root| path.starts_with(root)) {
                if !is_standalone_event_path(&path, roots, standalone_files) {
                    continue;
                }
                let Some(expected_device_id) = standalone_files.get(&path) else {
                    continue;
                };
                let Some(parent) = path.parent() else {
                    continue;
                };
                if !fs::metadata(parent).is_ok_and(|metadata| metadata.dev() == *expected_device_id)
                {
                    continue;
                }
                match fs::metadata(&path) {
                    Ok(metadata)
                        if metadata.is_file()
                            && metadata.dev() == *expected_device_id
                            && is_file_change_event(mask) =>
                    {
                        dirty_standalone_files.insert(path.clone());
                        dirty_files.insert(path);
                    }
                    Ok(_) => {
                        if let Err(error) = scanner::remove_path(database, &path, false) {
                            tracing::warn!(
                                path = %path.display(),
                                %error,
                                "Could not remove a replaced standalone Library track"
                            );
                        }
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && mask & (IN_DELETE | IN_MOVED_FROM) != 0 =>
                    {
                        if let Err(remove_error) = scanner::remove_path(database, &path, false) {
                            tracing::warn!(
                                path = %path.display(),
                                error = %remove_error,
                                "Could not remove a deleted standalone Library track"
                            );
                        }
                    }
                    Err(_) => {}
                }
                continue;
            }

            let exists = path.exists();
            let delete_self = mask & IN_DELETE_SELF != 0;
            let is_directory = delete_self || mask & IN_ISDIR != 0 || (exists && path.is_dir());
            let was_removed = delete_self || mask & (IN_DELETE | IN_MOVED_FROM) != 0;
            let was_created = mask & (IN_CREATE | IN_MOVED_TO) != 0 || (delete_self && exists);

            if was_removed && !exists {
                if is_directory {
                    watcher.remove_tree(&path);
                }
                if let Err(error) = scanner::remove_path(database, &path, is_directory) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "Could not remove a deleted library item"
                    );
                }
                continue;
            }

            if was_removed && was_created && exists {
                if is_directory {
                    watcher.remove_tree(&path);
                }
                if let Err(error) = scanner::remove_path(database, &path, is_directory) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %error,
                        "Could not replace a library item cleanly"
                    );
                }
            }

            if is_directory {
                if was_created && exists {
                    if let Err(error) = watcher.add_tree(&path) {
                        watch_coverage_complete = false;
                        tracing::warn!(
                            path = %path.display(),
                            error = %error,
                            "Could not watch a new library directory"
                        );
                    }
                    dirty_directories.insert(path);
                }
                continue;
            }

            if exists && is_file_change_event(mask) && scanner::is_audio_candidate(&path) {
                dirty_files.insert(path);
            }
        }

        let selected_directories = collapse_dirty_directories(dirty_directories);
        for directory in &selected_directories {
            if !directory.is_dir() {
                continue;
            }
            match scanner::index_directory(database, directory) {
                Ok(summary) => tracing::debug!(
                    path = %directory.display(),
                    discovered = summary.discovered,
                    indexed = summary.indexed,
                    unchanged = summary.unchanged,
                    failed = summary.failed,
                    "Indexed changed library directory"
                ),
                Err(error) => tracing::warn!(
                    path = %directory.display(),
                    error = %error,
                    "Failed to index changed library directory"
                ),
            }
        }

        let files = dirty_files
            .into_iter()
            .filter(|path| {
                !selected_directories
                    .iter()
                    .any(|directory| path.starts_with(directory))
            })
            .collect::<Vec<_>>();
        if !files.is_empty() {
            match scanner::index_files(database, &files) {
                Ok(summary) => tracing::debug!(
                    discovered = summary.discovered,
                    indexed = summary.indexed,
                    unchanged = summary.unchanged,
                    failed = summary.failed,
                    "Indexed changed audio files"
                ),
                Err(error) => tracing::warn!(
                    error = %error,
                    "Failed to index changed audio files"
                ),
            }
        }
        for path in dirty_standalone_files {
            if let Err(error) = scanner::register_standalone_library_track(database, &path) {
                tracing::debug!(
                    path = %path.display(),
                    %error,
                    "Could not retain standalone monitoring for a changed file"
                );
            }
        }
        watch_coverage_complete
    }

    fn normalize_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut roots = roots
            .into_iter()
            .filter_map(|root| match fs::canonicalize(&root) {
                Ok(root) if root.is_dir() => Some(root),
                Ok(root) => {
                    tracing::warn!(path = %root.display(), "Configured music folder is not a directory");
                    None
                }
                Err(error) => {
                    tracing::warn!(path = %root.display(), error = %error, "Configured music folder is unavailable");
                    None
                }
            })
            .collect::<Vec<_>>();
        roots.sort();
        roots.dedup();

        let mut effective_roots = Vec::with_capacity(roots.len());
        for root in roots {
            if !effective_roots
                .iter()
                .any(|parent: &PathBuf| root.starts_with(parent))
            {
                effective_roots.push(root);
            }
        }
        effective_roots
    }

    fn add_standalone_watches(
        watcher: &mut Watcher,
        standalone_files: &HashMap<PathBuf, u64>,
        roots: &[PathBuf],
    ) {
        let mut desired = HashSet::new();
        for (path, expected_device_id) in standalone_files {
            if roots.iter().any(|root| path.starts_with(root)) {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            if fs::metadata(parent).is_ok_and(|metadata| metadata.dev() == *expected_device_id) {
                desired.insert(parent.to_path_buf());
            }
        }
        watcher.sync_standalone_directories(&desired);
    }

    fn is_standalone_event_path(
        path: &Path,
        roots: &[PathBuf],
        standalone_files: &HashMap<PathBuf, u64>,
    ) -> bool {
        !roots.iter().any(|root| path.starts_with(root)) && standalone_files.contains_key(path)
    }

    fn add_root_watches(watcher: &mut Watcher, roots: &[PathBuf]) -> bool {
        let mut complete = true;
        for root in roots {
            if let Err(error) = watcher.add_tree(root) {
                complete = false;
                tracing::warn!(path = %root.display(), error = %error, "Could not watch every directory in the music folder");
            }
        }
        complete
    }

    fn update_roots(
        database: &mut Database,
        watcher: Option<&mut Watcher>,
        roots: &mut Vec<PathBuf>,
        requested_roots: Vec<PathBuf>,
        watcher_complete: &mut bool,
    ) -> Result<usize> {
        let new_roots = normalize_roots(requested_roots);
        let mut removed = 0;
        for old_root in roots.iter() {
            removed += database.remove_path_except(old_root, &new_roots)?;
        }

        if let Some(watcher) = watcher {
            watcher.clear();
            *watcher_complete = add_root_watches(watcher, &new_roots);
        } else {
            *watcher_complete = false;
        }
        *roots = new_roots;
        scan_all(database, roots);
        Ok(removed)
    }

    fn scan_all(database: &mut Database, roots: &[PathBuf]) {
        for root in roots {
            match scanner::scan_root(database, root) {
                Ok(summary) => tracing::info!(
                    root = %root.display(),
                    indexed = summary.indexed,
                    unchanged = summary.unchanged,
                    failed = summary.failed,
                    removed = summary.removed,
                    "Music library scan completed"
                ),
                Err(error) => {
                    tracing::error!(root = %root.display(), error = %error, "Music library scan failed")
                }
            }
        }
    }

    fn scan_all_incremental(database: &mut Database, roots: &[PathBuf]) {
        for root in roots {
            if let Err(error) = scanner::scan_root_incremental(database, root) {
                tracing::warn!(
                    root = %root.display(),
                    error = %error,
                    "Incremental library scan failed; falling back to a full scan"
                );
                if let Err(full_error) = scanner::scan_root(database, root) {
                    tracing::error!(
                        root = %root.display(),
                        error = %full_error,
                        "Full library scan fallback failed"
                    );
                }
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use std::collections::{BTreeMap, BTreeSet, HashMap};
        use std::path::PathBuf;

        use super::{
            IN_ATTRIB, IN_CLOSE_WRITE, IN_DELETE, IN_MOVED_TO, MAX_PENDING_EVENTS, Watcher,
            add_root_watches, collapse_dirty_directories, is_file_change_event,
            is_standalone_event_path, merge_pending_events,
        };

        #[test]
        fn root_watch_setup_reports_incomplete_coverage() {
            let directory = tempfile::tempdir().unwrap();
            let music = directory.path().join("Music");
            std::fs::create_dir_all(music.join("Artist")).unwrap();
            let missing = directory.path().join("Missing");

            let mut watcher = Watcher::new().unwrap();
            assert!(add_root_watches(&mut watcher, &[music]));
            assert!(!add_root_watches(&mut watcher, &[missing]));
        }

        #[test]
        fn file_attribute_events_trigger_library_metadata_refreshes() {
            assert!(is_file_change_event(IN_ATTRIB));
            assert!(is_file_change_event(IN_CLOSE_WRITE));
            assert!(is_file_change_event(IN_MOVED_TO));
            assert!(!is_file_change_event(IN_DELETE));
        }

        #[test]
        fn merges_repeated_file_events_by_path() {
            let path = PathBuf::from("/music/album/track.flac");
            let mut pending = BTreeMap::new();
            assert!(!merge_pending_events(
                &mut pending,
                vec![(path.clone(), IN_CLOSE_WRITE), (path.clone(), IN_MOVED_TO)],
            ));
            assert_eq!(pending.get(&path), Some(&(IN_CLOSE_WRITE | IN_MOVED_TO)));
        }

        #[test]
        fn pending_event_limit_requests_a_full_reconciliation() {
            let mut pending = BTreeMap::new();
            let events = (0..=MAX_PENDING_EVENTS)
                .map(|index| {
                    (
                        PathBuf::from(format!("/music/{index}.flac")),
                        IN_CLOSE_WRITE,
                    )
                })
                .collect();
            assert!(merge_pending_events(&mut pending, events));
            assert_eq!(pending.len(), MAX_PENDING_EVENTS + 1);
        }

        #[test]
        fn standalone_watch_filters_unrequested_sibling_files() {
            let root = PathBuf::from("/music");
            let standalone = PathBuf::from("/external/track.flac");
            let sibling = PathBuf::from("/external/other.flac");
            let files = HashMap::from([(standalone.clone(), 7_u64)]);

            assert!(is_standalone_event_path(
                &standalone,
                std::slice::from_ref(&root),
                &files
            ));
            assert!(!is_standalone_event_path(
                &sibling,
                std::slice::from_ref(&root),
                &files
            ));
            assert!(!is_standalone_event_path(
                &PathBuf::from("/music/new.flac"),
                std::slice::from_ref(&root),
                &files
            ));
        }

        #[test]
        fn parent_directory_scan_covers_nested_dirty_directories() {
            let directories = BTreeSet::from([
                PathBuf::from("/music/album/disc"),
                PathBuf::from("/music/album"),
                PathBuf::from("/music/live"),
            ]);
            assert_eq!(
                collapse_dirty_directories(directories),
                vec![PathBuf::from("/music/album"), PathBuf::from("/music/live")]
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod fallback {
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    };

    use super::{
        MonitorCommand, reconcile_standalone_files, refresh_roots,
        register_existing_standalone_files,
    };
    use crate::database::Database;
    use crate::library::scanner;

    pub(super) fn run(
        database_file: PathBuf,
        initial_roots: Vec<PathBuf>,
        stop: Arc<AtomicBool>,
        commands: Receiver<MonitorCommand>,
    ) {
        let mut database = match Database::open(&database_file) {
            Ok(database) => database,
            Err(error) => {
                tracing::error!(error = %error, "Library scanner could not open the database");
                return;
            }
        };
        let mut roots = initial_roots;
        scan_all(&mut database, &roots);
        if let Err(error) = register_existing_standalone_files(&mut database, &roots) {
            tracing::warn!(%error, "Could not register existing Library tracks for monitoring");
        }
        if let Err(error) = reconcile_standalone_files(&mut database, &roots) {
            tracing::warn!(%error, "Could not initialize standalone Library reconciliation");
        }
        let mut next_reconcile = std::time::Instant::now() + std::time::Duration::from_secs(30);

        while !stop.load(Ordering::Acquire) {
            match commands.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(MonitorCommand::UpdateRoots(requested_roots, reply)) => {
                    let result = update_roots(&mut database, &mut roots, requested_roots)
                        .map_err(|error| format!("{error:#}"));
                    let _ = reply.send(result);
                }
                Ok(MonitorCommand::Refresh(reply)) => {
                    let result = Ok(refresh_roots(&mut database, &roots));
                    if let Err(error) = register_existing_standalone_files(&mut database, &roots) {
                        tracing::warn!(
                            %error,
                            "Could not register existing Library tracks for monitoring"
                        );
                    }
                    if let Err(error) = reconcile_standalone_files(&mut database, &roots) {
                        tracing::warn!(
                            %error,
                            "Could not reconcile standalone Library tracks"
                        );
                    }
                    let _ = reply.send(result);
                }
                Ok(MonitorCommand::RefreshStandaloneFiles) => {
                    if let Err(error) = register_existing_standalone_files(&mut database, &roots) {
                        tracing::warn!(
                            %error,
                            "Could not register existing Library tracks for monitoring"
                        );
                    }
                    if let Err(error) = reconcile_standalone_files(&mut database, &roots) {
                        tracing::warn!(
                            %error,
                            "Could not reconcile standalone Library tracks"
                        );
                    }
                }
                Ok(MonitorCommand::ClearLibrary(reply)) => {
                    let result = database
                        .clear_library()
                        .map_err(|error| format!("{error:#}"));
                    if result.is_ok() {
                        roots.clear();
                    }
                    let _ = reply.send(result);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if std::time::Instant::now() >= next_reconcile {
                        if let Err(error) = reconcile_standalone_files(&mut database, &roots) {
                            tracing::warn!(%error, "Could not reconcile standalone Library tracks");
                        }
                        next_reconcile =
                            std::time::Instant::now() + std::time::Duration::from_secs(30);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn update_roots(
        database: &mut Database,
        roots: &mut Vec<PathBuf>,
        requested_roots: Vec<PathBuf>,
    ) -> Result<usize> {
        let mut new_roots = requested_roots
            .into_iter()
            .filter_map(|root| root.canonicalize().ok())
            .filter(|root| root.is_dir())
            .collect::<Vec<_>>();
        new_roots.sort();
        new_roots.dedup();

        let mut effective_roots = Vec::with_capacity(new_roots.len());
        for root in new_roots {
            if !effective_roots
                .iter()
                .any(|parent: &PathBuf| root.starts_with(parent))
            {
                effective_roots.push(root);
            }
        }

        let mut removed = 0;
        for old_root in roots.iter() {
            removed += database.remove_path_except(old_root, &effective_roots)?;
        }
        *roots = effective_roots;
        scan_all(database, roots);
        Ok(removed)
    }

    fn scan_all(database: &mut Database, roots: &[PathBuf]) {
        for root in roots {
            if let Err(error) = scanner::scan_root(database, root) {
                tracing::error!(root = %root.display(), error = %error, "Music library scan failed");
            }
        }
    }
}
