use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SHUFFLE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    Track,
}

impl RepeatMode {
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::Track,
            Self::Track => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackQueue {
    tracks: Vec<PathBuf>,
    current_index: Option<usize>,
    current_removed: bool,
    shuffle: bool,
    shuffle_order: Arc<Vec<usize>>,
    shuffle_cursor: Option<usize>,
    shuffle_played: Arc<Vec<bool>>,
    previous_shuffle_order: Arc<Vec<usize>>,
    repeat_mode: RepeatMode,
}

impl PlaybackQueue {
    pub fn new(tracks: Vec<PathBuf>) -> Self {
        let mut queue = Self::default();
        queue.replace(tracks);
        queue
    }

    pub fn replace(&mut self, tracks: Vec<PathBuf>) {
        self.replace_at(tracks, 0);
    }

    pub fn replace_at(&mut self, tracks: Vec<PathBuf>, start_index: usize) {
        self.tracks = tracks;
        self.current_removed = false;
        self.shuffle_played = Arc::new(vec![false; self.tracks.len()]);
        self.previous_shuffle_order = Arc::new(Vec::new());

        if self.tracks.is_empty() {
            self.current_index = None;
            self.shuffle_order = Arc::new(Vec::new());
            self.shuffle_cursor = None;
            return;
        }

        let start_index = start_index.min(self.tracks.len() - 1);
        if self.shuffle {
            self.shuffle_order = Arc::new(generate_shuffle_order(
                self.tracks.len(),
                Some(start_index),
                &[],
            ));
            self.shuffle_cursor = Some(0);
        } else {
            self.shuffle_order = Arc::new((0..self.tracks.len()).collect());
            self.shuffle_cursor = Some(start_index);
        }
        self.current_index = Some(start_index);
    }

    pub fn restore(&mut self, state: super::PlaybackQueueState) -> Option<PathBuf> {
        let super::PlaybackQueueState {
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
        } = state;

        self.tracks = tracks;
        self.current_index = current_index.filter(|index| {
            if current_removed {
                *index <= self.tracks.len()
            } else {
                *index < self.tracks.len()
            }
        });
        self.current_removed = current_removed && self.current_index.is_some();
        self.shuffle = shuffle;
        self.repeat_mode = repeat_mode;
        self.shuffle_order = Arc::new(shuffle_order);
        self.shuffle_cursor = shuffle_cursor.filter(|index| {
            if current_removed {
                *index <= self.shuffle_order.len()
            } else {
                *index < self.shuffle_order.len()
            }
        });
        self.shuffle_played = Arc::new(shuffle_played);
        self.previous_shuffle_order = Arc::new(previous_shuffle_order);
        current_track
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle == enabled {
            return;
        }

        self.shuffle = enabled;
        if enabled {
            if self.shuffle_played.iter().all(|played| *played) {
                self.shuffle_played = Arc::new(vec![false; self.tracks.len()]);
            }
            let current = if self.current_removed {
                None
            } else {
                self.current_index
            };
            self.shuffle_order = Arc::new(generate_shuffle_order(
                self.tracks.len(),
                current,
                &self.previous_shuffle_order,
            ));
            self.shuffle_cursor = if self.current_removed {
                (!self.shuffle_order.is_empty()).then_some(0)
            } else {
                current.map(|_| 0)
            };
            if current.is_none()
                && !self.current_removed
                && let Some(position) = self.next_unplayed_position()
            {
                self.select_order_position(position);
            }
        } else {
            let current_position = if self.current_removed {
                self.current_index
            } else if let Some(index) = self.current_index {
                Some(index)
            } else {
                self.shuffle_cursor
                    .and_then(|cursor| self.shuffle_order.get(cursor).copied())
            };
            self.shuffle_order = Arc::new((0..self.tracks.len()).collect());
            self.shuffle_cursor = current_position.filter(|index| {
                if self.current_removed {
                    *index <= self.tracks.len()
                } else {
                    *index < self.tracks.len()
                }
            });
            if !self.current_removed && self.current_index.is_none() && !self.tracks.is_empty() {
                let position = self.shuffle_cursor.unwrap_or(0);
                self.current_index = Some(position);
                self.shuffle_cursor = Some(position);
            }
        }
    }

    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle
    }

    pub fn shuffle_order(&self) -> &[usize] {
        self.shuffle_order.as_slice()
    }

