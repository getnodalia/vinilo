// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure playback-queue selection, deduplication, error-ID extraction, and matching helpers.

use std::collections::HashSet;

use crate::entry::Entry;
use crate::player::protocol::Item;

const UNRESOLVABLE_MARKER: &str = "could not be resolved";
const MIN_CATALOG_ID_DIGITS: usize = 6;

/// How playback was initiated, determining shuffle-mode updates on queue creation vs jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Clicked,
    InOrder,
    Shuffled,
}

impl Start {
    /// Desired shuffle toggle: `None` preserves existing shuffle when jumping inside a loaded queue.
    pub fn mode(self, creating: bool) -> Option<bool> {
        match self {
            Self::Clicked => creating.then_some(false),
            Self::InOrder => Some(false),
            Self::Shuffled => Some(true),
        }
    }

    /// True when this start style requests shuffling/reordering the queue.
    pub fn reorders(self) -> bool {
        matches!(self, Self::Shuffled)
    }
}

/// Extract numeric catalog IDs (`>= 6` digits) listed after `"could not be resolved"` in an error message.
pub fn unresolvable_ids(detail: &str) -> Vec<String> {
    let Some(pos) = detail.find(UNRESOLVABLE_MARKER) else {
        return Vec::new();
    };
    let tail = &detail[pos + UNRESOLVABLE_MARKER.len()..];
    tail.split(|ch: char| !ch.is_ascii_digit())
        .filter(|tok| tok.len() >= MIN_CATALOG_ID_DIGITS)
        .map(str::to_owned)
        .collect()
}

/// Build a deduplicated list of live song IDs and the chosen starting ID at or after `row`.
pub fn queue_from_ids(
    visible: &[Option<String>],
    row: usize,
    dead: &HashSet<String>,
) -> (Vec<String>, Option<String>) {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut songs = Vec::new();
    for slot in visible {
        if let Some(id) = slot.as_deref()
            && !dead.contains(id)
            && seen.insert(id)
        {
            songs.push(id.to_owned());
        }
    }

    let start_id = visible
        .get(row..)
        .into_iter()
        .flatten()
        .filter_map(|slot| slot.as_deref())
        .find(|id| !dead.contains(*id))
        .map(str::to_owned);

    (songs, start_id)
}

/// Build a live playback queue and starting ID from visible [`Entry`] rows.
pub fn queue_from(
    visible: &[Entry],
    row: usize,
    dead: &HashSet<String>,
) -> (Vec<String>, Option<String>) {
    let ids: Vec<Option<String>> = visible
        .iter()
        .map(|entry| entry.catalog_id().map(str::to_owned))
        .collect();
    queue_from_ids(&ids, row, dead)
}

/// Indices into `visible` that have a live (non-dead) catalog ID.
pub fn playable_rows(visible: &[Entry], dead: &HashSet<String>) -> Vec<usize> {
    visible
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let cid = entry.catalog_id()?;
            (!dead.contains(cid)).then_some(idx)
        })
        .collect()
}

/// Order-independent multiset equality between a player queue and expected song IDs.
pub fn holds(queue: &[Item], songs: &[String]) -> bool {
    if queue.len() != songs.len() {
        return false;
    }
    let mut actual: Vec<&str> = queue
        .iter()
        .filter_map(|item| item.catalog_id.as_deref().or(item.id.as_deref()))
        .collect();
    if actual.len() != songs.len() {
        return false;
    }
    let mut expected: Vec<&str> = songs.iter().map(String::as_str).collect();
    actual.sort_unstable();
    expected.sort_unstable();
    actual == expected
}

/// Locate `start_id` inside `songs`, defaulting to index `0` when absent.
pub fn start_index(songs: &[String], start_id: Option<&String>) -> usize {
    let Some(target) = start_id else {
        return 0;
    };
    songs.iter().position(|id| id == target).unwrap_or(0)
}

/// Check index `at` first for `id` (matching `catalog_id` or `id`), falling back to a linear scan.
pub fn index_at(queue: &[Item], at: usize, id: &str) -> Option<usize> {
    let matches_id =
        |item: &Item| item.catalog_id.as_deref() == Some(id) || item.id.as_deref() == Some(id);
    if queue.get(at).is_some_and(matches_id) {
        return Some(at);
    }
    queue.iter().position(matches_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolvable_ids_parses_long_numeric_tokens_after_marker() {
        assert!(unresolvable_ids("network timeout 12345678").is_empty());
        assert_eq!(
            unresolvable_ids("mk-007: items could not be resolved: 100200300, 42, 999888777"),
            vec!["100200300", "999888777"]
        );
    }

    #[test]
    fn queue_from_ids_deduplicates_skips_dead_and_finds_start() {
        let visible = vec![
            None,
            Some("a".to_owned()),
            Some("dead".to_owned()),
            Some("b".to_owned()),
            Some("a".to_owned()),
        ];
        let dead = HashSet::from(["dead".to_owned()]);
        let (songs, start) = queue_from_ids(&visible, 2, &dead);
        assert_eq!(songs, vec!["a", "b"]);
        assert_eq!(start.as_deref(), Some("b"));
        assert_eq!(start_index(&songs, start.as_ref()), 1);
    }

    #[test]
    fn start_modes_and_reordering() {
        assert_eq!(Start::Clicked.mode(true), Some(false));
        assert_eq!(Start::Clicked.mode(false), None);
        assert_eq!(Start::InOrder.mode(false), Some(false));
        assert_eq!(Start::Shuffled.mode(false), Some(true));
        assert!(Start::Shuffled.reorders());
        assert!(!Start::Clicked.reorders());
    }
}
