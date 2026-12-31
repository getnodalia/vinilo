// SPDX-License-Identifier: GPL-3.0-or-later
//! Flattening and pagination accounting for catalog search results.

use crate::entry::Entry;
use crate::ipc::CatalogFilter;
use crate::music::client::SearchResults;

/// Page size requested per catalog search page.
pub const CATALOG_LIMIT: u32 = 25;

/// Maximum browse-category rows (artists, playlists, albums) prepended on the first `All` page.
pub const CATALOG_BROWSE_ROWS: usize = 3;

/// Convert a [`SearchResults`] page into flat [`Entry`] rows plus the pagination-governing count.
pub fn catalog_rows(
    filter: CatalogFilter,
    found: SearchResults,
    first_page: bool,
) -> (Vec<Entry>, usize) {
    match filter {
        CatalogFilter::All => {
            let paged = found.songs.len();
            let mut rows = Vec::with_capacity(
                if first_page {
                    CATALOG_BROWSE_ROWS * 3
                } else {
                    0
                } + paged,
            );
            if first_page {
                rows.extend(
                    found
                        .artists
                        .into_iter()
                        .take(CATALOG_BROWSE_ROWS)
                        .map(Entry::Artist),
                );
                rows.extend(
                    found
                        .playlists
                        .into_iter()
                        .take(CATALOG_BROWSE_ROWS)
                        .map(Entry::Playlist),
                );
                rows.extend(
                    found
                        .albums
                        .into_iter()
                        .take(CATALOG_BROWSE_ROWS)
                        .map(Entry::Album),
                );
            }
            rows.extend(found.songs.into_iter().map(Entry::Song));
            (rows, paged)
        }
        CatalogFilter::Songs => {
            let paged = found.songs.len();
            (found.songs.into_iter().map(Entry::Song).collect(), paged)
        }
        CatalogFilter::Albums => {
            let paged = found.albums.len();
            (found.albums.into_iter().map(Entry::Album).collect(), paged)
        }
        CatalogFilter::Artists => {
            let paged = found.artists.len();
            (
                found.artists.into_iter().map(Entry::Artist).collect(),
                paged,
            )
        }
        CatalogFilter::Playlists => {
            let paged = found.playlists.len();
            (
                found.playlists.into_iter().map(Entry::Playlist).collect(),
                paged,
            )
        }
    }
}
