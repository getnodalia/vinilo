// SPDX-License-Identifier: GPL-3.0-or-later
//! Sidecar event projection with seek-settling, position interpolation, and queue reconciliation.

use std::time::{Duration, Instant};

use crate::player::protocol::{Event, Item, PlaybackState, Queue, QueueChange, RepeatMode};

const SEEK_SETTLE: Duration = Duration::from_secs(3);
const SEEK_TOLERANCE_MS: u64 = 1_500;

/// Mirror of active playback state derived from sidecar or local-engine events.
#[derive(Debug, Default)]
pub struct PlayerState {
    pub state: PlaybackState,
    pub now_playing: Option<Item>,
    pub queue: Vec<Item>,
    pub queue_position: usize,
    pub position_disagrees: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    last_tick: Option<Instant>,
    seeking_to: Option<(u64, Instant)>,
}

impl PlayerState {
    /// Initialize a stopped player projection at full volume (`1.0`).
    pub fn new() -> Self {
        Self {
            volume: 1.0,
            ..Self::default()
        }
    }

    /// Apply a sidecar [`Event`]; returns `true` when MPRIS-visible state changed.
    pub fn apply(&mut self, event: &Event) -> bool {
        match event {
            Event::PlaybackState { state } => {
                self.state = *state;
                if !state.is_playing() {
                    self.last_tick = None;
                }
                true
            }
            Event::NowPlaying { item, queue } => {
                self.now_playing = item.clone();
                self.duration_ms = item.as_ref().map_or(0, |i| i.duration_ms);
                self.position_ms = 0;
                self.last_tick = Some(Instant::now());
                self.reconcile_queue(queue);
                true
            }
            Event::Position {
                position_ms,
                duration_ms,
            } => {
                if *duration_ms > 0 {
                    self.duration_ms = *duration_ms;
                }
                if let Some((target, asked_at)) = self.seeking_to {
                    if asked_at.elapsed() > SEEK_SETTLE
                        || position_ms.abs_diff(target) <= SEEK_TOLERANCE_MS
                    {
                        self.seeking_to = None;
                    } else {
                        return false;
                    }
                }
                self.position_ms = *position_ms;
                self.last_tick = Some(Instant::now());
                false
            }
            Event::Modes { shuffle, repeat } => {
                self.shuffle = *shuffle;
                self.repeat = *repeat;
                true
            }
            Event::Queue(queue) => {
                self.reconcile_queue(queue);
                true
            }
            _ => false,
        }
    }

    /// Optimistically reorder an item in the mirrored queue and re-align `queue_position`.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.queue.len() || to >= self.queue.len() {
            return false;
        }
        let moved = self.queue.remove(from);
        self.queue.insert(to, moved);
        self.queue_position =
            resolve_position(&self.queue, self.now_playing.as_ref(), self.queue_position);
        true
    }

    /// Record an optimistic seek target until the sidecar settles near `position_ms`.
    pub fn seeked_to(&mut self, position_ms: u64) {
        let now = Instant::now();
        self.position_ms = position_ms;
        self.last_tick = Some(now);
        self.seeking_to = Some((position_ms, now));
    }

    /// Current playback position extrapolated forward while playing, clamped to `duration_ms`.
    pub fn interpolated_position_ms(&self) -> u64 {
        if !self.state.is_playing() {
            return self.position_ms;
        }
        let elapsed = self
            .last_tick
            .map_or(0, |since| since.elapsed().as_millis() as u64);
        let advanced = self.position_ms.saturating_add(elapsed);
        if self.duration_ms > 0 {
            advanced.min(self.duration_ms)
        } else {
            advanced
        }
    }

    /// Normalized playback fraction in `0.0..=1.0`.
    pub fn progress(&self) -> f64 {
        if self.duration_ms == 0 {
            return 0.0;
        }
        (self.interpolated_position_ms() as f64 / self.duration_ms as f64).clamp(0.0, 1.0)
    }

    /// True if skipping forward can land on another item.
    pub fn has_next(&self) -> bool {
        self.queue_position + 1 < self.queue.len()
            || (!self.queue.is_empty() && self.repeat == RepeatMode::All)
    }

    /// True if skipping backward has a preceding item.
    pub fn has_previous(&self) -> bool {
        self.queue_position > 0
    }

    fn reconcile_queue(&mut self, queue: &Queue) {
        self.queue = queue.items.clone();
        let reported = queue.index().unwrap_or(0);
        self.queue_position = resolve_position(&self.queue, self.now_playing.as_ref(), reported);
        self.position_disagrees =
            self.queue_position != reported && queue.reason == QueueChange::Items;
    }
}

fn item_identity(item: &Item) -> Option<&str> {
    item.catalog_id.as_deref().or(item.id.as_deref())
}

fn resolve_position(queue: &[Item], current: Option<&Item>, reported: usize) -> usize {
    let Some(now) = current else {
        return reported;
    };

    if !now.occurrence_id.is_empty()
        && let Some(pos) = queue
            .iter()
            .position(|entry| entry.occurrence_id == now.occurrence_id)
    {
        return pos;
    }

    let Some(target_id) = item_identity(now) else {
        return reported;
    };

    if queue
        .get(reported)
        .and_then(item_identity)
        .is_some_and(|id| id == target_id)
    {
        return reported;
    }

    let mut best: Option<(usize, usize)> = None;
    for (idx, entry) in queue.iter().enumerate() {
        if item_identity(entry) == Some(target_id) {
            let dist = idx.abs_diff(reported);
            if best.is_none_or(|(_, best_dist)| dist < best_dist) {
                best = Some((idx, dist));
            }
        }
    }

    best.map_or(reported, |(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(id: &str, occ: &str) -> Item {
        Item {
            occurrence_id: occ.into(),
            catalog_id: Some(id.into()),
            title: id.into(),
            duration_ms: 180_000,
            ..Item::default()
        }
    }

    #[test]
    fn seek_settle_ignores_stale_positions_until_close() {
        let mut st = PlayerState::new();
        st.duration_ms = 180_000;
        st.seeked_to(90_000);
        assert!(!st.apply(&Event::Position {
            position_ms: 12_000,
            duration_ms: 180_000,
        }));
        assert_eq!(st.position_ms, 90_000);

        assert!(!st.apply(&Event::Position {
            position_ms: 90_800,
            duration_ms: 180_000,
        }));
        assert_eq!(st.position_ms, 90_800);
    }

    #[test]
    fn reconcile_prefers_occurrence_id_and_flags_items_disagreement_only() {
        let mut st = PlayerState::new();
        let a1 = sample_item("song-a", "occ:1");
        let a2 = sample_item("song-a", "occ:2");
        st.apply(&Event::NowPlaying {
            item: Some(a2.clone()),
            queue: Queue {
                reason: QueueChange::Position,
                position: 0,
                items: vec![a1.clone(), a2.clone()],
            },
        });
        assert_eq!(st.queue_position, 1);
        assert!(!st.position_disagrees);

        st.apply(&Event::Queue(Queue {
            reason: QueueChange::Items,
            position: 0,
            items: vec![a1, a2],
        }));
        assert_eq!(st.queue_position, 1);
        assert!(st.position_disagrees);
    }
}
