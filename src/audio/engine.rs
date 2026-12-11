use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use super::buffer::PcmBuffer;
use super::output::{AudioOutputConfig, AudioOutputStatus, VisualizerSink, create_audio_output};
use super::{AudioOutput, PcmBlock, PlaybackQueue, RepeatMode, TrackDecoder, VISUALIZER_BANDS};

const PREVIOUS_RESTART_WINDOW: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Stopped,
    Playing,
    Paused,
    Finished,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackSnapshot {
    pub status: PlaybackStatus,
    pub current_track: Option<PathBuf>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub queue_len: usize,
    pub queue_index: Option<usize>,
    pub queue_cursor: Option<usize>,
    pub queue_current_removed: bool,
    pub queue_tracks: Arc<Vec<PathBuf>>,
    pub queue_shuffle_order: Arc<Vec<usize>>,
    pub queue_shuffle_cursor: Option<usize>,
    pub queue_shuffle_played: Arc<Vec<bool>>,
    pub queue_previous_shuffle_order: Arc<Vec<usize>>,
    pub can_play: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub error: Option<String>,
    pub output: AudioOutputStatus,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub visualizer_levels: [f32; VISUALIZER_BANDS],
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            current_track: None,
            position: Duration::ZERO,
            duration: None,
            queue_len: 0,
            queue_index: None,
            queue_cursor: None,
            queue_current_removed: false,
            queue_tracks: Arc::new(Vec::new()),
            queue_shuffle_order: Arc::new(Vec::new()),
            queue_shuffle_cursor: None,
            queue_shuffle_played: Arc::new(Vec::new()),
            queue_previous_shuffle_order: Arc::new(Vec::new()),
            can_play: false,
            can_go_next: false,
            can_go_previous: false,
            error: None,
            output: AudioOutputStatus::default(),
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            visualizer_levels: [0.0; VISUALIZER_BANDS],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlaybackQueueState {
    pub tracks: Vec<PathBuf>,
    pub current_index: Option<usize>,
    pub current_track: Option<PathBuf>,
    pub current_removed: bool,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub shuffle_order: Vec<usize>,
    pub shuffle_cursor: Option<usize>,
    pub shuffle_played: Vec<bool>,
    pub previous_shuffle_order: Vec<usize>,
}

impl PlaybackQueueState {
    pub fn is_valid(&self) -> bool {
        let invalid_cursor = self.current_index.is_some_and(|index| {
            if self.current_removed {
                index > self.tracks.len()
            } else {
                index >= self.tracks.len()
            }
        });
        if invalid_cursor
            || (self.current_removed
                && (self.current_track.is_none() || self.current_index.is_none()))
            || (!self.current_removed
                && self
                    .current_index
                    .and_then(|index| self.tracks.get(index))
                    .zip(self.current_track.as_ref())
                    .is_some_and(|(queued, current)| queued != current))
            || self.shuffle_order.len() != self.tracks.len()
            || self.shuffle_played.len() != self.tracks.len()
            || self.shuffle_cursor.is_some_and(|cursor| {
                if self.current_removed {
                    cursor > self.shuffle_order.len()
                } else {
                    cursor >= self.shuffle_order.len()
                }
            })
        {
            return false;
        }

        let mut seen = vec![false; self.tracks.len()];
        for index in &self.shuffle_order {
            let Some(seen_entry) = seen.get_mut(*index) else {
                return false;
            };
            if *seen_entry {
                return false;
            }
            *seen_entry = true;
        }

        if !self.shuffle
            && self
                .shuffle_order
                .iter()
                .copied()
                .enumerate()
                .any(|(index, track_index)| index != track_index)
        {
            return false;
        }

        if !self.current_removed
            && let Some(current_index) = self.current_index
            && self
                .shuffle_cursor
                .and_then(|cursor| self.shuffle_order.get(cursor))
                .copied()
                != Some(current_index)
        {
            return false;
        }

        let mut previous_seen = vec![false; self.tracks.len()];
        for index in &self.previous_shuffle_order {
            let Some(seen_entry) = previous_seen.get_mut(*index) else {
                return false;
            };
            if *seen_entry {
                return false;
            }
            *seen_entry = true;
        }

        true
    }
}

impl<T: AudioOutput + ?Sized> AudioOutput for Box<T> {
    fn write(&mut self, block: PcmBlock) -> Result<()> {
        (**self).write(block)
    }

    fn pause(&mut self) -> Result<()> {
        (**self).pause()
    }

    fn resume(&mut self) -> Result<()> {
        (**self).resume()
    }

    fn flush(&mut self) -> Result<()> {
        (**self).flush()
    }

    fn drain(&mut self) -> Result<()> {
        (**self).drain()
    }

    fn set_volume(&mut self, volume: f32) -> Result<()> {
        (**self).set_volume(volume)
    }

    fn status(&self) -> AudioOutputStatus {
        (**self).status()
    }

    fn playback_delay(&self) -> Duration {
        (**self).playback_delay()
    }

    fn visualizer_levels(&self) -> [f32; VISUALIZER_BANDS] {
        (**self).visualizer_levels()
    }

    fn set_visualizer_sink(&mut self, sink: VisualizerSink) -> bool {
        (**self).set_visualizer_sink(sink)
    }
}

enum Command {
    SetQueue(Vec<PathBuf>, usize),
    RestoreQueue(PlaybackQueueState),
    Enqueue(Vec<PathBuf>),
    EnqueueUnique(
        Vec<PathBuf>,
        Option<mpsc::Sender<std::result::Result<usize, String>>>,
    ),
    RemoveFromQueue(PathBuf),
    RemoveFromQueueMany(Vec<PathBuf>),
    RemoveFromQueueAt(usize),
    Play,
    Pause,
    Stop,
    Seek,
    Next,
    Previous,
    SetVolume,
    SetShuffle(bool),
    SetRepeatMode(RepeatMode),
    Shutdown,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::SetQueue(_, _) => "set-queue",
            Self::RestoreQueue(_) => "restore-queue",
            Self::Enqueue(_) => "enqueue",
            Self::EnqueueUnique(_, _) => "enqueue-unique",
            Self::RemoveFromQueue(_) => "remove-from-queue",
            Self::RemoveFromQueueMany(_) => "remove-from-queue-many",
            Self::RemoveFromQueueAt(_) => "remove-from-queue-at",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Stop => "stop",
            Self::Seek => "seek",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::SetVolume => "set-volume",
            Self::SetShuffle(_) => "set-shuffle",
            Self::SetRepeatMode(_) => "set-repeat-mode",
            Self::Shutdown => "shutdown",
        }
    }
}

struct QueuedCommand {
    command: Command,
    submitted_at: Instant,
}

impl QueuedCommand {
    fn new(command: Command) -> Self {
        Self {
            command,
            submitted_at: Instant::now(),
        }
    }
}

#[derive(Default)]
struct PendingVolume {
    value: Option<f32>,
    queued: bool,
}

impl PendingVolume {
    fn schedule(&mut self, value: f32) -> bool {
        self.value = Some(value);
        if self.queued {
            false
        } else {
            self.queued = true;
            true
        }
    }

    fn take(&mut self) -> Option<f32> {
        self.queued = false;
        self.value.take()
    }
}

#[derive(Default)]
struct PendingSeek {
    position: Option<Duration>,
    queued: bool,
}

impl PendingSeek {
    fn schedule(&mut self, position: Duration) -> bool {
        self.position = Some(position);
        if self.queued {
            false
        } else {
            self.queued = true;
            true
        }
    }

    fn take(&mut self) -> Option<Duration> {
        self.queued = false;
        self.position.take()
    }
}

pub struct AudioEngine {
    sender: SyncSender<QueuedCommand>,
    pending_volume: Arc<Mutex<PendingVolume>>,
    pending_seek: Arc<Mutex<PendingSeek>>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
    visualizer_sink: Option<VisualizerSink>,
    playlist_queue: AtomicBool,
    skip_trailing_silence: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shutdown_complete: Arc<AtomicBool>,
}

