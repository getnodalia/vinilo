// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory cached library collections with case-insensitive filtering, sorting, and pagination.

use vinilo_core::entry::Entry;
use vinilo_core::ipc::View;
use vinilo_core::library_cache;
use vinilo_core::music::types::{Album, Artist, Playlist, Track};
use vinilo_core::sort::SortBy;

/// Daemon-side copy of the active provider's library collections.
#[derive(Default)]
pub struct Library {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

impl Library {
    /// Hydrate library collections from the provider-scoped disk cache.
    pub fn from_cache() -> Self {
        let cached = library_cache::load();
        Self {
            tracks: cached.songs,
            albums: cached.albums,
            artists: cached.artists,
            playlists: cached.playlists,
        }
    }

    /// True when no tracks, albums, artists, or playlists are loaded.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
    }

    /// Filter, sort, and paginate one library [`View`], returning `(window, total_before_slice)`.
    pub fn browse(
        &self,
        view: View,
        query: &str,
        offset: usize,
        limit: usize,
        sort: SortBy,
        reverse: bool,
    ) -> (Vec<Entry>, usize) {
        let needle = query.trim().to_lowercase();
        let active_sort = sort.valid_for(view);
        let invert = reverse != active_sort.descends_by_default();

        let mut rows: Vec<Entry> = match view {
            View::Songs => {
                let mut matched: Vec<&Track> = self
                    .tracks
                    .iter()
                    .filter(|t| {
                        needle.is_empty()
                            || contains_ci(&t.title, &needle)
                            || contains_ci(&t.artist, &needle)
                            || contains_ci(&t.album, &needle)
                    })
                    .collect();
                matched.sort_by(|a, b| active_sort.compare(a, b));
                matched.into_iter().cloned().map(Entry::Song).collect()
            }
            View::Albums => {
                let mut matched: Vec<&Album> = self
                    .albums
                    .iter()
                    .filter(|a| {
                        needle.is_empty()
                            || contains_ci(&a.name, &needle)
                            || contains_ci(&a.artist, &needle)
                    })
                    .collect();
                matched.sort_by(|a, b| active_sort.compare_album(a, b));
                matched.into_iter().cloned().map(Entry::Album).collect()
            }
            View::Artists => {
                let mut matched: Vec<&Artist> = self
                    .artists
                    .iter()
                    .filter(|a| needle.is_empty() || contains_ci(&a.name, &needle))
                    .collect();
                matched.sort_by(|a, b| SortBy::compare_artist(a, b));
                matched.into_iter().cloned().map(Entry::Artist).collect()
            }
            View::Playlists => {
                let mut matched: Vec<&Playlist> = self
                    .playlists
                    .iter()
                    .filter(|p| needle.is_empty() || contains_ci(&p.name, &needle))
                    .collect();
                matched.sort_by(|a, b| active_sort.compare_playlist(a, b));
                matched.into_iter().cloned().map(Entry::Playlist).collect()
            }
        };

        if invert {
            rows.reverse();
        }

        let total = rows.len();
        let take_count = if limit == 0 { usize::MAX } else { limit };
        let window = rows.into_iter().skip(offset).take(take_count).collect();
        (window, total)
    }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_lowercase().contains(needle_lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vinilo_core::music::types::TrackId;

    fn sample_track(title: &str, artist: &str, album: &str) -> Track {
        Track {
            date_added: String::new(),
            year: "2020".into(),
            favorite: false,
            in_library: true,
            library_id: Some(format!("i.{title}")),
            id: TrackId(format!("i.{title}")),
            catalog_id: Some(format!("cat.{title}")),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            duration_ms: 200_000,
            track_number: 1,
            artwork: None,
        }
    }

    fn sample_library() -> Library {
        Library {
            tracks: vec![
                sample_track("A Moment Apart", "ODESZA", "A Moment Apart"),
                sample_track("Bloom", "Radiohead", "The King of Limbs"),
                sample_track("Clockwork", "Bonobo", "Fragments"),
            ],
            ..Library::default()
        }
    }

    #[test]
    fn a_window_reports_the_total_before_it_was_windowed() {
        let lib = sample_library();
        let (rows, total) = lib.browse(View::Songs, "", 1, 1, SortBy::Title, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(total, 3);
    }

    #[test]
    fn a_zero_limit_means_the_rest_rather_than_nothing() {
        let lib = sample_library();
        let (rows, total) = lib.browse(View::Songs, "", 0, 0, SortBy::Title, false);
        assert_eq!(rows.len(), 3);
        assert_eq!(total, 3);
    }

    #[test]
    fn the_query_reaches_past_the_title() {
        let lib = sample_library();
        let (rows, total) = lib.browse(View::Songs, "odesza", 0, 10, SortBy::Title, false);
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title(), "A Moment Apart");
    }

    #[test]
    fn an_offset_past_the_end_is_empty_rather_than_a_panic() {
        let lib = sample_library();
        let (rows, total) = lib.browse(View::Songs, "", 99, 10, SortBy::Title, false);
        assert!(rows.is_empty());
        assert_eq!(total, 3);
    }
}
