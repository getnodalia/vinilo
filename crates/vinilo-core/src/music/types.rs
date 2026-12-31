// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain media models and Apple Music API wire resource decoders.

use std::fmt;

use serde::{Deserialize, Serialize};

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Opaque track resource identifier (library `i.*` id or catalog id).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TrackId(pub String);

impl fmt::Display for TrackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Format milliseconds as `M:SS` or `H:MM:SS` when at least one hour long.
pub fn format_duration(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Artwork URL template with deterministic FNV-1a cache keying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Artwork {
    template: String,
}

impl Artwork {
    /// Wrap a raw or templated artwork URL.
    pub fn new(template: impl Into<String>) -> Self {
        Self {
            template: template.into(),
        }
    }

    /// Expand `{w}`, `{h}`, `{f}`, and `{c}` placeholders for square `size` pixels.
    pub fn url(&self, size: u32) -> String {
        let dim = size.to_string();
        self.template
            .replace("{w}", &dim)
            .replace("{h}", &dim)
            .replace("{f}", "jpg")
            .replace("{c}", "bb")
    }

    /// Size-independent 16-char lowercase hex FNV-1a digest of the URL template.
    pub fn cache_key(&self) -> String {
        let mut hash = FNV1A_OFFSET_BASIS;
        for &byte in self.template.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV1A_PRIME);
        }
        format!("{hash:016x}")
    }
}

/// Normalized track entity shared across daemon, IPC, cache, and UI layers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub date_added: String,
    pub year: String,
    pub favorite: bool,
    pub in_library: bool,
    pub library_id: Option<String>,
    pub id: TrackId,
    pub catalog_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    pub track_number: u32,
    pub artwork: Option<Artwork>,
}

impl Track {
    /// True when a streamable catalog/source identifier is present.
    pub fn playable(&self) -> bool {
        self.catalog_id.is_some()
    }

    /// Human-readable duration string (`M:SS` or `H:MM:SS`).
    pub fn duration_label(&self) -> String {
        format_duration(self.duration_ms)
    }
}

/// Normalized album entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub date_added: String,
    pub name: String,
    pub artist: String,
    pub artwork: Option<Artwork>,
    pub year: String,
    pub track_count: u32,
    pub library: bool,
}

/// Normalized playlist entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub date_added: String,
    pub last_modified: String,
    pub name: String,
    pub curator: String,
    pub description: String,
    pub artwork: Option<Artwork>,
    pub library: bool,
}

/// Normalized artist entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub artwork: Option<Artwork>,
    pub genres: String,
    pub library: bool,
}

// ---------------------------------------------------------------------------
// Crate-internal Apple Music JSON wire shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct Response<T> {
    #[serde(default = "Vec::new")]
    pub data: Vec<T>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Resource<A> {
    pub id: String,
    #[serde(default)]
    pub attributes: Option<A>,
    #[serde(default)]
    pub relationships: Option<ResourceRelationships>,
}

impl<A> Resource<A> {
    pub(crate) fn library_membership(&self) -> Option<bool> {
        let lib = self.relationships.as_ref()?.library.as_ref()?;
        Some(!lib.data.is_empty())
    }