impl AudioEngine {
    pub fn new(mut output: impl AudioOutput) -> Result<Self> {
        let visualizer_levels =
            Arc::new(std::array::from_fn(|_| AtomicU32::new(0.0_f32.to_bits())));
        let visualizer_sink = if output.set_visualizer_sink(Arc::clone(&visualizer_levels)) {
            Some(visualizer_levels)
        } else {
            None
        };
        let (sender, receiver) = mpsc::sync_channel(128);
        let initial_snapshot = PlaybackSnapshot {
            output: output.status(),
            ..PlaybackSnapshot::default()
        };
        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let worker_snapshot = Arc::clone(&snapshot);
        let pending_volume = Arc::new(Mutex::new(PendingVolume::default()));
        let worker_pending_volume = Arc::clone(&pending_volume);
        let pending_seek = Arc::new(Mutex::new(PendingSeek::default()));
        let worker_pending_seek = Arc::clone(&pending_seek);
        let skip_trailing_silence = Arc::new(AtomicBool::new(false));
        let worker_skip_trailing_silence = Arc::clone(&skip_trailing_silence);
        let worker = thread::Builder::new()
            .name("neyva-audio".to_owned())
            .spawn(move || {
                run_worker(
                    receiver,
                    worker_snapshot,
                    worker_pending_volume,
                    worker_pending_seek,
                    worker_skip_trailing_silence,
                    output,
                )
            })
            .context("Failed to start the audio engine worker")?;

        Ok(Self {
            sender,
            pending_volume,
            pending_seek,
            snapshot,
            visualizer_sink,
            playlist_queue: AtomicBool::new(false),
            skip_trailing_silence,
            worker: Mutex::new(Some(worker)),
            shutdown_complete: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn set_queue<I>(&self, tracks: I) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.set_queue_at(tracks, 0)
    }

    pub fn set_queue_at<I>(&self, tracks: I, start_index: usize) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let tracks = tracks.into_iter().collect::<Vec<_>>();
        if !tracks.is_empty() && start_index >= tracks.len() {
            return Err(anyhow!("Playback queue start index is out of range"));
        }
        self.playlist_queue.store(false, Ordering::Relaxed);
        self.send(Command::SetQueue(tracks, start_index))
    }

    pub fn restore_queue(&self, state: PlaybackQueueState) -> Result<()> {
        if !state.is_valid() {
            return Err(anyhow!("Playback queue state is invalid"));
        }

        let expected_tracks = state.tracks.clone();
        let expected_current_track = state.current_track.clone().or_else(|| {
            state
                .current_index
                .and_then(|index| state.tracks.get(index).cloned())
        });
        let expected_cursor = state.current_index;
        let expected_removed = state.current_removed;
        let expected_shuffle = state.shuffle;
        let expected_repeat_mode = state.repeat_mode;
        let expected_shuffle_order = state.shuffle_order.clone();
        let expected_shuffle_cursor = state.shuffle_cursor;
        let expected_shuffle_played = state.shuffle_played.clone();
        let expected_previous_shuffle_order = state.previous_shuffle_order.clone();

        self.playlist_queue.store(false, Ordering::Relaxed);
        self.send(Command::RestoreQueue(state))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = self.snapshot()?;
            if snapshot.queue_tracks.as_ref() == &expected_tracks
                && snapshot.queue_cursor == expected_cursor
                && snapshot.queue_current_removed == expected_removed
                && snapshot.current_track == expected_current_track
                && snapshot.shuffle == expected_shuffle
                && snapshot.repeat_mode == expected_repeat_mode
                && snapshot.queue_shuffle_order.as_ref() == &expected_shuffle_order
                && snapshot.queue_shuffle_cursor == expected_shuffle_cursor
                && snapshot.queue_shuffle_played.as_ref() == &expected_shuffle_played
                && snapshot.queue_previous_shuffle_order.as_ref()
                    == &expected_previous_shuffle_order
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "The audio engine did not restore the playback queue"
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn set_playlist_queue_at<I>(&self, tracks: I, start_index: usize) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.set_queue_at(tracks, start_index)?;
        self.playlist_queue.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn is_playlist_queue(&self) -> bool {
        self.playlist_queue.load(Ordering::Relaxed)
    }

    pub fn set_skip_trailing_silence(&self, enabled: bool) {
        self.skip_trailing_silence.store(enabled, Ordering::Relaxed);
    }

    pub fn enqueue<I>(&self, tracks: I) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.playlist_queue.store(false, Ordering::Relaxed);
        self.send(Command::Enqueue(tracks.into_iter().collect()))
    }

    pub fn enqueue_unique<I>(&self, tracks: I) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.playlist_queue.store(false, Ordering::Relaxed);
        self.send(Command::EnqueueUnique(tracks.into_iter().collect(), None))
    }

    pub fn enqueue_unique_with_result<I>(
        &self,
        tracks: I,
    ) -> Result<Receiver<std::result::Result<usize, String>>>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        self.playlist_queue.store(false, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        self.send(Command::EnqueueUnique(
            tracks.into_iter().collect(),
            Some(sender),
        ))?;
        Ok(receiver)
    }

    pub fn remove_from_queue(&self, path: impl Into<PathBuf>) -> Result<()> {
        self.send(Command::RemoveFromQueue(path.into()))
    }

    pub fn remove_from_queue_many<I>(&self, paths: I) -> Result<()>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let paths = paths.into_iter().collect::<Vec<_>>();
        if paths.is_empty() {
            return Ok(());
        }
        self.send(Command::RemoveFromQueueMany(paths))
    }

    pub fn remove_from_queue_at(&self, index: usize) -> Result<()> {
        self.send(Command::RemoveFromQueueAt(index))
    }

    pub fn with_config(config: AudioOutputConfig) -> Result<Self> {
        Self::new(create_audio_output(&config)?)
    }

    pub fn set_volume(&self, volume: f32) -> Result<()> {
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err(anyhow!("Audio volume must be between 0.0 and 1.0"));
        }
        let mut pending = self
            .pending_volume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.schedule(volume) {
            return Ok(());
        }

        self.sender
            .try_send(QueuedCommand::new(Command::SetVolume))
            .map_err(|error| {
                pending.value = None;
                pending.queued = false;
                match error {
                    TrySendError::Full(_) => {
                        anyhow!("The audio command queue is full; retry the operation shortly")
                    }
                    TrySendError::Disconnected(_) => {
                        anyhow!("The audio engine worker has stopped")
                    }
                }
            })
    }

    pub fn play_track(&self, path: impl Into<PathBuf>) -> Result<()> {
        self.set_queue([path.into()])?;
        self.play()
    }

    pub fn play(&self) -> Result<()> {
        self.send(Command::Play)
    }

    pub fn pause(&self) -> Result<()> {
        self.send(Command::Pause)
    }

    pub fn stop(&self) -> Result<()> {
        self.send(Command::Stop)
    }

    pub fn seek(&self, position: Duration) -> Result<()> {
        let mut pending = self
            .pending_seek
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !pending.schedule(position) {
            return Ok(());
        }

        self.sender
            .try_send(QueuedCommand::new(Command::Seek))
            .map_err(|error| {
                pending.position = None;
                pending.queued = false;
                match error {
                    TrySendError::Full(_) => {
                        anyhow!("The audio command queue is full; retry the seek shortly")
                    }
                    TrySendError::Disconnected(_) => {
                        anyhow!("The audio engine worker has stopped")
                    }
                }
            })
    }

    pub fn next(&self) -> Result<()> {
        self.send(Command::Next)
    }

    pub fn previous(&self) -> Result<()> {
        self.send(Command::Previous)
    }

    pub fn set_shuffle(&self, enabled: bool) -> Result<()> {
        self.send(Command::SetShuffle(enabled))
    }

    pub fn set_repeat_mode(&self, mode: RepeatMode) -> Result<()> {
        self.send(Command::SetRepeatMode(mode))
    }

    pub fn shutdown(&self) {
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(worker) = worker else {
            return;
        };

        let worker = Arc::new(Mutex::new(Some(worker)));
        let shutdown_worker = Arc::clone(&worker);
        let sender = self.sender.clone();
        let shutdown_complete = Arc::clone(&self.shutdown_complete);
        let result = thread::Builder::new()
            .name("neyva-audio-shutdown".to_owned())
            .spawn(move || {
                if let Some(worker) = shutdown_worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    if let Err(error) = sender.send(QueuedCommand::new(Command::Shutdown)) {
                        tracing::debug!(%error, "Audio engine worker stopped before shutdown was requested");
                    }
                    if worker.join().is_err() {
                        tracing::warn!("Audio engine worker panicked during shutdown");
                    } else {
                        tracing::info!("Audio engine worker stopped");
                    }
                }
                shutdown_complete.store(true, Ordering::Release);
            });

        if let Err(error) = result {
            tracing::warn!(%error, "Could not start the audio engine shutdown worker");
            if let Some(worker) = worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                if let Err(error) = self.sender.send(QueuedCommand::new(Command::Shutdown)) {
                    tracing::debug!(%error, "Audio engine worker stopped before shutdown was requested");
                }
                if worker.join().is_err() {
                    tracing::warn!("Audio engine worker panicked during shutdown");
                } else {
                    tracing::info!("Audio engine worker stopped");
                }
            }
            self.shutdown_complete.store(true, Ordering::Release);
        }
    }

    pub fn is_shutdown_complete(&self) -> bool {
        self.shutdown_complete.load(Ordering::Acquire)
    }

    pub fn shutdown_and_wait(&self) {
        self.shutdown();
        while !self.is_shutdown_complete() {
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn visualizer_levels(&self) -> [f32; VISUALIZER_BANDS] {
        if let Some(visualizer_sink) = self.visualizer_sink.as_ref() {
            std::array::from_fn(|index| {
                f32::from_bits(visualizer_sink[index].load(Ordering::Relaxed))
            })
        } else {
            self.snapshot
                .lock()
                .map(|snapshot| snapshot.visualizer_levels)
                .unwrap_or([0.0; VISUALIZER_BANDS])
        }
    }

    pub fn snapshot(&self) -> Result<PlaybackSnapshot> {
        let mut snapshot = self
            .snapshot
            .lock()
            .map(|snapshot| snapshot.clone())
            .map_err(|_| anyhow!("The audio engine state lock is poisoned"))?;
        if let Some(visualizer_sink) = self.visualizer_sink.as_ref() {
            for (level, shared) in snapshot
                .visualizer_levels
                .iter_mut()
                .zip(visualizer_sink.iter())
            {
                *level = f32::from_bits(shared.load(Ordering::Relaxed));
            }
        }
        Ok(snapshot)
    }

    fn send(&self, command: Command) -> Result<()> {
        self.sender
            .try_send(QueuedCommand::new(command))
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    anyhow!("The audio command queue is full; retry the command shortly")
                }
                TrySendError::Disconnected(_) => {
                    anyhow!("The audio engine worker has stopped")
                }
            })
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Worker {
    queue: PlaybackQueue,
    queue_tracks: Arc<Vec<PathBuf>>,
    decoder: Option<TrackDecoder>,
    buffer: PcmBuffer,
    status: PlaybackStatus,
    current_track: Option<PathBuf>,
    position: Duration,
    duration: Option<Duration>,
    error: Option<String>,
    pending_volume: Arc<Mutex<PendingVolume>>,
    pending_seek: Arc<Mutex<PendingSeek>>,
    skip_trailing_silence: Arc<AtomicBool>,
    active_skip_trailing_silence: bool,
}

