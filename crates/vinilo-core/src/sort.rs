// SPDX-License-Identifier: GPL-3.0-or-later
//! Library view sort modes, view capability tables, and deterministic comparators.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::i18n::{Key, t};
use crate::ipc::View;
use crate::music::types::{Album, Artist, Playlist, Track};

const SONGS_SORTS: &[SortBy] = &[SortBy::Title, SortBy::Artist, SortBy::Album, SortBy::Year];
const ALBUMS_SORTS: &[SortBy] = &[SortBy::Title, SortBy::Artist, SortBy::Year, SortBy::Added];
const PLAYLISTS_SORTS: &[SortBy] = &[SortBy::Title, SortBy::Added, SortBy::Updated];
const ARTISTS_SORTS: &[SortBy] = &[SortBy::Title];

/// Available sort criteria for library views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortBy {
    #[default]
    Title,
    Artist,
    Album,
    Year,
    Added,
    Updated,
}

impl SortBy {
    /// Supported sort options for `view` in display order.
    pub fn for_view(view: View) -> &'static [Self] {
        match view {
            View::Songs => SONGS_SORTS,
            View::Albums => ALBUMS_SORTS,
            View::Playlists => PLAYLISTS_SORTS,
            View::Artists => ARTISTS_SORTS,
        }
    }

    /// Return `self` if allowed in `view`, otherwise the default sort for `view`.
    pub fn valid_for(self, view: View) -> Self {
        let allowed = Self::for_view(view);
        if allowed.contains(&self) {
            self
        } else {
            allowed.first().copied().unwrap_or(Self::Title)
        }
    }

    /// Localized UI label for this sort criterion.
    pub fn label(self) -> &'static str {
        let key = match self {
            Self::Title => Key::SortTitle,
            Self::Artist => Key::SortArtist,
            Self::Album => Key::SortAlbum,
            Self::Year => Key::SortYear,
            Self::Added => Key::SortAdded,
            Self::Updated => Key::SortUpdated,
        };
        t(key)
    }

    /// Stable wire and settings identifier.
    pub fn id(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Year => "year",
            Self::Added => "added",
            Self::Updated => "updated",
        }
    }

    /// Parse an exact sort identifier, defaulting to [`Self::Title`] on unrecognized input.
    pub fn parse(s: &str) -> Self {
        match s {
            "artist" => Self::Artist,
            "album" => Self::Album,
            "year" => Self::Year,
            "added" => Self::Added,
            "updated" => Self::Updated,
            _ => Self::Title,
        }
    }

    /// True when the natural user-facing order for this field is newest-first.
    pub fn descends_by_default(self) -> bool {
        matches!(self, Self::Year | Self::Added | Self::Updated)
    }

    /// Ascending track comparator with deterministic title tie-breaking.
    pub fn compare(self, a: &Track, b: &Track) -> Ordering {
        match self {
            Self::Artist => {
                cmp_folded(&a.artist, &b.artist).then_with(|| cmp_folded(&a.title, &b.title))
            }
            Self::Album => cmp_folded(&a.album, &b.album)
                .then_with(|| a.track_number.cmp(&b.track_number))
                .then_with(|| cmp_folded(&a.title, &b.title)),
            Self::Year => a
                .year
                .cmp(&b.year)
                .then_with(|| cmp_folded(&a.title, &b.title)),
            Self::Title | Self::Added | Self::Updated => cmp_folded(&a.title, &b.title),
        }
    }

    /// Ascending album comparator with deterministic name tie-breaking.
    pub fn compare_album(self, a: &Album, b: &Album) -> Ordering {
        match self {
            Self::Artist => {
                cmp_folded(&a.artist, &b.artist).then_with(|| cmp_folded(&a.name, &b.name))
            }
            Self::Year => a
                .year
                .cmp(&b.year)
                .then_with(|| cmp_folded(&a.name, &b.name)),
            Self::Added => a
                .date_added
                .cmp(&b.date_added)
                .then_with(|| cmp_folded(&a.name, &b.name)),
            Self::Title | Self::Album | Self::Updated => cmp_folded(&a.name, &b.name),
        }
    }

    /// Ascending playlist comparator with deterministic name tie-breaking.
    pub fn compare_playlist(self, a: &Playlist, b: &Playlist) -> Ordering {
        match self {
            Self::Added => a
                .date_added
                .cmp(&b.date_added)
                .then_with(|| cmp_folded(&a.name, &b.name)),
            Self::Updated => a
                .last_modified
                .cmp(&b.last_modified)
                .then_with(|| cmp_folded(&a.name, &b.name)),
            Self::Title | Self::Artist | Self::Album | Self::Year => cmp_folded(&a.name, &b.name),
        }
    }

    /// Ascending case-folded artist name comparator.
    pub fn compare_artist(a: &Artist, b: &Artist) -> Ordering {
        cmp_folded(&a.name, &b.name)
    }
}

fn cmp_folded(left: &str, right: &str) -> Ordering {
    left.to_lowercase().cmp(&right.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_id_and_view_validation() {
        for sort in [
            SortBy::Title,
            SortBy::Artist,
            SortBy::Album,
            SortBy::Year,
            SortBy::Added,
            SortBy::Updated,
        ] {
            assert_eq!(SortBy::parse(sort.id()), sort);
        }
        assert_eq!(SortBy::parse("nope"), SortBy::Title);
        assert_eq!(SortBy::Updated.valid_for(View::Artists), SortBy::Title);
        assert_eq!(SortBy::Added.valid_for(View::Albums), SortBy::Added);
        assert!(SortBy::Year.descends_by_default());
        assert!(!SortBy::Title.descends_by_default());
    }
}
