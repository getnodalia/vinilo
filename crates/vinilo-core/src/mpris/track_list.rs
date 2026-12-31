// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded MPRIS TrackList window projection, stable TrackId assignment, and diff planning.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::Path;

use mpris_server::{Metadata, Time, TrackId};

use crate::player::protocol::Item;

const WINDOW_LIMIT: usize = 21;
const WINDOW_RADIUS: usize = 10;

/// One exposed entry inside the bounded MPRIS TrackList window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowEntry {
    pub track_id: TrackId,
    pub queue_index: usize,
    pub source_id: String,
    pub item: Item,
}

/// Planned D-Bus TrackList signal/property update derived from reconciling two snapshots.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TrackListChange {
    None,
    Replaced {
        tracks: Vec<TrackId>,
        current: TrackId,
    },
    MetadataChanged(Vec<(TrackId, Metadata)>),
}

/// Stateful TrackList window manager preserving opaque TrackIds across queue updates.
#[derive(Debug)]
pub(crate) struct Projection {
    next_id: u64,
    entries: Vec<WindowEntry>,
    current: Option<TrackId>,
    window_ids: Vec<TrackId>,
}

impl Default for Projection {
    fn default() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
            current: None,
            window_ids: Vec::new(),
        }
    }
}

impl Projection {
    pub(crate) fn current(&self) -> Option<TrackId> {
        self.current.clone()
    }

    pub(crate) fn tracks(&self) -> Vec<TrackId> {
        self.window_ids.clone()
    }

    pub(crate) fn queue_index_for(&self, id: &TrackId) -> Option<usize> {
        self.entries
            .iter()
            .find(|entry| &entry.track_id == id)
            .map(|entry| entry.queue_index)
    }

    pub(crate) fn metadata_for(&self, ids: &[TrackId], art_path: Option<&Path>) -> Vec<Metadata> {
        let mut out = Vec::with_capacity(ids.len());
        for wanted in ids {
            if let Some(entry) = self.entries.iter().find(|e| &e.track_id == wanted) {
                let is_current = self.current.as_ref() == Some(&entry.track_id);
                let art = is_current.then_some(art_path).flatten();
                out.push(build_item_metadata(&entry.track_id, &entry.item, art));
            }
        }
        out
    }

    /// Reconcile the projection against a new queue/current snapshot and compute TrackList notifications.
    pub(crate) fn reconcile(
        &mut self,
        queue: &[Item],
        queue_position: usize,
        current_item: Option<&Item>,
        prev_art: Option<&Path>,
        next_art: Option<&Path>,
    ) -> TrackListChange {
        let prev_entries = std::mem::take(&mut self.entries);
        let prev_ids = std::mem::take(&mut self.window_ids);
        let prev_current = self.current.take();

        let mut reusable: HashMap<String, VecDeque<TrackId>> = HashMap::new();
        let mut prev_by_id: HashMap<TrackId, Item> = HashMap::new();
        for entry in prev_entries {
            if !entry.source_id.is_empty() {
                reusable
                    .entry(entry.source_id)
                    .or_default()
                    .push_back(entry.track_id.clone());
            }
            prev_by_id.insert(entry.track_id, entry.item);
        }

        let current_occ = current_item
            .map(|item| item.occurrence_id.as_str())
            .filter(|occ| !occ.is_empty());

        let anchor = current_occ
            .and_then(|occ| queue.iter().position(|item| item.occurrence_id == occ))
            .unwrap_or(queue_position);
        let range = compute_window(queue.len(), anchor);

        let mut all_ids: Vec<TrackId> = Vec::with_capacity(queue.len());
        let mut next_current: Option<TrackId> = None;

        for item in queue {
            let tid = if !item.occurrence_id.is_empty() {
                reusable
                    .get_mut(&item.occurrence_id)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| self.allocate_id())
            } else {
                self.allocate_id()
            };

            if next_current.is_none() && current_occ.is_some_and(|occ| item.occurrence_id == occ) {
                next_current = Some(tid.clone());
            }
            all_ids.push(tid);
        }

        let mut next_entries = Vec::with_capacity(range.len());
        let mut next_ids = Vec::with_capacity(range.len());
        for idx in range {
            let tid = all_ids[idx].clone();
            let item = queue[idx].clone();
            next_ids.push(tid.clone());
            next_entries.push(WindowEntry {
                track_id: tid,
                queue_index: idx,
                source_id: item.occurrence_id.clone(),
                item,
            });
        }

        self.entries = next_entries;
        self.window_ids = next_ids;
        self.current = next_current;