    pub fn shuffle_order_arc(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.shuffle_order)
    }

    pub fn shuffle_cursor(&self) -> Option<usize> {
        self.shuffle_cursor
    }

    pub fn shuffle_played(&self) -> &[bool] {
        self.shuffle_played.as_slice()
    }

    pub fn shuffle_played_arc(&self) -> Arc<Vec<bool>> {
        Arc::clone(&self.shuffle_played)
    }

    pub fn previous_shuffle_order(&self) -> &[usize] {
        self.previous_shuffle_order.as_slice()
    }

    pub fn previous_shuffle_order_arc(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.previous_shuffle_order)
    }

    pub fn can_go_previous(&self) -> bool {
        self.shuffle_cursor
            .is_some_and(|cursor| cursor > 0 && cursor < self.shuffle_order.len())
    }

    pub fn enqueue<I>(&mut self, tracks: I)
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let incoming = tracks.into_iter().collect::<Vec<_>>();
        if incoming.is_empty() {
            return;
        }

        let was_empty = self.tracks.is_empty();
        let first_new_index = self.tracks.len();
        let incoming_count = incoming.len();
        self.tracks.extend(incoming);
        Arc::make_mut(&mut self.shuffle_played).extend(std::iter::repeat_n(
            false,
            self.tracks.len() - first_new_index,
        ));

        if was_empty {
            if self.current_removed {
                self.shuffle_order = Arc::new(if self.shuffle {
                    generate_shuffle_order(self.tracks.len(), None, &self.previous_shuffle_order)
                } else {
                    (0..self.tracks.len()).collect()
                });
                self.shuffle_cursor = if self.shuffle { None } else { Some(0) };
                if self.current_index.is_none() {
                    self.current_index = Some(0);
                }
            } else if self.shuffle {
                self.shuffle_order = Arc::new(generate_shuffle_order(
                    self.tracks.len(),
                    None,
                    &self.previous_shuffle_order,
                ));
                self.current_index = self.shuffle_order.first().copied();
                self.shuffle_cursor = Some(0);
            } else {
                self.shuffle_order = Arc::new((0..self.tracks.len()).collect());
                self.current_index = Some(0);
                self.shuffle_cursor = Some(0);
            }
        } else {
            let new_order = if self.shuffle {
                generate_shuffle_order(incoming_count, None, &[])
            } else {
                (0..incoming_count).collect()
            };
            Arc::make_mut(&mut self.shuffle_order)
                .extend(new_order.into_iter().map(|index| first_new_index + index));
            if !self.current_removed && self.current_index.is_none() {
                let next_position = if self.shuffle {
                    self.next_unplayed_position()
                } else {
                    self.shuffle_cursor
                        .map_or_else(
                            || (!self.shuffle_order.is_empty()).then_some(0),
                            |cursor| (cursor + 1 < self.shuffle_order.len()).then_some(cursor + 1),
                        )
                        .or_else(|| {
                            (first_new_index < self.shuffle_order.len()).then_some(first_new_index)
                        })
                };
                if let Some(position) = next_position {
                    self.select_order_position(position);
                }
            }
        }
    }

    pub fn enqueue_unique<I>(&mut self, tracks: I) -> usize
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut known = self
            .tracks
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let incoming = tracks
            .into_iter()
            .filter(|track| known.insert(track.clone()))
            .collect::<Vec<_>>();
        let added = incoming.len();
        self.enqueue(incoming);
        added
    }

    pub fn remove_index(&mut self, index: usize) -> bool {
        if index >= self.tracks.len() {
            return false;
        }

        let old_current_index = self.current_index;
        let old_current_removed = self.current_removed;
        let removing_current = !old_current_removed && old_current_index == Some(index);
        let order_position = self
            .shuffle_order
            .iter()
            .position(|track_index| *track_index == index);

        {
            let order = Arc::make_mut(&mut self.shuffle_order);
            if let Some(position) = order_position {
                order.remove(position);
                if let Some(cursor) = self.shuffle_cursor
                    && position < cursor
                {
                    self.shuffle_cursor = cursor.checked_sub(1);
                }
            }
            for track_index in order {
                if *track_index > index {
                    *track_index -= 1;
                }
            }
        }

        {
            let previous_order = Arc::make_mut(&mut self.previous_shuffle_order);
            previous_order.retain(|track_index| *track_index != index);
            for track_index in previous_order {
                if *track_index > index {
                    *track_index -= 1;
                }
            }
        }

        self.tracks.remove(index);
        Arc::make_mut(&mut self.shuffle_played).remove(index);

        if let Some(current_index) = old_current_index {
            if removing_current {
                self.current_removed = true;
                self.current_index = Some(index.min(self.tracks.len()));
            } else if index < current_index {
                self.current_index = Some(current_index - 1);
            }
        }

        if self.tracks.is_empty() && !self.current_removed {
            self.current_index = None;
            self.shuffle_cursor = None;
        }

        true
    }

    pub fn remove_path(&mut self, path: &Path) -> usize {
        let indices = self
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(index, track)| (track.as_path() == path).then_some(index))
            .collect::<Vec<_>>();
        let removed = indices.len();

        for index in indices.into_iter().rev() {
            self.remove_index(index);
        }

        removed
    }

    pub fn get(&self, index: usize) -> Option<&Path> {
        self.tracks.get(index).map(PathBuf::as_path)
    }

    pub fn current(&self) -> Option<&Path> {
        if self.current_removed {
            return None;
        }
        self.current_index
            .and_then(|index| self.tracks.get(index))
            .map(PathBuf::as_path)
    }

    fn next_unplayed_position(&self) -> Option<usize> {
        let length = self.shuffle_order.len();
        if length == 0 {
            return None;
        }

        let start = if self.current_removed {
            self.shuffle_cursor.map_or(0, |cursor| cursor % length)
        } else {
            self.shuffle_cursor
                .map_or(0, |cursor| (cursor + 1) % length)
        };
        let scan_count = if !self.current_removed
            && self.current_index.is_some()
            && self.shuffle_cursor.is_some()
        {
            length.saturating_sub(1)
        } else {
            length
        };
        (0..scan_count)
            .map(|offset| (start + offset) % length)
            .find(|position| {
                self.shuffle_order
                    .get(*position)
                    .and_then(|index| self.shuffle_played.get(*index))
                    .is_some_and(|played| !played)
            })
    }

    pub fn peek_next(&self) -> Option<&Path> {
        let next_position = if self.shuffle {
            self.next_unplayed_position()
        } else if self.current_removed {
            self.shuffle_cursor
                .filter(|cursor| *cursor < self.shuffle_order.len())
        } else {
            self.shuffle_cursor.map_or_else(
                || (!self.shuffle_order.is_empty()).then_some(0),
                |cursor| (cursor + 1 < self.shuffle_order.len()).then_some(cursor + 1),
            )
        };
        if let Some(position) = next_position {
            return self
                .shuffle_order
                .get(position)
                .and_then(|index| self.tracks.get(*index))
                .map(PathBuf::as_path);
        }

        if self.repeat_mode == RepeatMode::All {
            return self
                .shuffle_order
                .first()
                .and_then(|index| self.tracks.get(*index))
                .map(PathBuf::as_path);
        }

        None
    }

    pub fn restart_cycle(&mut self) -> Option<&Path> {
        self.start_next_cycle()
    }

    fn start_next_cycle(&mut self) -> Option<&Path> {
        if self.tracks.is_empty() {
            return None;
        }

        if self.shuffle {
            let previous_order = self.shuffle_order.as_ref().clone();
            self.previous_shuffle_order = Arc::new(previous_order.clone());
            self.shuffle_order = Arc::new(generate_shuffle_order(
                self.tracks.len(),
                None,
                &previous_order,
            ));
        } else {
            self.shuffle_order = Arc::new((0..self.tracks.len()).collect());
        }

        self.shuffle_played = Arc::new(vec![false; self.tracks.len()]);
        self.shuffle_cursor = None;
        self.current_index = None;
        self.current_removed = false;
        self.select_order_position(0)
    }

    pub fn advance(&mut self) -> Option<&Path> {
        if !self.current_removed
            && let Some(current_index) = self.current_index
            && let Some(played) = Arc::make_mut(&mut self.shuffle_played).get_mut(current_index)
        {
            *played = true;
        }

        if !self.shuffle {
            let next_position = if self.current_removed {
                self.shuffle_cursor
                    .filter(|cursor| *cursor < self.shuffle_order.len())
            } else {
                self.shuffle_cursor.map_or_else(
                    || (!self.shuffle_order.is_empty()).then_some(0),
                    |cursor| (cursor + 1 < self.shuffle_order.len()).then_some(cursor + 1),
                )
            };
            if let Some(position) = next_position {
                return self.select_order_position(position);
            }
            if self.repeat_mode == RepeatMode::All && !self.tracks.is_empty() {
                return self.start_next_cycle();
            }
            return None;
        }

        let next_position = self.next_unplayed_position();
        if let Some(position) = next_position {
            return self.select_order_position(position);
        }

        if self.repeat_mode == RepeatMode::All && !self.tracks.is_empty() {
            return self.start_next_cycle();
        }

        None
    }

    pub fn previous(&mut self) -> Option<&Path> {
        let cursor = self.shuffle_cursor?;
        if cursor == 0 || cursor >= self.shuffle_order.len() {
            return None;
        }
        let previous_position = cursor - 1;
        if !self.current_removed
            && let Some(current_index) = self.current_index
            && let Some(played) = Arc::make_mut(&mut self.shuffle_played).get_mut(current_index)
        {
            *played = true;
        }
        self.select_order_position(previous_position)
    }

    pub fn jump_to(&mut self, index: usize) -> Option<&Path> {
        if index >= self.tracks.len() {
            return None;
        }
        if !self.current_removed
            && let Some(current_index) = self.current_index
            && let Some(played) = Arc::make_mut(&mut self.shuffle_played).get_mut(current_index)
        {
            *played = true;
        }
        let position = self
            .shuffle_order
            .iter()
            .position(|track_index| *track_index == index)?;
        self.select_order_position(position)
    }

    fn select_order_position(&mut self, position: usize) -> Option<&Path> {
        let track_index = *self.shuffle_order.get(position)?;
        self.shuffle_cursor = Some(position);
        self.current_index = Some(track_index);
        self.current_removed = false;
        self.current()
    }

    pub fn tracks(&self) -> &[PathBuf] {
        &self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        if self.current_removed {
            None
        } else {
            self.current_index
        }
    }

    pub fn cursor(&self) -> Option<usize> {
        self.current_index
    }

    pub fn current_removed(&self) -> bool {
        self.current_removed
    }

    pub fn clear_removed_current(&mut self) {
        if self.current_removed {
            self.current_removed = false;
            self.current_index = None;
        }
    }
}