impl Worker {
    fn new(
        pending_volume: Arc<Mutex<PendingVolume>>,
        pending_seek: Arc<Mutex<PendingSeek>>,
    ) -> Self {
        Self {
            queue: PlaybackQueue::default(),
            queue_tracks: Arc::new(Vec::new()),
            decoder: None,
            buffer: PcmBuffer::default(),
            status: PlaybackStatus::Stopped,
            current_track: None,
            position: Duration::ZERO,
            duration: None,
            error: None,
            pending_volume,
            pending_seek,
            skip_trailing_silence: Arc::new(AtomicBool::new(false)),
            active_skip_trailing_silence: false,
        }
    }

    fn open_decoder(&mut self, path: &Path) -> Result<TrackDecoder> {
        let enabled = self.skip_trailing_silence.load(Ordering::Relaxed);
        self.active_skip_trailing_silence = enabled;
        open_track_decoder(path, enabled)
    }

    fn sync_skip_trailing_silence(&mut self) {
        let enabled = self.skip_trailing_silence.load(Ordering::Relaxed);
        if enabled == self.active_skip_trailing_silence {
            return;
        }
        self.active_skip_trailing_silence = enabled;

        if enabled {
            let Some(path) = self.current_track.clone() else {
                return;
            };
            match TrackDecoder::trailing_silence_end(&path) {
                Ok(Some(end)) => {
                    if let Some(decoder) = self.decoder.as_mut() {
                        decoder.set_end_position(Some(end));
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, track = %path.display(), "Could not analyse trailing silence");
                }
            }
        } else if let Some(decoder) = self.decoder.as_mut() {
            decoder.set_end_position(None);
        }

        if let Some(decoder) = self.decoder.as_ref() {
            self.duration = decoder.duration();
        }
    }

    fn snapshot(&self, output: &dyn AudioOutput) -> PlaybackSnapshot {
        PlaybackSnapshot {
            status: self.status,
            current_track: self.current_track.clone(),
            position: self
                .position
                .saturating_sub(self.buffer.duration())
                .saturating_sub(output.playback_delay()),
            duration: self.duration,
            queue_len: self.queue.len(),
            queue_index: self.queue.current_index(),
            queue_cursor: self.queue.cursor(),
            queue_current_removed: self.queue.current_removed(),
            queue_tracks: Arc::clone(&self.queue_tracks),
            queue_shuffle_order: self.queue.shuffle_order_arc(),
            queue_shuffle_cursor: self.queue.shuffle_cursor(),
            queue_shuffle_played: self.queue.shuffle_played_arc(),
            queue_previous_shuffle_order: self.queue.previous_shuffle_order_arc(),
            can_play: self.queue.current().is_some()
                || self.current_track.is_some()
                || self.decoder.is_some(),
            can_go_next: self.queue.peek_next().is_some(),
            can_go_previous: self.queue.can_go_previous()
                || (self.decoder.is_some() && self.position > PREVIOUS_RESTART_WINDOW),
            error: self.error.clone(),
            output: output.status(),
            shuffle: self.queue.shuffle_enabled(),
            repeat_mode: self.queue.repeat_mode(),
            visualizer_levels: output.visualizer_levels(),
        }
    }

    fn refresh_queue_snapshot(&mut self) {
        self.queue_tracks = Arc::new(self.queue.tracks().to_vec());
    }

    fn publish(&self, shared: &Mutex<PlaybackSnapshot>, output: &dyn AudioOutput) {
        let next_snapshot = self.snapshot(output);
        let mut snapshot = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *snapshot = next_snapshot;
    }