    pub(crate) fn library_id(&self) -> Option<String> {
        self.relationships
            .as_ref()?
            .library
            .as_ref()?
            .data
            .first()
            .map(|r| r.id.clone())
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ResourceRelationships {
    #[serde(default)]
    pub library: Option<RelationshipData>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RelationshipData {
    #[serde(default)]
    pub data: Vec<RelationshipRef>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RelationshipRef {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SongContainers {
    #[serde(default)]
    pub relationships: Option<ContainerRelationships>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ContainerRelationships {
    #[serde(default)]
    pub albums: Option<RelationshipData>,
    #[serde(default)]
    pub artists: Option<RelationshipData>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AlbumResource {
    pub id: String,
    #[serde(default)]
    pub attributes: Option<AlbumAttributes>,
    #[serde(default)]
    pub relationships: Option<AlbumRelationships>,
}

impl AlbumResource {
    pub(crate) fn into_album(self) -> Resource<AlbumAttributes> {
        Resource {
            id: self.id,
            attributes: self.attributes,
            relationships: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AlbumRelationships {
    #[serde(default)]
    pub tracks: Option<Response<Resource<SongAttributes>>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ArtistResource {
    pub id: String,
    #[serde(default)]
    pub attributes: Option<ArtistAttributes>,
    #[serde(default)]
    pub relationships: Option<ArtistRelationships>,
}

impl ArtistResource {
    pub(crate) fn into_artist(self) -> Resource<ArtistAttributes> {
        Resource {
            id: self.id,
            attributes: self.attributes,
            relationships: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ArtistRelationships {
    #[serde(default)]
    pub albums: Option<Response<Resource<AlbumAttributes>>>,
    #[serde(default)]
    pub catalog: Option<Response<Resource<ArtistAttributes>>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LibraryArtistResource {
    pub id: String,
    #[serde(default)]
    pub attributes: Option<ArtistAttributes>,
    #[serde(default)]
    pub relationships: Option<LibraryArtistRelationships>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct LibraryArtistRelationships {
    #[serde(default)]
    pub catalog: Option<Response<Resource<ArtistAttributes>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SongAttributes {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub date_added: String,
    #[serde(default)]
    pub release_date: String,
    #[serde(default)]
    pub artist_name: String,
    #[serde(default)]
    pub album_name: String,
    #[serde(default)]
    pub duration_in_millis: u64,
    #[serde(default)]
    pub track_number: u32,
    #[serde(default)]
    pub artwork: Option<ArtworkAttributes>,
    #[serde(default)]
    pub play_params: Option<PlayParams>,
    #[serde(default)]
    pub in_favorites: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlayParams {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub is_library: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AlbumAttributes {
    #[serde(default)]
    pub date_added: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub artist_name: String,
    #[serde(default)]
    pub artwork: Option<ArtworkAttributes>,
    #[serde(default)]
    pub release_date: String,
    #[serde(default)]
    pub track_count: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArtistAttributes {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub artwork: Option<ArtworkAttributes>,
    #[serde(default)]
    pub genre_names: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlaylistAttributes {
    #[serde(default)]
    pub date_added: String,
    #[serde(default)]
    pub last_modified_date: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub curator_name: String,
    #[serde(default)]
    pub artwork: Option<ArtworkAttributes>,
    #[serde(default)]
    pub description: Option<DescriptionAttribute>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DescriptionAttribute {
    #[serde(default)]
    pub standard: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ArtworkAttributes {
    #[serde(default)]
    pub url: String,
}

fn non_empty_artwork(raw: Option<ArtworkAttributes>) -> Option<Artwork> {
    let url = raw?.url;
    (!url.is_empty()).then(|| Artwork::new(url))
}

fn release_year(date: &str) -> String {
    date.chars().take(4).collect()
}

impl From<Resource<SongAttributes>> for Track {
    fn from(res: Resource<SongAttributes>) -> Self {
        let in_library = res.library_membership().unwrap_or(false);
        let library_id = res.library_id();
        let attrs = res.attributes.unwrap_or_default();

        let catalog_id = attrs.play_params.and_then(|params| {
            if let Some(cid) = params.catalog_id {
                Some(cid)
            } else if !params.is_library && !params.id.is_empty() {
                Some(params.id)
            } else {
                None
            }
        });

        Self {
            date_added: attrs.date_added,
            year: release_year(&attrs.release_date),
            favorite: attrs.in_favorites,
            in_library,
            library_id,
            id: TrackId(res.id),
            catalog_id,
            title: attrs.name,
            artist: attrs.artist_name,
            album: attrs.album_name,
            duration_ms: attrs.duration_in_millis,
            track_number: attrs.track_number,
            artwork: non_empty_artwork(attrs.artwork),
        }
    }
}

impl From<Resource<AlbumAttributes>> for Album {
    fn from(res: Resource<AlbumAttributes>) -> Self {
        let attrs = res.attributes.unwrap_or_default();
        Self {
            id: res.id,
            date_added: attrs.date_added,
            name: attrs.name,
            artist: attrs.artist_name,
            artwork: non_empty_artwork(attrs.artwork),
            year: release_year(&attrs.release_date),
            track_count: attrs.track_count,
            library: false,
        }
    }
}

impl From<Resource<ArtistAttributes>> for Artist {
    fn from(res: Resource<ArtistAttributes>) -> Self {
        let attrs = res.attributes.unwrap_or_default();
        Self {
            id: res.id,
            name: attrs.name,
            artwork: non_empty_artwork(attrs.artwork),
            genres: attrs.genre_names.join(", "),
            library: false,
        }
    }
}

impl From<LibraryArtistResource> for Artist {
    fn from(res: LibraryArtistResource) -> Self {
        let attrs = res.attributes.unwrap_or_default();
        let catalog_portrait = res
            .relationships
            .and_then(|r| r.catalog)
            .and_then(|c| c.data.into_iter().next())
            .map(Artist::from);

        let mut artist = Self {
            id: res.id,
            name: attrs.name,
            artwork: non_empty_artwork(attrs.artwork),
            genres: attrs.genre_names.join(", "),
            library: true,
        };

        if let Some(portrait) = catalog_portrait {
            if artist.name.is_empty() {
                artist.name = portrait.name;
            }
            artist.artwork = portrait.artwork;
            artist.genres = portrait.genres;
        }
        artist
    }
}

impl From<Resource<PlaylistAttributes>> for Playlist {
    fn from(res: Resource<PlaylistAttributes>) -> Self {
        let attrs = res.attributes.unwrap_or_default();
        Self {
            id: res.id,
            date_added: attrs.date_added,
            last_modified: attrs.last_modified_date,
            name: attrs.name,
            curator: attrs.curator_name,
            description: attrs.description.map(|d| d.standard).unwrap_or_default(),
            artwork: non_empty_artwork(attrs.artwork),
            library: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_handles_seconds_minutes_and_hours() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(42_000), "0:42");
        assert_eq!(format_duration(222_000), "3:42");
        assert_eq!(format_duration(3_735_000), "1:02:15");
    }

    #[test]
    fn artwork_url_and_cache_key_are_deterministic() {
        let art = Artwork::new("https://is1-ssl.mzstatic.com/image/thumb/{w}x{h}{c}.{f}");
        assert_eq!(
            art.url(512),
            "https://is1-ssl.mzstatic.com/image/thumb/512x512bb.jpg"
        );
        let key = art.cache_key();
        assert_eq!(key.len(), 16);
        let round: Artwork = serde_json::from_str(&serde_json::to_string(&art).unwrap()).unwrap();
        assert_eq!(round.cache_key(), key);
    }

    #[test]
    fn library_only_upload_is_not_playable() {
        let res: Resource<SongAttributes> = serde_json::from_value(serde_json::json!({
            "id": "i.upload1",
            "attributes": {
                "name": "Demo Tape",
                "playParams": { "id": "i.upload1", "isLibrary": true }
            }
        }))
        .unwrap();
        let track = Track::from(res);
        assert_eq!(track.catalog_id, None);
        assert!(!track.playable());
    }
}