fn generate_shuffle_order(
    track_count: usize,
    current_first: Option<usize>,
    previous_order: &[usize],
) -> Vec<usize> {
    if track_count < 2 {
        return (0..track_count).collect();
    }

    let mut random_state = shuffle_seed(track_count);
    let mut best_order = make_shuffle_candidate(track_count, current_first, &mut random_state);
    let mut best_score = shuffle_order_score(&best_order, previous_order);
    for _ in 0..256 {
        let candidate = make_shuffle_candidate(track_count, current_first, &mut random_state);
        if candidate.as_slice() == previous_order && track_count > 1 {
            continue;
        }

        let score = shuffle_order_score(&candidate, previous_order);
        if best_order.as_slice() == previous_order || score < best_score {
            best_score = score;
            best_order = candidate;
            if best_score == 0 {
                break;
            }
        }
    }

    if best_order.as_slice() == previous_order && best_order.len() > 1 {
        if current_first.is_none() {
            best_order.rotate_left(1);
        } else if best_order.len() > 2 {
            best_order.swap(1, 2);
        }
    }

    best_order
}

fn make_shuffle_candidate(
    track_count: usize,
    current_first: Option<usize>,
    random_state: &mut u64,
) -> Vec<usize> {
    let mut order = (0..track_count)
        .filter(|index| Some(*index) != current_first)
        .collect::<Vec<_>>();
    shuffle_indices(&mut order, random_state);
    if let Some(current_first) = current_first {
        order.insert(0, current_first);
    }
    order
}