    fn enqueue_tracks(&mut self, tracks: Vec<PathBuf>, unique: bool) {
        let had_no_current = self.queue.current().is_none();
        let added = if unique {
            self.queue.enqueue_unique(tracks)
        } else {
            let count = tracks.len();
            self.queue.enqueue(tracks);
            count
        };
        if had_no_current
            && (!unique || added > 0)
            && !matches!(
                self.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
        {
            self.current_track = self
                .queue
                .current()
                .map(PathBuf::from)
                .or_else(|| self.queue.advance().map(PathBuf::from));
            self.buffer.clear();
            self.decoder = None;
            self.position = Duration::ZERO;
            self.duration = None;
            self.status = PlaybackStatus::Stopped;
            self.error = None;
        }
        self.refresh_queue_snapshot();
    }

    fn remove_tracks_from_queue(&mut self, paths: &[PathBuf]) -> usize {
        let was_queue_current = self
            .queue
            .current()
            .is_some_and(|current| paths.iter().any(|path| path.as_path() == current));
        let removed = paths
            .iter()
            .map(|path| self.queue.remove_path(path))
            .sum::<usize>();

        if removed > 0
            && was_queue_current
            && !matches!(
                self.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
        {
            self.buffer.clear();
            self.decoder = None;
            self.position = Duration::ZERO;
            self.duration = None;
            self.current_track = self.queue.advance().map(PathBuf::from);
            if self.current_track.is_none() {
                self.queue.clear_removed_current();
            }
            self.status = PlaybackStatus::Stopped;
            self.error = None;
        }

        self.refresh_queue_snapshot();
        removed
    }

    fn handle(&mut self, command: Command, output: &mut dyn AudioOutput) -> Result<bool> {
        match command {
            Command::SetQueue(tracks, start_index) => {
                output.pause()?;
                output.flush()?;
                self.buffer.clear();
                self.decoder = None;
                self.queue.replace_at(tracks, start_index);
                self.refresh_queue_snapshot();
                self.current_track = self.queue.current().map(PathBuf::from);
                self.position = Duration::ZERO;
                self.duration = None;
                self.status = PlaybackStatus::Stopped;
                self.error = None;
            }
            Command::RestoreQueue(state) => {
                output.pause()?;
                output.flush()?;
                self.buffer.clear();
                self.decoder = None;
                let current_track = self.queue.restore(state);
                self.refresh_queue_snapshot();
                self.current_track =
                    current_track.or_else(|| self.queue.current().map(PathBuf::from));
                self.position = Duration::ZERO;
                self.duration = None;
                self.status = PlaybackStatus::Stopped;
                self.error = None;
            }
            Command::Enqueue(tracks) => self.enqueue_tracks(tracks, false),
            Command::EnqueueUnique(tracks, _) => self.enqueue_tracks(tracks, true),
            Command::RemoveFromQueue(path) => {
                self.remove_tracks_from_queue(std::slice::from_ref(&path));
            }
            Command::RemoveFromQueueMany(paths) => {
                self.remove_tracks_from_queue(&paths);
            }
            Command::RemoveFromQueueAt(index) => {
                let was_queue_current = self.queue.current_index() == Some(index);
                let removed = self.queue.remove_index(index);
                if removed
                    && was_queue_current
                    && !matches!(
                        self.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused
                    )
                {
                    self.buffer.clear();
                    self.decoder = None;
                    self.position = Duration::ZERO;
                    self.duration = None;
                    self.current_track = self.queue.advance().map(PathBuf::from);
                    if self.current_track.is_none() {
                        self.queue.clear_removed_current();
                    }
                    self.status = PlaybackStatus::Stopped;
                    self.error = None;
                }
                self.refresh_queue_snapshot();
            }
            Command::Play => match self.status {
                PlaybackStatus::Paused => {
                    output.resume()?;
                    self.status = PlaybackStatus::Playing;
                    self.error = None;
                }
                PlaybackStatus::Playing => {}
                PlaybackStatus::Stopped | PlaybackStatus::Finished | PlaybackStatus::Failed => {
                    if self.status == PlaybackStatus::Finished {
                        self.current_track = self.queue.restart_cycle().map(Path::to_path_buf);
                        self.buffer.clear();
                        self.decoder = None;
                        self.position = Duration::ZERO;
                        self.duration = None;
                    }
                    if self.decoder.is_none() {
                        self.open_current()?;
                    }
                    if self.decoder.is_some() {
                        output.resume()?;
                        self.status = PlaybackStatus::Playing;
                        self.error = None;
                    }
                }
            },
            Command::Pause => {
                if self.status == PlaybackStatus::Playing {
                    output.pause()?;
                    self.status = PlaybackStatus::Paused;
                }
            }
            Command::Stop => {
                output.pause()?;
                output.flush()?;
                self.buffer.clear();
                self.decoder = None;
                self.position = Duration::ZERO;
                self.duration = None;
                self.status = PlaybackStatus::Stopped;
                self.error = None;
                if self.queue.current().is_none()
                    && let Some(next) = self.queue.advance()
                {
                    self.current_track = Some(next.to_path_buf());
                }
            }
            Command::Seek => {
                let position = self
                    .pending_seek
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(position) = position
                    && let Some(decoder) = self.decoder.as_mut()
                {
                    self.position = decoder.seek(position)?;
                    self.buffer.clear();
                    output.flush()?;
                    self.duration = decoder.duration();
                    self.error = None;
                }
            }
            Command::Next => self.advance_manually(output)?,
            Command::Previous => self.rewind_or_previous(output)?,
            Command::SetVolume => {
                let volume = self
                    .pending_volume
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(volume) = volume {
                    output.set_volume(volume)?;
                }
            }
            Command::SetShuffle(enabled) => {
                self.queue.set_shuffle(enabled);
                self.refresh_queue_snapshot();
            }
            Command::SetRepeatMode(mode) => self.queue.set_repeat_mode(mode),
            Command::Shutdown => {
                let _ = output.pause();
                let _ = output.flush();
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn open_current(&mut self) -> Result<()> {
        let path = self
            .queue
            .current()
            .map(PathBuf::from)
            .or_else(|| self.current_track.clone())
            .context("The playback queue is empty")?;
        let decoder = self.open_decoder(&path)?;
        self.position = Duration::ZERO;
        tracing::info!(track = %path.display(), "Starting track playback");
        self.duration = decoder.duration();
        self.current_track = Some(path);
        self.decoder = Some(decoder);
        Ok(())
    }

    fn advance_manually(&mut self, output: &mut dyn AudioOutput) -> Result<()> {
        if self.queue.peek_next().is_none() {
            return Ok(());
        }
        output.flush()?;
        self.buffer.clear();
        let path = self
            .queue
            .advance()
            .map(PathBuf::from)
            .context("The next queue entry is unavailable")?;
        self.current_track = Some(path.clone());
        self.position = Duration::ZERO;
        self.duration = None;
        self.decoder = None;
        let decoder = self.open_decoder(&path)?;
        self.duration = decoder.duration();
        self.decoder = Some(decoder);
        self.error = None;
        if !matches!(
            self.status,
            PlaybackStatus::Paused | PlaybackStatus::Playing
        ) {
            output.resume()?;
            self.status = PlaybackStatus::Playing;
        }
        Ok(())
    }

    fn rewind_or_previous(&mut self, output: &mut dyn AudioOutput) -> Result<()> {
        if self.position > PREVIOUS_RESTART_WINDOW
            && let Some(decoder) = self.decoder.as_mut()
        {
            self.position = decoder.seek(Duration::ZERO)?;
            self.buffer.clear();
            output.flush()?;
            return Ok(());
        }

        let Some(path) = self.queue.previous().map(PathBuf::from) else {
            if let Some(decoder) = self.decoder.as_mut() {
                self.position = decoder.seek(Duration::ZERO)?;
                self.buffer.clear();
                output.flush()?;
            }
            return Ok(());
        };
        output.flush()?;
        self.buffer.clear();
        self.current_track = Some(path.clone());
        self.position = Duration::ZERO;
        self.duration = None;
        self.decoder = None;
        let decoder = self.open_decoder(&path)?;
        self.duration = decoder.duration();
        self.decoder = Some(decoder);
        self.error = None;
        if !matches!(
            self.status,
            PlaybackStatus::Paused | PlaybackStatus::Playing
        ) {
            output.resume()?;
            self.status = PlaybackStatus::Playing;
        }
        Ok(())
    }

    fn decode_step(&mut self, output: &mut dyn AudioOutput) -> Result<()> {
        self.sync_skip_trailing_silence();
        if self.buffer.is_ready() {
            if let Some(chunk) = self.buffer.take() {
                output.write(chunk)?;
            }
            return Ok(());
        }

        loop {
            let decoded = {
                let decoder = self
                    .decoder
                    .as_mut()
                    .context("Playback is marked active without an open decoder")?;
                let block = decoder.next_block()?;
                (block, decoder.position(), decoder.duration())
            };

            self.position = decoded.1;
            self.duration = decoded.2;

            if let Some(block) = decoded.0 {
                self.push_pcm(block, output)?;
                return Ok(());
            }

            let next_path = if self.queue.repeat_mode() == RepeatMode::Track {
                self.queue
                    .current()
                    .map(PathBuf::from)
                    .or_else(|| self.queue.advance().map(PathBuf::from))
            } else {
                self.queue.advance().map(PathBuf::from)
            };
            let Some(next_path) = next_path else {
                self.write_buffer(output)?;
                output.drain()?;
                self.decoder = None;
                self.status = PlaybackStatus::Finished;
                return Ok(());
            };

            self.current_track = Some(next_path.clone());
            self.position = Duration::ZERO;
            self.duration = None;
            self.decoder = None;
            let next_decoder = self.open_decoder(&next_path)?;
            self.duration = next_decoder.duration();
            self.decoder = Some(next_decoder);
        }
    }

    fn push_pcm(&mut self, block: PcmBlock, output: &mut dyn AudioOutput) -> Result<()> {
        if let Some(previous) = self.buffer.push(block) {
            output.write(previous)?;
        }

        if self.buffer.is_ready()
            && let Some(chunk) = self.buffer.take()
        {
            output.write(chunk)?;
        }

        Ok(())
    }

    fn write_buffer(&mut self, output: &mut dyn AudioOutput) -> Result<()> {
        while let Some(block) = self.buffer.take() {
            output.write(block)?;
        }
        Ok(())
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.decoder = None;
        self.buffer.clear();
        self.status = PlaybackStatus::Failed;
        self.error = Some(format!("{error:#}"));
        tracing::error!(error = %error, "Audio engine failed");
    }
}

fn open_track_decoder(path: &Path, skip_trailing_silence: bool) -> Result<TrackDecoder> {
    let mut decoder = TrackDecoder::open(path)?;
    if skip_trailing_silence {
        match TrackDecoder::trailing_silence_end(path) {
            Ok(Some(end)) => {
                decoder.set_end_position(Some(end));
                tracing::debug!(
                    track = %path.display(),
                    trimmed_duration_ms = end.as_secs_f64() * 1_000.0,
                    "Trailing silence detected"
                );
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, track = %path.display(), "Could not analyse trailing silence");
            }
        }
    }
    Ok(decoder)
}

fn process_queued_command(
    queued: QueuedCommand,
    worker: &mut Worker,
    snapshot: &Mutex<PlaybackSnapshot>,
    output: &mut dyn AudioOutput,
) -> bool {
    let command_name = queued.command.name();
    let queue_wait = queued.submitted_at.elapsed();
    let started = Instant::now();
    let enqueue_result = match &queued.command {
        Command::EnqueueUnique(_, Some(sender)) => Some((sender.clone(), worker.queue.len())),
        _ => None,
    };
    let shutdown = match worker.handle(queued.command, output) {
        Ok(true) => true,
        Ok(false) => {
            worker.publish(snapshot, output);
            if let Some((sender, previous_len)) = enqueue_result {
                let added = worker.queue.len().saturating_sub(previous_len);
                let _ = sender.send(Ok(added));
            }
            false
        }
        Err(error) => {
            let error_message = error.to_string();
            let _ = output.pause();
            let _ = output.flush();
            worker.fail(error);
            worker.publish(snapshot, output);
            if let Some((sender, _)) = enqueue_result {
                let _ = sender.send(Err(error_message));
            }
            false
        }
    };
    tracing::debug!(
        action = command_name,
        queue_wait_ms = queue_wait.as_secs_f64() * 1_000.0,
        processing_ms = started.elapsed().as_secs_f64() * 1_000.0,
        "Audio command diagnostics"
    );
    shutdown
}

fn run_worker(
    receiver: Receiver<QueuedCommand>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
    pending_volume: Arc<Mutex<PendingVolume>>,
    pending_seek: Arc<Mutex<PendingSeek>>,
    skip_trailing_silence: Arc<AtomicBool>,
    mut output: impl AudioOutput,
) {
    let mut worker = Worker::new(pending_volume, pending_seek);
    worker.skip_trailing_silence = skip_trailing_silence;
    let mut last_diagnostic = Instant::now();

    loop {
        let command = match receiver.try_recv() {
            Ok(command) => Some(command),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => break,
        };

        if let Some(command) = command {
            if process_queued_command(command, &mut worker, &snapshot, &mut output) {
                break;
            }
            continue;
        }

        if worker.status == PlaybackStatus::Playing {
            if let Err(error) = worker.decode_step(&mut output) {
                let _ = output.pause();
                let _ = output.flush();
                worker.fail(error);
            }
            worker.publish(&snapshot, &output);
            if last_diagnostic.elapsed() >= Duration::from_secs(3) {
                let output_status = output.status();
                let playback_delay = output.playback_delay();
                let visualizer_peak = output
                    .visualizer_levels()
                    .iter()
                    .copied()
                    .fold(0.0_f32, f32::max);
                let track = worker
                    .current_track
                    .as_ref()
                    .map(|path| path.display().to_string());
                tracing::debug!(
                    track = track.as_deref().unwrap_or("unknown"),
                    output_state = ?output_status.state,
                    sample_rate = ?output_status.sample_rate,
                    channels = ?output_status.channels,
                    bit_perfect = output_status.bit_perfect,
                    exclusive_pcm_verified = output_status.exclusive_pcm_verified,
                    pipewire_graph_rate = ?output_status.pipewire_graph_rate,
                    underruns = output_status.underruns,
                    playback_delay_ms = playback_delay.as_secs_f64() * 1_000.0,
                    visualizer_peak = visualizer_peak,
                    "Audio playback diagnostics"
                );
                last_diagnostic = Instant::now();
            }
            continue;
        }

        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(command) => {
                if process_queued_command(command, &mut worker, &snapshot, &mut output) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => worker.publish(&snapshot, &output),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::mem::size_of;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use tempfile::tempdir;

    use super::{
        AudioEngine, AudioOutput, Command, PendingSeek, PendingVolume, PlaybackQueueState,
        PlaybackStatus, TrackDecoder, Worker,
    };
    use crate::audio::{
        AudioBackendKind, AudioOutputState, AudioOutputStatus, PcmBlock, PcmSampleFormat,
        RepeatMode, VISUALIZER_BANDS,
    };

    struct DynamicStatusOutput {
        status: Arc<Mutex<AudioOutputStatus>>,
    }

    impl AudioOutput for DynamicStatusOutput {
        fn write(&mut self, _block: PcmBlock) -> Result<()> {
            Ok(())
        }

        fn status(&self) -> AudioOutputStatus {
            self.status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    struct CaptureOutput {
        frame_counts: Arc<Mutex<Vec<usize>>>,
        visualizer_sink: Arc<Mutex<Option<Arc<[AtomicU32; VISUALIZER_BANDS]>>>>,
        playback_delay: Duration,
    }

    impl AudioOutput for CaptureOutput {
        fn write(&mut self, block: PcmBlock) -> Result<()> {
            self.frame_counts
                .lock()
                .map_err(|_| anyhow::anyhow!("capture lock is poisoned"))?
                .push(block.frames());
            Ok(())
        }

        fn playback_delay(&self) -> Duration {
            self.playback_delay
        }

        fn set_visualizer_sink(&mut self, sink: super::super::output::VisualizerSink) -> bool {
            *self
                .visualizer_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
            true
        }
    }

    struct DropTrackingOutput(Arc<AtomicBool>);

    impl AudioOutput for DropTrackingOutput {
        fn write(&mut self, _block: PcmBlock) -> Result<()> {
            Ok(())
        }
    }

    impl Drop for DropTrackingOutput {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct BlockingShutdownOutput {
        started: std::sync::mpsc::SyncSender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
        dropped: Arc<AtomicBool>,
    }

    impl AudioOutput for BlockingShutdownOutput {
        fn write(&mut self, _block: PcmBlock) -> Result<()> {
            Ok(())
        }

        fn pause(&mut self) -> Result<()> {
            let _ = self.started.send(());
            let (released, condition) = &*self.release;
            let mut released = released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*released {
                released = condition
                    .wait(released)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            Ok(())
        }
    }

    impl Drop for BlockingShutdownOutput {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    fn write_test_wave(path: &Path, samples: [i16; 8]) -> Result<()> {
        let data_length = (samples.len() * size_of::<i16>()) as u32;
        let byte_rate = 44_100_u32 * 2 * 2;
        let mut data = Vec::with_capacity(44 + data_length as usize);

        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + data_length).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16_u32.to_le_bytes());
        data.extend_from_slice(&1_u16.to_le_bytes());
        data.extend_from_slice(&2_u16.to_le_bytes());
        data.extend_from_slice(&44_100_u32.to_le_bytes());
        data.extend_from_slice(&byte_rate.to_le_bytes());
        data.extend_from_slice(&4_u16.to_le_bytes());
        data.extend_from_slice(&16_u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&data_length.to_le_bytes());

        for sample in samples {
            data.extend_from_slice(&sample.to_le_bytes());
        }

        fs::write(path, data)?;
        Ok(())
    }

    fn write_test_wave_samples(path: &Path, samples: &[i16]) -> Result<()> {
        let data_length = std::mem::size_of_val(samples) as u32;
        let byte_rate = 44_100_u32 * 2 * 2;
        let mut data = Vec::with_capacity(44 + data_length as usize);

        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + data_length).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16_u32.to_le_bytes());
        data.extend_from_slice(&1_u16.to_le_bytes());
        data.extend_from_slice(&2_u16.to_le_bytes());
        data.extend_from_slice(&44_100_u32.to_le_bytes());
        data.extend_from_slice(&byte_rate.to_le_bytes());
        data.extend_from_slice(&4_u16.to_le_bytes());
        data.extend_from_slice(&16_u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&data_length.to_le_bytes());

        for sample in samples {
            data.extend_from_slice(&sample.to_le_bytes());
        }

        fs::write(path, data)?;
        Ok(())
    }

    fn write_test_wave_with_trailing_silence(path: &Path) -> Result<()> {
        let mut samples = Vec::with_capacity(44_100 * 4);
        for _ in 0..44_100 {
            samples.extend([8_000_i16, -8_000_i16]);
        }
        for _ in 0..44_100 {
            samples.extend([0_i16, 0_i16]);
        }
        write_test_wave_samples(path, &samples)
    }

    fn wait_until_finished(engine: &AudioEngine) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);

        loop {
            if engine.snapshot()?.status == PlaybackStatus::Finished {
                return Ok(());
            }

            if Instant::now() >= deadline {
                anyhow::bail!("Audio engine did not finish the test queue");
            }

            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn shutdown_releases_the_audio_output_and_is_idempotent() -> Result<()> {
        let output_dropped = Arc::new(AtomicBool::new(false));
        let engine = AudioEngine::new(DropTrackingOutput(Arc::clone(&output_dropped)))?;

        engine.shutdown();
        engine.shutdown();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.is_shutdown_complete() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(engine.is_shutdown_complete());
        assert!(output_dropped.load(Ordering::Acquire));

        Ok(())
    }

    #[test]
    fn shutdown_does_not_wait_for_a_blocked_audio_output() -> Result<()> {
        let (started_sender, started_receiver) = std::sync::mpsc::sync_channel(1);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let output_dropped = Arc::new(AtomicBool::new(false));
        let engine = Arc::new(AudioEngine::new(BlockingShutdownOutput {
            started: started_sender,
            release: Arc::clone(&release),
            dropped: Arc::clone(&output_dropped),
        })?);
        let shutdown_engine = Arc::clone(&engine);
        let (shutdown_sender, shutdown_receiver) = std::sync::mpsc::sync_channel(1);

        thread::spawn(move || {
            shutdown_engine.shutdown();
            let _ = shutdown_sender.send(());
        });

        let shutdown_started = started_receiver
            .recv_timeout(Duration::from_secs(2))
            .is_ok();
        let returned_without_waiting = shutdown_receiver
            .recv_timeout(Duration::from_secs(2))
            .is_ok();

        assert!(shutdown_started);
        assert!(returned_without_waiting);
        assert!(!engine.is_shutdown_complete());

        {
            let (released, condition) = &*release;
            *released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            condition.notify_all();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.is_shutdown_complete() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(engine.is_shutdown_complete());
        assert!(output_dropped.load(Ordering::Acquire));
        engine.shutdown();

        Ok(())
    }

    #[test]
    fn pending_volume_requests_coalesce_to_the_latest_value() {
        let mut pending = super::PendingVolume::default();

        assert!(pending.schedule(0.1));
        assert!(!pending.schedule(0.4));
        assert!(!pending.schedule(0.8));
        assert_eq!(pending.take(), Some(0.8));
        assert!(!pending.queued);

        assert!(pending.schedule(0.6));
        assert_eq!(pending.take(), Some(0.6));
    }

    #[test]
    fn pending_seek_requests_coalesce_to_the_latest_position() {
        let mut pending = super::PendingSeek::default();

        assert!(pending.schedule(Duration::from_secs(10)));
        assert!(!pending.schedule(Duration::from_secs(20)));
        assert!(!pending.schedule(Duration::from_secs(30)));
        assert_eq!(pending.take(), Some(Duration::from_secs(30)));
        assert!(!pending.queued);

        assert!(pending.schedule(Duration::from_secs(40)));
        assert_eq!(pending.take(), Some(Duration::from_secs(40)));
    }

    #[test]
    fn idle_engine_refreshes_async_output_state() -> Result<()> {
        let status = Arc::new(Mutex::new(AudioOutputStatus::default()));
        let engine = AudioEngine::new(DynamicStatusOutput {
            status: Arc::clone(&status),
        })?;

        {
            let mut current = status
                .lock()
                .map_err(|_| anyhow::anyhow!("output status lock is poisoned"))?;
            current.backend = AudioBackendKind::PipeWire;
            current.state = AudioOutputState::Ready;
            current.sample_rate = Some(48_000);
            current.channels = Some(2);
            current.sample_format = Some(PcmSampleFormat::F32);
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if engine.snapshot()?.output.state == AudioOutputState::Ready {
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("Idle audio engine did not publish updated output state");
            }
            thread::sleep(Duration::from_millis(10));
        }

        status
            .lock()
            .map_err(|_| anyhow::anyhow!("output status lock is poisoned"))?
            .state = AudioOutputState::Disconnected;

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if engine.snapshot()?.output.state == AudioOutputState::Disconnected {
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("Idle audio engine did not publish output disconnection");
            }
            thread::sleep(Duration::from_millis(10));
        }

        Ok(())
    }

    #[test]
    fn snapshot_reads_live_visualizer_levels_without_worker_publish() -> Result<()> {
        let visualizer_sink = Arc::new(Mutex::new(None));
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::clone(&visualizer_sink),
            playback_delay: Duration::ZERO,
        };
        let engine = AudioEngine::new(output)?;
        let sink = visualizer_sink
            .lock()
            .map_err(|_| anyhow::anyhow!("visualizer sink lock is poisoned"))?
            .clone()
            .ok_or_else(|| anyhow::anyhow!("visualizer sink was not attached"))?;

        sink[7].store(0.625_f32.to_bits(), Ordering::Relaxed);

        assert_eq!(engine.snapshot()?.visualizer_levels[7], 0.625);
        assert_eq!(engine.visualizer_levels()[7], 0.625);
        Ok(())
    }

    #[test]
    fn playback_snapshot_subtracts_hardware_output_delay() -> Result<()> {
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker.position = Duration::from_secs(4);
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::from_millis(250),
        };

        assert_eq!(
            worker.snapshot(&output).position,
            Duration::from_millis(3_750)
        );

        worker.position = Duration::from_millis(100);
        assert_eq!(worker.snapshot(&output).position, Duration::ZERO);
        Ok(())
    }

    #[test]
    fn enqueue_into_an_idle_empty_queue_selects_the_first_track() -> Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("queued.wav");
        write_test_wave(&track, [100, 200, 300, 400, 500, 600, 700, 800])?;
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };
        let engine = AudioEngine::new(output)?;

        engine.enqueue([track.clone()])?;

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let snapshot = engine.snapshot()?;
            if snapshot.current_track.as_ref() == Some(&track) {
                assert_eq!(snapshot.status, PlaybackStatus::Stopped);
                assert_eq!(snapshot.queue_index, Some(0));
                assert_eq!(snapshot.queue_len, 1);
                assert!(snapshot.can_play);
                assert!(!snapshot.can_go_next);
                assert!(!snapshot.can_go_previous);
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("Enqueuing the first track did not select it as current");
            }
            thread::sleep(Duration::from_millis(5));
        }

        engine.play()?;
        wait_until_finished(&engine)?;
        assert_eq!(engine.snapshot()?.current_track, Some(track));
        Ok(())
    }

    #[test]
    fn unique_enqueue_skips_existing_and_repeated_tracks_in_the_audio_worker() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        let third = directory.path().join("third.wav");
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };
        let engine = AudioEngine::new(output)?;

        let initial_tracks = vec![first.clone(), second.clone()];
        engine.enqueue(initial_tracks.clone())?;

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if engine.snapshot()?.queue_tracks.as_ref() == &initial_tracks {
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("Initial queue entries were not published");
            }
            thread::sleep(Duration::from_millis(5));
        }

