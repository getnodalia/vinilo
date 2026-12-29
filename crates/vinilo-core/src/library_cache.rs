// SPDX-License-Identifier: GPL-3.0-or-later
//! Provider-scoped library disk cache with legacy migration, placeholder scrubbing, and compatibility checks.

use std::fs;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::music::types::{Album, Artist, Playlist, Track};
use crate::paths;
use crate::provider::{self, Provider};
use crate::streams::{self, StreamHit};

const SCHEMA_VERSION: u32 = 1;

/// Deserialized snapshot of a provider's cached library collections.
#[derive(Debug, Default, Deserialize)]
pub struct Library {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub songs: Vec<Track>,
    #[serde(default)]
    pub albums: Vec<Album>,
    #[serde(default)]
    pub artists: Vec<Artist>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
}

#[derive(Serialize)]
struct LibraryWriteView<'a> {
    version: u32,
    provider: &'a str,
    songs: &'a [Track],
    albums: &'a [Album],
    artists: &'a [Artist],
    playlists: &'a [Playlist],
}

impl Library {
    /// True when all four library collections are empty.
    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
    }

    /// Construct a version-1 library snapshot from in-memory collections.
    pub fn from_parts(
        songs: Vec<Track>,
        albums: Vec<Album>,
        artists: Vec<Artist>,
        playlists: Vec<Playlist>,
    ) -> Self {
        Self {
            version: SCHEMA_VERSION,
            provider: String::new(),
            songs,
            albums,
            artists,
            playlists,
        }
    }
}

fn stem_from_stream_prefix(id: &str) -> Option<&'static str> {
    if id.starts_with("sp:") {
        Some("spotify")
    } else if id.starts_with("yt:") {
        Some("youtube-music")
    } else if id.starts_with("td:") {
        Some("tidal")
    } else {
        None
    }
}

fn infer_foreign_stem(cache: &Library) -> Option<&'static str> {
    if let Some(stem) = Provider::parse(&cache.provider).and_then(Provider::cache_stem) {
        return Some(stem);
    }
    for track in &cache.songs {
        if let Some(stem) = track
            .catalog_id
            .as_deref()
            .and_then(stem_from_stream_prefix)
            .or_else(|| stem_from_stream_prefix(&track.id.0))
        {
            return Some(stem);
        }
    }
    for album in &cache.albums {
        if let Some(stem) = stem_from_stream_prefix(&album.id) {
            return Some(stem);
        }
    }
    for playlist in &cache.playlists {
        if let Some(stem) = stem_from_stream_prefix(&playlist.id) {
            return Some(stem);
        }
    }
    None
}

fn contains_stream_ids(cache: &Library) -> bool {
    let song_hit = cache.songs.iter().any(|t| {
        t.catalog_id.as_deref().is_some_and(StreamHit::is_stream_id)
            || StreamHit::is_stream_id(&t.id.0)
    });
    if song_hit {
        return true;
    }
    cache.albums.iter().any(|a| StreamHit::is_stream_id(&a.id))
        || cache
            .playlists
            .iter()
            .any(|p| StreamHit::is_stream_id(&p.id))
}

fn migrate_legacy_library_file() {
    let Some(legacy_path) = paths::legacy_cache_file("library") else {
        return;
    };
    let Ok(raw) = fs::read_to_string(&legacy_path) else {
        return;
    };
    let Ok(parsed) = serde_json::from_str::<Library>(&raw) else {
        return;
    };
    if parsed.version != SCHEMA_VERSION || parsed.is_empty() {
        return;
    }
    let Some(stem) = infer_foreign_stem(&parsed) else {
        return;
    };
    let Some(cache_dir) = paths::cache_dir() else {
        return;
    };
    let target = cache_dir.join(format!("library-{stem}.json"));
    if !target.exists() {
        let _ = fs::rename(&legacy_path, &target);
    }
}

fn scrub_placeholders(cache: &mut Library) {
    cache
        .songs
        .retain(|track| !streams::track_title_is_placeholder(track));
    cache
        .albums
        .retain(|album| !streams::title_is_raw_id(&album.id, &album.name));
    cache
        .artists
        .retain(|artist| !streams::title_is_raw_id(&artist.id, &artist.name));
    cache
        .playlists
        .retain(|playlist| !streams::title_is_raw_id(&playlist.id, &playlist.name));
}

fn compatible_with_active_source(cache: &Library) -> bool {
    let active = provider::load().unwrap_or_default();
    let stamped = Provider::parse(&cache.provider);
    let has_streams = contains_stream_ids(cache);

    match active {
        Provider::AppleMusic => stamped.is_none_or(|p| p == Provider::AppleMusic) && !has_streams,
        Provider::Local => false,
        Provider::Spotify | Provider::YoutubeMusic | Provider::Tidal => {
            stamped == Some(active) || (stamped.is_none() && has_streams)
        }
    }
}

/// Load the cached library for the active provider, migrating legacy files and dropping stale entries.
pub fn load() -> Library {
    migrate_legacy_library_file();

    let Some(path) = paths::cache_file("library") else {
        return Library::default();
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return Library::default();
    };
    let Ok(mut cache) = serde_json::from_str::<Library>(&raw) else {
        return Library::default();
    };
    if cache.version != SCHEMA_VERSION {
        return Library::default();
    }

    scrub_placeholders(&mut cache);
    if cache.is_empty() || !compatible_with_active_source(&cache) {
        return Library::default();
    }
    cache
}

/// Persist the library collections for the active provider unless all collections are empty.
pub fn save(songs: &[Track], albums: &[Album], artists: &[Artist], playlists: &[Playlist]) {
    if songs.is_empty() && albums.is_empty() && artists.is_empty() && playlists.is_empty() {
        return;
    }
    let Some(path) = paths::cache_file("library") else {
        return;
    };
    let started = Instant::now();
    let active = provider::load().unwrap_or_default();
    let view = LibraryWriteView {
        version: SCHEMA_VERSION,
        provider: active.as_str(),
        songs,
        albums,
        artists,
        playlists,
    };

    let encoded = match serde_json::to_vec(&view) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::debug!(error = %err, "failed to serialize library cache");
            return;
        }
    };

    if let Some(dir) = path.parent()
        && let Err(err) = fs::create_dir_all(dir)
    {
        tracing::debug!(error = %err, dir = %dir.display(), "failed to create library cache dir");
        return;
    }

    match fs::write(&path, &encoded) {
        Ok(()) => tracing::debug!(
            bytes = encoded.len(),
            elapsed_ms = started.elapsed().as_millis(),
            path = %path.display(),
            "saved library cache"
        ),
        Err(err) => {
            tracing::debug!(error = %err, path = %path.display(), "failed to write library cache")
        }
    }
}

/// Remove the cached library file for the active provider.
pub fn clear() {
    if let Some(path) = paths::cache_file("library") {
        let _ = fs::remove_file(path);
    }
}