fn shuffle_order_score(order: &[usize], previous_order: &[usize]) -> u64 {
    if previous_order.len() < 2 || order.is_empty() {
        return 0;
    }

    let mut positions = vec![usize::MAX; order.len()];
    for (position, track_index) in order.iter().copied().enumerate() {
        if let Some(slot) = positions.get_mut(track_index) {
            *slot = position;
        }
    }

    let mut score = 0_u64;
    for left in 0..previous_order.len() {
        let max_gap = previous_order.len().min(3) - 1;
        for gap in 1..=max_gap {
            let first = previous_order[left];
            let second = previous_order[(left + gap) % previous_order.len()];
            let (Some(first_position), Some(second_position)) =
                (positions.get(first), positions.get(second))
            else {
                continue;
            };
            if *first_position == usize::MAX || *second_position == usize::MAX {
                continue;
            }

            let linear_distance = first_position.abs_diff(*second_position);
            let distance = linear_distance.min(order.len() - linear_distance);
            let required_distance = gap + 1;
            if distance < required_distance {
                let weight = if gap == 1 { 8 } else { 2 };
                score += ((required_distance - distance) * weight) as u64;
            }
        }
    }

    score
}

fn shuffle_seed(track_count: usize) -> u64 {
    let counter = SHUFFLE_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64)
        ^ (track_count as u64).rotate_left(17)
        ^ counter;
    if seed == 0 {
        seed = 0xa076_1d64_78bd_642f;
    }
    seed
}