        let expected_tracks = vec![first, second.clone(), third];
        let receiver = engine.enqueue_unique_with_result([
            second.clone(),
            expected_tracks[2].clone(),
            expected_tracks[2].clone(),
        ])?;
        let added = receiver
            .recv_timeout(Duration::from_secs(1))?
            .map_err(anyhow::Error::msg)?;

        assert_eq!(added, 1);
        let snapshot = engine.snapshot()?;
        assert_eq!(snapshot.queue_tracks.as_ref(), &expected_tracks);
        assert_eq!(snapshot.queue_len, 3);

        let duplicate_receiver = engine.enqueue_unique_with_result(expected_tracks.clone())?;
        let duplicate_count = duplicate_receiver
            .recv_timeout(Duration::from_secs(1))?
            .map_err(anyhow::Error::msg)?;

        assert_eq!(duplicate_count, 0);
        assert_eq!(engine.snapshot()?.queue_tracks.as_ref(), &expected_tracks);

        Ok(())
    }

    #[test]
    fn unique_enqueue_noop_preserves_a_removed_current_track() {
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let current = PathBuf::from("current.wav");
        let queued = PathBuf::from("queued.wav");
        worker.queue.replace(vec![current.clone(), queued.clone()]);
        worker.queue.jump_to(0);
        assert!(worker.queue.remove_index(0));
        worker.current_track = Some(current.clone());

        worker.enqueue_tracks(vec![queued.clone()], true);

        assert_eq!(worker.queue.tracks(), &[queued]);
        assert_eq!(worker.current_track, Some(current));
    }

    #[test]
    fn removing_many_tracks_preserves_unselected_queue_entries_and_current_track() {
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let tracks = [
            PathBuf::from("first.wav"),
            PathBuf::from("second.wav"),
            PathBuf::from("third.wav"),
            PathBuf::from("fourth.wav"),
        ];
        worker.queue.replace(tracks.to_vec());
        worker.queue.jump_to(2);
        worker.current_track = Some(tracks[2].clone());

        assert_eq!(
            worker.remove_tracks_from_queue(&[tracks[1].clone(), tracks[3].clone()]),
            2
        );
        assert_eq!(
            worker.queue.tracks(),
            &[tracks[0].clone(), tracks[2].clone()]
        );
        assert_eq!(worker.queue.current(), Some(tracks[2].as_path()));
        assert_eq!(worker.current_track, Some(tracks[2].clone()));
        assert_eq!(
            worker.queue_tracks.as_ref(),
            &[tracks[0].clone(), tracks[2].clone()]
        );
    }

    #[test]
    fn removing_many_tracks_advances_stopped_playback_past_a_removed_current_track() {
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let tracks = [
            PathBuf::from("first.wav"),
            PathBuf::from("second.wav"),
            PathBuf::from("third.wav"),
            PathBuf::from("fourth.wav"),
        ];
        worker.queue.replace(tracks.to_vec());
        worker.queue.jump_to(1);
        worker.current_track = Some(tracks[1].clone());

        assert_eq!(
            worker.remove_tracks_from_queue(&[tracks[0].clone(), tracks[1].clone()]),
            2
        );
        assert_eq!(
            worker.queue.tracks(),
            &[tracks[2].clone(), tracks[3].clone()]
        );
        assert_eq!(worker.queue.current(), Some(tracks[2].as_path()));
        assert_eq!(worker.current_track, Some(tracks[2].clone()));
    }

    #[test]
    fn snapshot_navigation_capabilities_follow_the_queue_after_current_removal() -> Result<()> {
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.queue.replace(vec![
            PathBuf::from("first.wav"),
            PathBuf::from("current.wav"),
        ]);
        worker.queue.jump_to(1);
        worker.current_track = Some(PathBuf::from("current.wav"));
        assert!(worker.queue.remove_index(1));

        let without_repeat = worker.snapshot(&output);
        assert_eq!(without_repeat.queue_index, None);
        assert_eq!(without_repeat.queue_len, 1);
        assert!(!without_repeat.can_go_next);
        assert!(!without_repeat.can_go_previous);

        worker.queue.set_repeat_mode(RepeatMode::All);
        let with_repeat = worker.snapshot(&output);
        assert!(with_repeat.can_go_next);
        assert!(!with_repeat.can_go_previous);

        worker.queue.replace(vec![PathBuf::from("only.wav")]);
        let single_track_repeat = worker.snapshot(&output);
        assert!(single_track_repeat.can_play);
        assert!(single_track_repeat.can_go_next);
        assert!(!single_track_repeat.can_go_previous);

        Ok(())
    }

    #[test]
    fn audio_engine_restore_queue_waits_until_the_snapshot_is_ready() -> Result<()> {
        let output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };
        let engine = AudioEngine::new(output)?;
        let tracks = vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.mp3"),
            PathBuf::from("third.ogg"),
        ];

        engine.restore_queue(PlaybackQueueState {
            tracks: tracks.clone(),
            current_index: Some(1),
            current_track: Some(PathBuf::from("second.mp3")),
            current_removed: false,
            shuffle: true,
            repeat_mode: RepeatMode::All,
            shuffle_order: vec![2, 1, 0],
            shuffle_cursor: Some(1),
            shuffle_played: vec![true, false, true],
            previous_shuffle_order: vec![0, 2, 1],
        })?;

        let snapshot = engine.snapshot()?;
        assert_eq!(snapshot.queue_tracks.as_ref(), &tracks);
        assert_eq!(snapshot.queue_cursor, Some(1));
        assert_eq!(snapshot.queue_shuffle_order.as_slice(), &[2, 1, 0]);
        assert_eq!(snapshot.queue_shuffle_cursor, Some(1));
        assert_eq!(
            snapshot.queue_shuffle_played.as_slice(),
            &[true, false, true]
        );
        assert_eq!(snapshot.queue_previous_shuffle_order.as_slice(), &[0, 2, 1]);
        assert_eq!(snapshot.current_track, Some(PathBuf::from("second.mp3")));
        assert_eq!(snapshot.status, PlaybackStatus::Stopped);
        assert!(snapshot.can_play);
        Ok(())
    }

    #[test]
    fn restores_queue_order_cursor_and_options() -> Result<()> {
        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let tracks = vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.mp3"),
            PathBuf::from("third.ogg"),
        ];

        worker.handle(
            Command::RestoreQueue(PlaybackQueueState {
                tracks: tracks.clone(),
                current_index: Some(1),
                current_track: Some(PathBuf::from("second.mp3")),
                current_removed: false,
                shuffle: true,
                repeat_mode: RepeatMode::All,
                shuffle_order: vec![2, 1, 0],
                shuffle_cursor: Some(1),
                shuffle_played: vec![true, false, true],
                previous_shuffle_order: vec![0, 2, 1],
            }),
            &mut output,
        )?;

        assert_eq!(worker.queue.tracks(), tracks.as_slice());
        assert_eq!(worker.queue.current_index(), Some(1));
        assert_eq!(worker.current_track, Some(PathBuf::from("second.mp3")));
        assert_eq!(worker.queue.shuffle_order(), &[2, 1, 0]);
        assert_eq!(worker.queue.shuffle_cursor(), Some(1));
        assert_eq!(worker.queue.shuffle_played(), &[true, false, true]);
        assert_eq!(worker.queue.previous_shuffle_order(), &[0, 2, 1]);
        assert_eq!(worker.position, Duration::ZERO);
        assert_eq!(worker.status, PlaybackStatus::Stopped);
        assert!(worker.snapshot(&output).can_play);
        assert!(worker.queue.shuffle_enabled());
        assert_eq!(worker.queue.repeat_mode(), RepeatMode::All);
        Ok(())
    }

    #[test]
    fn restores_a_current_track_removed_from_the_queue() -> Result<()> {
        let directory = tempdir()?;
        let current = directory.path().join("detached.wav");
        let next = directory.path().join("next.wav");
        write_test_wave(&current, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&next, [-100, -200, -300, -400, -500, -600, -700, -800])?;
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.handle(
            Command::RestoreQueue(PlaybackQueueState {
                tracks: vec![next.clone()],
                current_index: Some(0),
                current_track: Some(current.clone()),
                current_removed: true,
                shuffle: false,
                repeat_mode: RepeatMode::Off,
                shuffle_order: vec![0],
                shuffle_cursor: Some(0),
                shuffle_played: vec![false],
                previous_shuffle_order: Vec::new(),
            }),
            &mut output,
        )?;
        worker.open_current()?;

        assert_eq!(worker.current_track, Some(current.clone()));
        assert!(worker.snapshot(&output).can_play);
        assert!(worker.queue.current_removed());
        assert_eq!(worker.queue.advance(), Some(next.as_path()));
        Ok(())
    }

    #[test]
    fn restores_the_current_track_from_the_beginning() -> Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("resume.wav");
        let samples = vec![8_000_i16; 88_200];
        write_test_wave_samples(&track, &samples)?;
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.handle(
            Command::RestoreQueue(PlaybackQueueState {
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
            }),
            &mut output,
        )?;
        worker.open_current()?;

        assert_eq!(worker.position, Duration::ZERO);
        assert!(worker.decoder.is_some());
        Ok(())
    }

    #[test]
    fn repeat_track_advances_when_the_playing_track_was_removed_from_the_queue() -> Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("removed.wav");
        let next_track = directory.path().join("next.wav");
        write_test_wave(&track, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(
            &next_track,
            [-100, -200, -300, -400, -500, -600, -700, -800],
        )?;
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker
            .queue
            .replace(vec![track.clone(), next_track.clone()]);
        worker.queue.set_repeat_mode(RepeatMode::Track);
        worker.current_track = Some(track.clone());
        worker.decoder = Some(TrackDecoder::open(&track)?);
        worker.status = PlaybackStatus::Playing;
        assert!(worker.queue.remove_index(0));

        worker.decode_step(&mut output)?;
        worker.decode_step(&mut output)?;

        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert_eq!(worker.queue.current(), Some(next_track.as_path()));
        assert_eq!(worker.current_track, Some(next_track));
        assert!(worker.decoder.is_some());
        Ok(())
    }

    #[test]
    fn repeat_track_reopens_the_current_decoder_after_end_of_stream() -> Result<()> {
        let directory = tempdir()?;
        let track = directory.path().join("repeat.wav");
        write_test_wave(&track, [100, 200, 300, 400, 500, 600, 700, 800])?;
        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.queue.replace(vec![track.clone()]);
        worker.queue.set_repeat_mode(RepeatMode::Track);
        worker.current_track = Some(track.clone());
        worker.decoder = Some(TrackDecoder::open(&track)?);
        worker.status = PlaybackStatus::Playing;

        worker.decode_step(&mut output)?;
        worker.decode_step(&mut output)?;

        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert_eq!(worker.queue.current(), Some(track.as_path()));
        assert_eq!(worker.current_track, Some(track));
        assert!(worker.decoder.is_some());
        Ok(())
    }

    #[test]
    fn automatic_advance_can_skip_an_unopenable_entry_with_next() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let missing = directory.path().join("missing.wav");
        let last = directory.path().join("last.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&last, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker
            .queue
            .replace(vec![first, missing.clone(), last.clone()]);
        worker.refresh_queue_snapshot();
        worker.open_current()?;
        worker.status = PlaybackStatus::Playing;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.decode_step(&mut output)?;
        let error = worker
            .decode_step(&mut output)
            .expect_err("the missing next track should fail to open");
        worker.fail(error);

        assert_eq!(worker.status, PlaybackStatus::Failed);
        assert_eq!(worker.queue.current_index(), Some(1));
        assert_eq!(worker.current_track, Some(missing));

        worker.advance_manually(&mut output)?;

        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert_eq!(worker.queue.current_index(), Some(2));
        assert_eq!(worker.current_track, Some(last));
        assert!(worker.decoder.is_some());

        Ok(())
    }

    #[test]
    fn previous_can_skip_an_unopenable_queue_entry() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let missing = directory.path().join("missing.wav");
        let current = directory.path().join("current.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&current, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker
            .queue
            .replace(vec![first.clone(), missing.clone(), current.clone()]);
        worker.queue.jump_to(2);
        worker.refresh_queue_snapshot();
        worker.open_current()?;
        worker.status = PlaybackStatus::Playing;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        let error = worker
            .rewind_or_previous(&mut output)
            .expect_err("the missing previous track should fail to open");
        worker.fail(error);

        assert_eq!(worker.queue.current_index(), Some(1));
        assert_eq!(worker.current_track, Some(missing));

        worker.rewind_or_previous(&mut output)?;

        assert_eq!(worker.queue.current_index(), Some(0));
        assert_eq!(worker.current_track, Some(first));
        assert!(worker.decoder.is_some());

        Ok(())
    }

    #[test]
    fn previous_moves_to_previous_during_first_five_seconds_and_restarts_after() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&second, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker
            .queue
            .replace_at(vec![first.clone(), second.clone()], 1);
        worker.refresh_queue_snapshot();
        worker.open_current()?;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.position = Duration::from_secs(4);
        worker.rewind_or_previous(&mut output)?;
        assert_eq!(worker.current_track, Some(first.clone()));
        assert_eq!(worker.queue.current_index(), Some(0));
        assert_eq!(worker.position, Duration::ZERO);

        worker
            .queue
            .replace_at(vec![first.clone(), second.clone()], 1);
        worker.refresh_queue_snapshot();
        worker.open_current()?;
        worker.position = Duration::from_secs(5);
        worker.rewind_or_previous(&mut output)?;
        assert_eq!(worker.current_track, Some(first));
        assert_eq!(worker.queue.current_index(), Some(0));
        assert_eq!(worker.position, Duration::ZERO);

        worker
            .queue
            .replace_at(vec![directory.path().join("first.wav"), second.clone()], 1);
        worker.refresh_queue_snapshot();
        worker.open_current()?;
        worker.position = Duration::from_millis(5_001);
        worker.rewind_or_previous(&mut output)?;
        assert_eq!(worker.current_track, Some(second.clone()));
        assert_eq!(worker.queue.current_index(), Some(1));
        assert_eq!(worker.position, Duration::ZERO);

        worker.position = Duration::from_secs(6);
        worker.rewind_or_previous(&mut output)?;
        assert_eq!(worker.current_track, Some(second));
        assert_eq!(worker.queue.current_index(), Some(1));
        assert_eq!(worker.position, Duration::ZERO);

        Ok(())
    }

    #[test]
    fn previous_applies_the_trailing_silence_setting() -> Result<()> {
        let directory = tempdir()?;
        let previous = directory.path().join("previous.wav");
        let current = directory.path().join("current.wav");
        write_test_wave_with_trailing_silence(&previous)?;
        write_test_wave(&current, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker.queue.replace_at(vec![previous.clone(), current], 1);
        worker.refresh_queue_snapshot();
        worker.open_current()?;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        worker.skip_trailing_silence.store(true, Ordering::Relaxed);
        worker.rewind_or_previous(&mut output)?;

        assert_eq!(worker.current_track, Some(previous));
        assert_eq!(worker.queue.current_index(), Some(0));
        assert!(
            worker
                .duration
                .expect("previous track duration should be available")
                .abs_diff(Duration::from_millis(1_150))
                <= Duration::from_millis(1)
        );

        Ok(())
    }

    #[test]
    fn play_after_queue_finished_restarts_from_the_first_track() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&second, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker.queue.replace(vec![first.clone(), second.clone()]);
        worker.queue.jump_to(1);
        worker.current_track = Some(second);
        worker.position = Duration::from_secs(12);
        worker.duration = Some(Duration::from_secs(20));
        worker.status = PlaybackStatus::Finished;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        assert!(!worker.handle(Command::Play, &mut output)?);
        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert_eq!(worker.current_track, Some(first.clone()));
        assert_eq!(worker.queue.current(), Some(first.as_path()));
        assert_eq!(worker.queue.current_index(), Some(0));
        assert_eq!(worker.position, Duration::ZERO);
        assert!(worker.decoder.is_some());

        Ok(())
    }

    #[test]
    fn play_after_shuffle_queue_finished_uses_the_next_shuffle_cycle() -> Result<()> {
        let directory = tempdir()?;
        let tracks = (0..12)
            .map(|index| directory.path().join(format!("track-{index}.wav")))
            .collect::<Vec<_>>();
        for track in &tracks {
            write_test_wave(track, [100, -100, 200, -200, 300, -300, 400, -400])?;
        }

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker.queue.replace(tracks.clone());
        worker.queue.set_shuffle(true);
        let completed_order = worker.queue.shuffle_order().to_vec();

        let mut completed_tracks = std::collections::HashSet::new();
        if let Some(current) = worker.queue.current() {
            completed_tracks.insert(current.to_path_buf());
        }
        while let Some(path) = worker.queue.advance() {
            assert!(completed_tracks.insert(path.to_path_buf()));
        }

        let finished_track = worker
            .queue
            .current()
            .map(|path| path.to_path_buf())
            .expect("finished shuffle queue should retain its last track");
        assert_eq!(completed_tracks.len(), tracks.len());
        worker.current_track = Some(finished_track);
        worker.status = PlaybackStatus::Finished;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        assert!(!worker.handle(Command::Play, &mut output)?);
        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert!(worker.queue.shuffle_enabled());
        assert_eq!(
            worker.queue.previous_shuffle_order(),
            completed_order.as_slice()
        );
        assert_ne!(worker.queue.shuffle_order(), completed_order.as_slice());
        assert!(worker.queue.shuffle_played().iter().all(|played| !played));
        assert_eq!(worker.current_track.as_deref(), worker.queue.current());
        assert!(worker.decoder.is_some());

        Ok(())
    }

    #[test]
    fn stopping_after_queue_finished_preserves_the_current_track_for_play() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&second, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let mut worker = Worker::new(
            Arc::new(Mutex::new(PendingVolume::default())),
            Arc::new(Mutex::new(PendingSeek::default())),
        );
        worker.queue.replace(vec![first, second.clone()]);
        worker.queue.jump_to(1);
        worker.current_track = Some(second.clone());
        worker.status = PlaybackStatus::Finished;

        let mut output = CaptureOutput {
            frame_counts: Arc::new(Mutex::new(Vec::new())),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };

        assert!(!worker.handle(Command::Stop, &mut output)?);
        assert_eq!(worker.status, PlaybackStatus::Stopped);
        assert!(!worker.handle(Command::Play, &mut output)?);
        assert_eq!(worker.status, PlaybackStatus::Playing);
        assert_eq!(worker.current_track, Some(second.clone()));
        assert_eq!(worker.queue.current(), Some(second.as_path()));
        assert_eq!(worker.queue.current_index(), Some(1));

        Ok(())
    }

    #[test]
    fn plays_the_queue_contiguously_without_flushing_between_tracks() -> Result<()> {
        let directory = tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        write_test_wave(&first, [100, 200, 300, 400, 500, 600, 700, 800])?;
        write_test_wave(&second, [-100, -200, -300, -400, -500, -600, -700, -800])?;

        let frame_counts = Arc::new(Mutex::new(Vec::new()));
        let output = CaptureOutput {
            frame_counts: Arc::clone(&frame_counts),
            visualizer_sink: Arc::new(Mutex::new(None)),
            playback_delay: Duration::ZERO,
        };
        let engine = AudioEngine::new(output)?;

        engine.set_queue([first, second.clone()])?;
        engine.play()?;
        wait_until_finished(&engine)?;

        let snapshot = engine.snapshot()?;
        assert_eq!(snapshot.current_track, Some(second));
        assert_eq!(snapshot.queue_index, Some(1));
        assert_eq!(snapshot.queue_len, 2);
        assert_eq!(snapshot.status, PlaybackStatus::Finished);
        assert_eq!(
            *frame_counts
                .lock()
                .map_err(|_| anyhow::anyhow!("capture lock is poisoned"))?,
            vec![8]
        );

        Ok(())
    }
}
