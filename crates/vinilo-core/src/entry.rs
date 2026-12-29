// SPDX-License-Identifier: GPL-3.0-or-later
//! Tagged union representing a displayable library or catalog row.

use serde::{Deserialize, Serialize};

use crate::ipc::PageKind;
use crate::music::types::{Album, Artist, Playlist, Track};

/// Uniform row model used across browse, search, and detail views.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Entry {
    Song(Track),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
}

impl Entry {
    /// Catalog playback identifier if this entry is a playable song.
    pub fn catalog_id(&self) -> Option<&str> {
        match self {
            Self::Song(track) => track.catalog_id.as_deref(),
            Self::Album(_) | Self::Artist(_) | Self::Playlist(_) => None,
        }
    }

    /// Primary identifier for this entry (catalog ID preferred for songs).
    pub fn id(&self) -> &str {
        match self {
            Self::Song(track) => track.catalog_id.as_deref().unwrap_or(track.id.0.as_str()),
            Self::Album(album) => &album.id,
            Self::Artist(artist) => &artist.id,
            Self::Playlist(playlist) => &playlist.id,
        }
    }

    /// Primary display title.
    pub fn title(&self) -> &str {
        match self {
            Self::Song(track) => &track.title,
            Self::Album(album) => &album.name,
            Self::Artist(artist) => &artist.name,
            Self::Playlist(playlist) => &playlist.name,
        }
    }

    /// Secondary descriptive line formatted according to entry kind.
    pub fn subtitle(&self) -> String {
        match self {
            Self::Song(track) => join_pair(&track.artist, &track.album, " \u{2014} "),
            Self::Album(album) => join_pair(&album.artist, &album.year, " \u{00B7} "),
            Self::Artist(artist) => artist.genres.clone(),
            Self::Playlist(playlist) => playlist.curator.clone(),
        }
    }

    /// True if activating this entry opens a detail page rather than directly playing.
    pub fn opens_a_page(&self) -> bool {
        !matches!(self, Self::Song(_))
    }

    /// Destination detail page kind and entity identifier for container entries.
    pub fn page_target(&self) -> Option<(PageKind, String)> {
        match self {
            Self::Song(_) => None,
            Self::Album(album) => Some((
                if album.library {
                    PageKind::LibraryAlbum
                } else {
                    PageKind::Album
                },
                album.id.clone(),
            )),
            Self::Artist(artist) => Some((
                if artist.library {
                    PageKind::LibraryArtist
                } else {
                    PageKind::Artist
                },
                artist.id.clone(),
            )),
            Self::Playlist(playlist) => Some((
                if playlist.library {
                    PageKind::LibraryPlaylist
                } else {
                    PageKind::Playlist
                },
                playlist.id.clone(),
            )),
        }
    }
}

fn join_pair(left: &str, right: &str, sep: &str) -> String {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => String::new(),
        (false, true) => left.to_owned(),
        (true, false) => right.to_owned(),
        (false, false) => format!("{left}{sep}{right}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_pair_handles_empty_parts() {
        assert_eq!(join_pair("Artist", "Album", " — "), "Artist — Album");
        assert_eq!(join_pair("Artist", "", " — "), "Artist");
        assert_eq!(join_pair("", "Album", " — "), "Album");
        assert_eq!(join_pair("", "", " — "), "");
    }
}