fn shuffle_indices(values: &mut [usize], state: &mut u64) {
    for upper in (1..values.len()).rev() {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        let selected = *state as usize % (upper + 1);
        values.swap(upper, selected);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{PlaybackQueue, RepeatMode, shuffle_order_score};
    use crate::audio::PlaybackQueueState;

    fn tracks() -> Vec<PathBuf> {
        ["one.flac", "two.mp3", "three.ogg"]
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    #[test]
    fn starts_at_the_first_track_and_advances_without_wrapping() {
        let mut queue = PlaybackQueue::new(tracks());

        assert_eq!(queue.current(), Some(Path::new("one.flac")));
        assert_eq!(queue.advance(), Some(Path::new("two.mp3")));
        assert_eq!(queue.advance(), Some(Path::new("three.ogg")));
        assert_eq!(queue.advance(), None);
        assert_eq!(queue.current_index(), Some(2));
    }

    #[test]
    fn replace_at_preserves_the_selected_track_and_preceding_entries() {
        let mut queue = PlaybackQueue::default();
        queue.replace_at(tracks(), 2);

        assert_eq!(queue.current_index(), Some(2));
        assert_eq!(queue.current(), Some(Path::new("three.ogg")));
        assert_eq!(queue.previous(), Some(Path::new("two.mp3")));
    }

    #[test]
    fn restore_preserves_the_saved_queue_and_shuffle_state() {
        let mut queue = PlaybackQueue::default();
        let tracks = tracks();
        assert_eq!(
            queue.restore(PlaybackQueueState {
                tracks: tracks.clone(),
                current_index: Some(1),
                current_track: Some(PathBuf::from("two.mp3")),
                current_removed: false,
                shuffle: true,
                repeat_mode: RepeatMode::All,
                shuffle_order: vec![2, 1, 0],
                shuffle_cursor: Some(1),
                shuffle_played: vec![true, false, true],
                previous_shuffle_order: vec![1, 0, 2],
            }),
            Some(PathBuf::from("two.mp3"))
        );

        assert_eq!(queue.tracks(), tracks.as_slice());
        assert_eq!(queue.current_index(), Some(1));
        assert_eq!(queue.current(), Some(Path::new("two.mp3")));
        assert_eq!(queue.shuffle_order(), &[2, 1, 0]);
        assert_eq!(queue.shuffle_cursor(), Some(1));
        assert_eq!(queue.shuffle_played(), &[true, false, true]);
        assert_eq!(queue.previous_shuffle_order(), &[1, 0, 2]);
        assert!(queue.shuffle_enabled());
        assert_eq!(queue.repeat_mode(), RepeatMode::All);
    }

    #[test]
    fn previous_moves_back_one_track() {
        let mut queue = PlaybackQueue::new(tracks());
        assert_eq!(queue.jump_to(2), Some(Path::new("three.ogg")));

        assert_eq!(queue.previous(), Some(Path::new("two.mp3")));
        assert_eq!(queue.previous(), Some(Path::new("one.flac")));
        assert_eq!(queue.previous(), None);
    }

    #[test]
    fn enqueue_initializes_an_empty_queue_and_preserves_current_track() {
        let mut queue = PlaybackQueue::default();

        queue.enqueue([PathBuf::from("first.wav")]);
        assert_eq!(queue.current(), Some(Path::new("first.wav")));

        queue.enqueue([PathBuf::from("second.wav")]);
        assert_eq!(queue.current(), Some(Path::new("first.wav")));
        assert_eq!(queue.peek_next(), Some(Path::new("second.wav")));
    }

    #[test]
    fn enqueue_unique_skips_existing_and_repeated_incoming_tracks() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.mp3"),
        ]);

        let added = queue.enqueue_unique([
            PathBuf::from("second.mp3"),
            PathBuf::from("third.ogg"),
            PathBuf::from("third.ogg"),
            PathBuf::from("first.flac"),
            PathBuf::from("fourth.wav"),
        ]);

        assert_eq!(added, 2);
        assert_eq!(
            queue.tracks(),
            &[
                PathBuf::from("first.flac"),
                PathBuf::from("second.mp3"),
                PathBuf::from("third.ogg"),
                PathBuf::from("fourth.wav"),
            ]
        );
        assert_eq!(queue.current(), Some(Path::new("first.flac")));
        assert_eq!(queue.peek_next(), Some(Path::new("second.mp3")));
    }

    #[test]
    fn enqueue_unique_preserves_duplicates_already_in_the_queue() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.mp3"),
            PathBuf::from("second.mp3"),
        ]);

        let added = queue.enqueue_unique([
            PathBuf::from("second.mp3"),
            PathBuf::from("third.ogg"),
            PathBuf::from("third.ogg"),
        ]);

        assert_eq!(added, 1);
        assert_eq!(
            queue.tracks(),
            &[
                PathBuf::from("first.flac"),
                PathBuf::from("second.mp3"),
                PathBuf::from("second.mp3"),
                PathBuf::from("third.ogg"),
            ]
        );
    }

    #[test]
    fn enqueue_preserves_the_active_shuffle_cycle_and_history() {
        let mut queue = PlaybackQueue::new(
            (0..5)
                .map(|index| PathBuf::from(format!("track-{index}.flac")))
                .collect(),
        );
        queue.set_shuffle(true);
        queue.set_repeat_mode(RepeatMode::All);
        let first_cycle = queue.shuffle_order().to_vec();

        for _ in 1..queue.len() {
            queue.advance();
        }
        queue.advance();
        let previous_history = queue.previous_shuffle_order().to_vec();
        queue.advance();
        let active_order = queue.shuffle_order().to_vec();
        let active_cursor = queue.shuffle_cursor();
        let played_before = queue.shuffle_played().to_vec();

        queue.enqueue([PathBuf::from("new-track.flac")]);

        assert_eq!(&queue.shuffle_order()[..5], active_order.as_slice());
        assert_eq!(queue.shuffle_cursor(), active_cursor);
        assert_eq!(&queue.shuffle_played()[..5], played_before.as_slice());
        assert!(!queue.shuffle_played()[5]);
        assert_eq!(queue.previous_shuffle_order(), previous_history.as_slice());
        assert_eq!(previous_history, first_cycle);
        assert_eq!(
            queue.get(queue.len() - 1),
            Some(Path::new("new-track.flac"))
        );
    }

    #[test]
    fn replace_resets_the_current_track_and_shuffle_history() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.set_shuffle(true);
        queue.set_repeat_mode(RepeatMode::All);
        for _ in 1..queue.len() {
            queue.advance();
        }
        queue.advance();
        assert!(!queue.previous_shuffle_order().is_empty());

        queue.replace(vec![PathBuf::from("replacement.wav")]);

        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.current(), Some(Path::new("replacement.wav")));
        assert!(queue.previous_shuffle_order().is_empty());
        assert!(queue.shuffle_played().iter().all(|played| !played));
    }

    #[test]
    fn exposes_entries_without_changing_the_cursor() {
        let queue = PlaybackQueue::new(tracks());

        assert_eq!(queue.get(1), Some(Path::new("two.mp3")));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.get(3), None);
    }

    #[test]
    fn shuffle_keeps_the_current_track_and_visits_each_entry_once() {
        let original = tracks();
        let mut queue = PlaybackQueue::new(original.clone());
        let current = queue.current().map(Path::to_path_buf);

        queue.set_shuffle(true);

        assert!(queue.shuffle_enabled());
        assert_eq!(queue.current(), current.as_deref());
        assert_eq!(queue.tracks(), original.as_slice());

        let mut visited = HashSet::new();
        visited.insert(queue.current().unwrap().to_path_buf());
        while let Some(path) = queue.advance() {
            visited.insert(path.to_path_buf());
        }
        assert_eq!(visited.len(), 3);
    }

    #[test]
    fn shuffle_does_not_repeat_until_every_queued_entry_has_played() {
        let tracks = (0..12)
            .map(|index| PathBuf::from(format!("track-{index}.flac")))
            .collect::<Vec<_>>();
        let mut queue = PlaybackQueue::new(tracks);
        queue.set_shuffle(true);

        let mut visited = HashSet::new();
        visited.insert(queue.current().unwrap().to_path_buf());
        while let Some(path) = queue.advance() {
            assert!(visited.insert(path.to_path_buf()));
        }

        assert_eq!(visited.len(), 12);
    }

    #[test]
    fn enqueued_tracks_play_before_the_shuffle_cycle_repeats() {
        let mut queue = PlaybackQueue::new(
            (0..6)
                .map(|index| PathBuf::from(format!("track-{index}.flac")))
                .collect(),
        );
        queue.set_shuffle(true);

        let mut visited = HashSet::new();
        visited.insert(queue.current().unwrap().to_path_buf());
        for _ in 0..2 {
            let path = queue.advance().unwrap().to_path_buf();
            assert!(visited.insert(path));
        }

        queue.enqueue([PathBuf::from("new-track.flac")]);

        while let Some(path) = queue.advance() {
            assert!(visited.insert(path.to_path_buf()));
        }

        assert_eq!(visited.len(), 7);
    }

    #[test]
    fn next_shuffle_cycle_changes_order_and_separates_previous_neighbours() {
        let mut queue = PlaybackQueue::new(
            (0..12)
                .map(|index| PathBuf::from(format!("track-{index}.flac")))
                .collect(),
        );
        queue.set_shuffle(true);
        queue.set_repeat_mode(RepeatMode::All);
        let previous_order = queue.shuffle_order().to_vec();

        for _ in 1..queue.len() {
            queue.advance();
        }
        queue.advance();

        assert_ne!(queue.shuffle_order(), previous_order.as_slice());
        assert_eq!(queue.previous_shuffle_order(), previous_order.as_slice());
        assert!(
            shuffle_order_score(queue.shuffle_order(), &previous_order)
                <= shuffle_order_score(&previous_order, &previous_order)
        );
    }

    #[test]
    fn shuffle_history_survives_toggling_shuffle_off_and_on() {
        let mut queue = PlaybackQueue::new(
            (0..8)
                .map(|index| PathBuf::from(format!("track-{index}.flac")))
                .collect(),
        );
        queue.set_shuffle(true);
        queue.set_repeat_mode(RepeatMode::All);
        for _ in 1..queue.len() {
            queue.advance();
        }
        queue.advance();
        let history = queue.previous_shuffle_order().to_vec();

        queue.set_shuffle(false);
        assert_eq!(queue.previous_shuffle_order(), history.as_slice());
        queue.set_shuffle(true);
        assert_eq!(queue.previous_shuffle_order(), history.as_slice());
    }

    #[test]
    fn enabling_shuffle_after_a_completed_sequential_cycle_starts_a_new_cycle() {
        let mut queue = PlaybackQueue::new(tracks());
        while queue.advance().is_some() {}
        assert!(queue.shuffle_played().iter().all(|played| *played));

        queue.set_shuffle(true);

        assert!(queue.shuffle_enabled());
        assert!(queue.shuffle_played().iter().all(|played| !played));
        assert_eq!(queue.current(), Some(Path::new("three.ogg")));
    }

    #[test]
    fn peek_next_does_not_return_the_current_track_as_an_unplayed_track() {
        let mut queue = PlaybackQueue::default();
        assert_eq!(
            queue.restore(PlaybackQueueState {
                tracks: tracks(),
                current_index: Some(2),
                current_track: Some(PathBuf::from("three.ogg")),
                current_removed: false,
                shuffle: true,
                repeat_mode: RepeatMode::Off,
                shuffle_order: vec![0, 1, 2],
                shuffle_cursor: Some(2),
                shuffle_played: vec![true, true, false],
                previous_shuffle_order: vec![],
            }),
            Some(PathBuf::from("three.ogg"))
        );

        assert_eq!(queue.peek_next(), None);
        assert_eq!(queue.advance(), None);
    }

    #[test]
    fn previous_does_not_make_played_tracks_repeat_before_unplayed_tracks() {
        let mut queue = PlaybackQueue::default();
        assert_eq!(
            queue.restore(PlaybackQueueState {
                tracks: tracks(),
                current_index: Some(2),
                current_track: Some(PathBuf::from("three.ogg")),
                current_removed: false,
                shuffle: true,
                repeat_mode: RepeatMode::Off,
                shuffle_order: vec![0, 1, 2],
                shuffle_cursor: Some(2),
                shuffle_played: vec![true, true, false],
                previous_shuffle_order: vec![],
            }),
            Some(PathBuf::from("three.ogg"))
        );
        queue.enqueue([PathBuf::from("new-track.flac")]);

        assert_eq!(queue.previous(), Some(Path::new("two.mp3")));
        assert_eq!(queue.advance(), Some(Path::new("new-track.flac")));
    }

    #[test]
    fn restarting_a_sequential_queue_starts_a_fresh_cycle() {
        let mut queue = PlaybackQueue::new(tracks());

        while queue.advance().is_some() {}

        assert_eq!(queue.current(), Some(Path::new("three.ogg")));
        assert!(queue.shuffle_played().iter().all(|played| *played));

        assert_eq!(queue.restart_cycle(), Some(Path::new("one.flac")));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.shuffle_cursor(), Some(0));
        assert!(queue.shuffle_played().iter().all(|played| !played));
        assert_eq!(queue.advance(), Some(Path::new("two.mp3")));
    }

    #[test]
    fn restarting_a_shuffle_queue_uses_the_next_shuffle_cycle() {
        let tracks = (0..12)
            .map(|index| PathBuf::from(format!("track-{index}.flac")))
            .collect::<Vec<_>>();
        let mut queue = PlaybackQueue::new(tracks);
        queue.set_shuffle(true);
        let completed_order = queue.shuffle_order().to_vec();

        let mut completed_tracks = HashSet::new();
        if let Some(current) = queue.current() {
            completed_tracks.insert(current.to_path_buf());
        }
        while let Some(path) = queue.advance() {
            assert!(completed_tracks.insert(path.to_path_buf()));
        }

        assert_eq!(completed_tracks.len(), queue.len());
        assert!(queue.shuffle_played().iter().all(|played| *played));

        let first = queue
            .restart_cycle()
            .expect("queue should restart")
            .to_path_buf();

        assert_eq!(queue.previous_shuffle_order(), completed_order.as_slice());
        assert_ne!(queue.shuffle_order(), completed_order.as_slice());
        assert_eq!(queue.get(queue.shuffle_order()[0]), Some(first.as_path()));
        assert!(queue.shuffle_played().iter().all(|played| !played));

        let mut next_cycle_tracks = HashSet::new();
        next_cycle_tracks.insert(first);
        while let Some(path) = queue.advance() {
            assert!(next_cycle_tracks.insert(path.to_path_buf()));
        }
        assert_eq!(next_cycle_tracks.len(), queue.len());
    }

    #[test]
    fn repeat_wraps_to_the_first_track() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.jump_to(2);
        queue.set_repeat_mode(RepeatMode::All);

        assert_eq!(queue.repeat_mode(), RepeatMode::All);
        assert_eq!(queue.peek_next(), Some(Path::new("one.flac")));
        assert_eq!(queue.advance(), Some(Path::new("one.flac")));
    }

    #[test]
    fn repeat_keeps_a_single_track_playable() {
        let mut queue = PlaybackQueue::new(vec![PathBuf::from("only.flac")]);
        queue.set_repeat_mode(RepeatMode::All);

        assert_eq!(queue.peek_next(), Some(Path::new("only.flac")));
        assert_eq!(queue.advance(), Some(Path::new("only.flac")));
    }

    #[test]
    fn repeat_track_does_not_change_the_manual_next_target() {
        let mut queue = PlaybackQueue::new(tracks());
        let current = Path::new("three.ogg");
        queue.jump_to(2);
        queue.set_repeat_mode(RepeatMode::Track);

        assert_eq!(queue.repeat_mode(), RepeatMode::Track);
        assert_eq!(queue.current(), Some(current));
        assert_eq!(queue.peek_next(), None);
        assert_eq!(queue.advance(), None);
        assert_eq!(queue.current(), Some(current));
    }

    #[test]
    fn repeat_mode_cycles_off_all_track_off() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::Track);
        assert_eq!(RepeatMode::Track.next(), RepeatMode::Off);
    }

    #[test]
    fn removes_only_the_selected_queue_entry_when_paths_are_duplicated() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("one.flac"),
            PathBuf::from("two.mp3"),
            PathBuf::from("two.mp3"),
            PathBuf::from("three.ogg"),
        ]);

        assert!(queue.remove_index(1));
        assert_eq!(
            queue.tracks(),
            &[
                PathBuf::from("one.flac"),
                PathBuf::from("two.mp3"),
                PathBuf::from("three.ogg"),
            ]
        );
        assert!(!queue.remove_index(9));
    }

    #[test]
    fn removing_an_entry_before_the_current_queue_entry_updates_its_index() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.jump_to(2);

        assert!(queue.remove_index(0));
        assert_eq!(queue.current(), Some(Path::new("three.ogg")));
        assert_eq!(queue.current_index(), Some(1));
    }

    #[test]
    fn enqueue_selects_new_unplayed_track_after_a_removed_finished_current() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.flac"),
        ]);
        queue.set_shuffle(true);
        while queue.advance().is_some() {}

        let current_index = queue.current_index().unwrap();
        assert!(queue.remove_index(current_index));
        assert_eq!(queue.advance(), None);
        queue.clear_removed_current();

        queue.enqueue([PathBuf::from("new-track.flac")]);

        assert_eq!(queue.current(), Some(Path::new("new-track.flac")));
        assert!(queue.shuffle_played()[0]);
        assert!(!queue.shuffle_played()[1]);
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn removing_a_shuffle_current_keeps_previous_and_next_navigation() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.set_shuffle(true);
        let next_to_play = queue.shuffle_order()[1];
        queue.jump_to(next_to_play);
        let current_index = queue.current_index().unwrap();
        let cursor = queue.shuffle_cursor().unwrap();
        let previous_index = queue.shuffle_order()[cursor - 1];
        let next_index = queue.shuffle_order()[cursor + 1];
        let expected_previous = queue.get(previous_index).unwrap().to_path_buf();
        let expected_next = queue.get(next_index).unwrap().to_path_buf();

        assert!(queue.remove_index(current_index));

        assert_eq!(queue.shuffle_cursor(), Some(cursor));
        assert!(queue.can_go_previous());
        assert_eq!(queue.previous(), Some(expected_previous.as_path()));
        assert_eq!(queue.current(), Some(expected_previous.as_path()));
        assert_eq!(queue.advance(), Some(expected_next.as_path()));
    }

    #[test]
    fn removing_the_current_entry_keeps_the_next_entry_as_the_next_target() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.jump_to(1);

        assert!(queue.remove_index(1));
        assert_eq!(queue.current(), None);
        assert_eq!(queue.advance(), Some(Path::new("three.ogg")));
    }

    #[test]
    fn removing_the_last_current_entry_disables_previous_navigation() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.flac"),
        ]);
        queue.jump_to(1);

        assert!(queue.remove_index(1));
        assert_eq!(queue.shuffle_cursor(), Some(1));
        assert!(!queue.can_go_previous());
        assert_eq!(queue.previous(), None);
        assert_eq!(queue.current(), None);
    }

    #[test]
    fn removing_a_track_before_the_current_track_preserves_the_current_track() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.jump_to(2);

        assert_eq!(queue.remove_path(Path::new("one.flac")), 1);
        assert_eq!(queue.current(), Some(Path::new("three.ogg")));
        assert_eq!(queue.current_index(), Some(1));
    }

    #[test]
    fn removing_the_current_track_keeps_playback_and_advances_to_the_next_track() {
        let mut queue = PlaybackQueue::new(tracks());
        queue.jump_to(1);

        assert_eq!(queue.remove_path(Path::new("two.mp3")), 1);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_index(), None);
        assert_eq!(queue.advance(), Some(Path::new("three.ogg")));
    }

    #[test]
    fn removing_the_current_track_preserves_the_following_shuffle_order() {
        let original = tracks();
        let mut queue = PlaybackQueue::new(original);
        queue.set_shuffle(true);
        let current_index = queue.cursor().unwrap();
        let current_order_position = queue.shuffle_cursor().unwrap();
        let next_index = queue.shuffle_order()[current_order_position + 1];
        let expected_next = queue.get(next_index).unwrap().to_path_buf();

        assert!(queue.remove_index(current_index));
        assert_eq!(queue.advance(), Some(expected_next.as_path()));
    }

    #[test]
    fn enqueue_after_a_removed_end_track_selects_the_new_entry() {
        let mut queue = PlaybackQueue::new(vec![
            PathBuf::from("first.flac"),
            PathBuf::from("second.flac"),
        ]);
        queue.jump_to(1);
        assert!(queue.remove_index(1));
        assert_eq!(queue.advance(), None);
        queue.clear_removed_current();

        queue.enqueue([PathBuf::from("new-track.flac")]);

        assert_eq!(queue.current(), Some(Path::new("new-track.flac")));
    }

    #[test]
    fn enqueue_after_removing_the_only_current_track_can_advance() {
        let mut queue = PlaybackQueue::new(vec![PathBuf::from("one.flac")]);
        assert_eq!(queue.remove_path(Path::new("one.flac")), 1);

        queue.enqueue([PathBuf::from("two.mp3")]);

        assert_eq!(queue.advance(), Some(Path::new("two.mp3")));
    }

    #[test]
    fn removing_all_tracks_leaves_the_queue_empty() {
        let mut queue = PlaybackQueue::new(tracks());

        assert_eq!(queue.remove_path(Path::new("one.flac")), 1);
        assert_eq!(queue.remove_path(Path::new("two.mp3")), 1);
        assert_eq!(queue.remove_path(Path::new("three.ogg")), 1);
        assert!(queue.is_empty());
        assert_eq!(queue.current(), None);
    }
}