        if self.window_ids != prev_ids {
            return TrackListChange::Replaced {
                tracks: self.window_ids.clone(),
                current: self.current.clone().unwrap_or(TrackId::NO_TRACK),
            };
        }

        let mut changed_ids: Vec<TrackId> = Vec::new();
        let mut seen: HashSet<TrackId> = HashSet::new();
        let mut mark = |tid: &TrackId| {
            if seen.insert(tid.clone()) {
                changed_ids.push(tid.clone());
            }
        };

        for entry in &self.entries {
            if let Some(old_item) = prev_by_id.get(&entry.track_id)
                && metadata_fields_differ(old_item, &entry.item)
            {
                mark(&entry.track_id);
            }
        }

        if prev_current != self.current {
            if let Some(old_cur) = prev_current.as_ref()
                && prev_art.is_some()
            {
                mark(old_cur);
            }
            if let Some(new_cur) = self.current.as_ref()
                && next_art.is_some()
            {
                mark(new_cur);
            }
        } else if prev_art != next_art
            && let Some(cur) = self.current.as_ref()
        {
            mark(cur);
        }

        let updates: Vec<(TrackId, Metadata)> = changed_ids
            .into_iter()
            .filter_map(|tid| {
                let entry = self.entries.iter().find(|e| e.track_id == tid)?;
                let is_cur = self.current.as_ref() == Some(&entry.track_id);
                let art = is_cur.then_some(next_art).flatten();
                Some((tid.clone(), build_item_metadata(&tid, &entry.item, art)))
            })
            .collect();

        if updates.is_empty() {
            TrackListChange::None
        } else {
            TrackListChange::MetadataChanged(updates)
        }
    }

    fn allocate_id(&mut self) -> TrackId {
        let n = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let path = format!("/dev/danielmiguelt/Vinilo/tracklist/{n}");
        TrackId::try_from(path.as_str()).unwrap_or(TrackId::NO_TRACK)
    }
}

pub(crate) fn compute_window(queue_len: usize, anchor: usize) -> Range<usize> {
    if queue_len == 0 {
        return 0..0;
    }
    let width = queue_len.min(WINDOW_LIMIT);
    let clamped_anchor = anchor.min(queue_len - 1);
    let start = clamped_anchor
        .saturating_sub(WINDOW_RADIUS)
        .min(queue_len - width);
    start..(start + width)
}

fn metadata_fields_differ(a: &Item, b: &Item) -> bool {
    a.title != b.title
        || a.artist != b.artist
        || a.album != b.album
        || a.duration_ms != b.duration_ms
        || a.track_number != b.track_number
}

pub(crate) fn build_item_metadata(
    track_id: &TrackId,
    item: &Item,
    art_path: Option<&Path>,
) -> Metadata {
    let mut builder = Metadata::builder()
        .trackid(track_id.clone())
        .title(&item.title);
    if !item.artist.is_empty() {
        builder = builder.artist([item.artist.as_str()]);
    }
    if !item.album.is_empty() {
        builder = builder.album(&item.album);
    }
    if item.track_number > 0 {
        builder = builder.track_number(item.track_number as i32);
    }
    if item.duration_ms > 0 {
        builder = builder.length(Time::from_millis(item.duration_ms as i64));
    }
    if let Some(path) = art_path {
        builder = builder.art_url(format!("file://{}", path.display()));
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, occ: &str) -> Item {
        Item {
            occurrence_id: occ.into(),
            title: title.into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms: 120_000,
            track_number: 1,
            ..Item::default()
        }
    }

    #[test]
    fn window_bounds_clamp_around_anchor_within_limit() {
        assert_eq!(compute_window(0, 0), 0..0);
        assert_eq!(compute_window(5, 2), 0..5);
        assert_eq!(compute_window(50, 0), 0..21);
        assert_eq!(compute_window(50, 25), 15..36);
        assert_eq!(compute_window(50, 49), 29..50);
    }

    #[test]
    fn duplicate_items_get_distinct_stable_track_ids() {
        let mut proj = Projection::default();
        let a = item("Same", "gen:1");
        let b = item("Same", "gen:2");
        let change = proj.reconcile(&[a.clone(), b.clone()], 0, Some(&a), None, None);
        assert!(matches!(change, TrackListChange::Replaced { .. }));
        let ids = proj.tracks();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(proj.current(), Some(ids[0].clone()));

        // Moving current to second occurrence retains both TrackIds without replacing window.
        let change2 = proj.reconcile(&[a, b.clone()], 1, Some(&b), None, None);
        assert_eq!(change2, TrackListChange::None);
        assert_eq!(proj.tracks(), ids);
        assert_eq!(proj.current(), Some(ids[1].clone()));
    }
}
