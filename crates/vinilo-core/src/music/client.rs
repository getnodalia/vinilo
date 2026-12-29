// SPDX-License-Identifier: GPL-3.0-or-later
//! Async Apple Music REST client for library reads/writes, catalog search, lyrics, and Discover.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderMap, HeaderValue, ORIGIN, REFERER};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::task::JoinSet;

use crate::discover::Discover;
use crate::entry::Entry;
use crate::i18n::{Key, t};
use crate::ipc::Lyrics;
use crate::lyrics;
use crate::music::mixed::{
    TypedResource, api_path, chart_resources, contents_href, contents_resources, entries_from_list,
    looks_library_id, next_path, stub_ids,
};
use crate::music::types::{
    Album, AlbumAttributes, AlbumResource, Artist, ArtistResource, LibraryArtistResource, Playlist,
    PlaylistAttributes, Resource, Response, SongAttributes, SongContainers, Track,
};

const API_BASE: &str = "https://api.music.apple.com/v1";
const AMP_API_BASE: &str = "https://amp-api.music.apple.com/v1";
const ORIGIN_VALUE: &str = "https://music.apple.com";
const REFERER_VALUE: &str = "https://music.apple.com/";

const LIBRARY_PAGE: usize = 100;
const LIBRARY_CONCURRENCY: usize = 6;
const PLAYLIST_MAX: usize = 1_000;
const HYDRATE_CHUNK: usize = 25;
const MEMBERSHIP_CHUNK: usize = 100;
const DISCOVER_CAP: usize = 16;
const RECENT_CAP: usize = 20;
const MAX_REC_PAGES: usize = 4;
const MAX_CONTENTS_PAGES: usize = 3;
const ERROR_BODY_MAX: usize = 400;

/// Categorized Apple Music catalog search output.
#[derive(Debug, Default)]
pub struct SearchResults {
    pub songs: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

/// High-level API failures translated from HTTP status codes and transport conditions.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("not signed in to Apple Music")]
    Unauthorized,
    #[error("Apple Music rejected the request (401) despite a valid session")]
    Rejected,
    #[error("no active Apple Music subscription")]
    Forbidden,
    #[error("not found")]
    NotFound,
    #[error("offline — check your connection")]
    Offline,
    #[error("Apple Music error ({0})")]
    Other(StatusCode),
}

/// Authenticated Apple Music HTTP client.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    developer_token: String,
    music_user_token: Option<String>,
    storefront: String,
}

#[derive(Debug, Deserialize)]
struct SearchEnvelope {
    #[serde(default)]
    results: SearchBucket,
}

#[derive(Debug, Default, Deserialize)]
struct SearchBucket {
    #[serde(default)]
    songs: Option<Response<Resource<SongAttributes>>>,
    #[serde(default)]
    albums: Option<Response<Resource<AlbumAttributes>>>,
    #[serde(default)]
    artists: Option<Response<Resource<crate::music::types::ArtistAttributes>>>,
    #[serde(default)]
    playlists: Option<Response<Resource<PlaylistAttributes>>>,
}

#[derive(Debug, Deserialize)]
struct PagedTypedResponse {
    #[serde(default)]
    data: Vec<TypedResource>,
    #[serde(default)]
    next: Option<String>,
}

impl Client {
    /// Construct a client authenticated with a MusicKit developer token and optional user token.
    pub fn new(
        developer_token: String,
        music_user_token: Option<String>,
        storefront: String,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            developer_token,
            music_user_token,
            storefront,
        }
    }

    /// Configured Apple Music storefront country code (e.g. `"us"`, `"es"`).
    pub fn storefront(&self) -> &str {
        &self.storefront
    }

    fn base_headers(&self, include_media_user_token: bool) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.developer_token))
                .context("invalid developer token header")?,
        );
        headers.insert(ORIGIN, HeaderValue::from_static(ORIGIN_VALUE));
        headers.insert(REFERER, HeaderValue::from_static(REFERER_VALUE));
        if let Some(ref mut_token) = self.music_user_token {
            let val =
                HeaderValue::from_str(mut_token).context("invalid Music-User-Token header")?;
            headers.insert("Music-User-Token", val.clone());
            if include_media_user_token {
                headers.insert("Media-User-Token", val);
            }
        }
        Ok(headers)
    }

    fn map_transport_err(err: reqwest::Error, context_msg: &str) -> anyhow::Error {
        let mapped = if err.is_connect() {
            ApiError::Offline
        } else {
            ApiError::Other(StatusCode::BAD_GATEWAY)
        };
        anyhow::Error::new(mapped).context(format!("{context_msg}: {err}"))
    }

    async fn map_http_status(&self, resp: reqwest::Response) -> anyhow::Error {
        let status = resp.status();
        let kind = match status {
            StatusCode::UNAUTHORIZED => {
                if self.music_user_token.is_some() {
                    ApiError::Rejected
                } else {
                    ApiError::Unauthorized
                }
            }
            StatusCode::FORBIDDEN => ApiError::Forbidden,
            StatusCode::NOT_FOUND => ApiError::NotFound,
            other => ApiError::Other(other),
        };
        let raw_body = resp.text().await.unwrap_or_default();
        let cleaned = raw_body.trim().replace('\n', " ");
        if cleaned.is_empty() {
            return kind.into();
        }
        let truncated: String = cleaned.chars().take(ERROR_BODY_MAX).collect();
        anyhow::anyhow!("{kind} — {truncated}")
    }

    async fn send_raw(
        &self,
        method: Method,
        url: &str,
        include_media_user_token: bool,
        empty_post: bool,
        json_body: Option<&serde_json::Value>,
    ) -> Result<reqwest::Response> {
        let headers = self.base_headers(include_media_user_token)?;
        let mut req = self.http.request(method, url).headers(headers);
        if empty_post {
            req = req.header(CONTENT_LENGTH, HeaderValue::from_static("0"));
        }
        if let Some(body) = json_body {
            req = req.json(body);
        }
        req.send()
            .await
            .map_err(|err| Self::map_transport_err(err, url))
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{API_BASE}{path}");
        let resp = self.send_raw(Method::GET, &url, false, false, None).await?;
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        resp.json::<T>()
            .await
            .with_context(|| format!("failed to decode response from {path}"))
    }

    async fn get_json_or_empty<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>> {
        let url = format!("{API_BASE}{path}");
        let resp = self.send_raw(Method::GET, &url, false, false, None).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        let decoded = resp
            .json::<T>()
            .await
            .with_context(|| format!("failed to decode response from {path}"))?;
        Ok(Some(decoded))
    }

    async fn all_pages<T>(&self, base_path: &str, extra_query: &str, max: usize) -> Result<Vec<T>>
    where
        T: DeserializeOwned + Send + 'static,
    {
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut collected = Vec::new();
        let mut offset = 0usize;

        while collected.len() < max {
            let mut join_set = JoinSet::new();
            for slot in 0..LIBRARY_CONCURRENCY {
                let page_offset = offset + slot * LIBRARY_PAGE;
                let path =
                    format!("{base_path}?limit={LIBRARY_PAGE}&offset={page_offset}{extra_query}");
                let client = self.clone();
                join_set.spawn(async move {
                    let page = client.get_json_or_empty::<Response<T>>(&path).await?;
                    Ok::<_, anyhow::Error>((slot, page.map(|r| r.data).unwrap_or_default()))
                });
            }

            let mut ordered: Vec<Option<Vec<T>>> = (0..LIBRARY_CONCURRENCY).map(|_| None).collect();
            while let Some(res) = join_set.join_next().await {
                let (slot, items) = res.context("library pagination task failed")??;
                ordered[slot] = Some(items);
            }

            let mut batch_count = 0usize;
            let mut saw_short = false;
            for page in ordered.into_iter().flatten() {
                if page.len() < LIBRARY_PAGE {
                    saw_short = true;
                }
                batch_count += page.len();
                collected.extend(page);
            }

            if saw_short || batch_count == 0 {
                break;
            }
            offset += LIBRARY_CONCURRENCY * LIBRARY_PAGE;
        }

        collected.truncate(max);
        Ok(collected)
    }

    /// Fetch up to `max` library songs with favorite status and library IDs populated.
    pub async fn all_library_songs(&self, max: usize) -> Result<Vec<Track>> {
        let raw: Vec<Resource<SongAttributes>> = self
            .all_pages("/me/library/songs", "&extend=inFavorites", max)
            .await?;
        Ok(raw
            .into_iter()
            .map(|res| {
                let mut track = Track::from(res);
                track.in_library = true;
                track.library_id = Some(track.id.0.clone());
                track
            })
            .collect())
    }

    /// Fetch up to `max` library albums.
    pub async fn all_library_albums(&self, max: usize) -> Result<Vec<Album>> {
        let raw: Vec<Resource<AlbumAttributes>> =
            self.all_pages("/me/library/albums", "", max).await?;
        Ok(raw
            .into_iter()
            .map(|res| {
                let mut album = Album::from(res);
                album.library = true;
                album
            })
            .collect())
    }

    /// Fetch up to `max` library artists enriched with catalog artwork and genres.
    pub async fn all_library_artists(&self, max: usize) -> Result<Vec<Artist>> {
        let raw: Vec<LibraryArtistResource> = self
            .all_pages("/me/library/artists", "&include=catalog", max)
            .await?;
        Ok(raw.into_iter().map(Artist::from).collect())
    }

    /// Fetch up to `max` library playlists.
    pub async fn all_library_playlists(&self, max: usize) -> Result<Vec<Playlist>> {
        let raw: Vec<Resource<PlaylistAttributes>> =
            self.all_pages("/me/library/playlists", "", max).await?;
        Ok(raw
            .into_iter()
            .map(|res| {
                let mut playlist = Playlist::from(res);
                playlist.library = true;
                playlist
            })
            .collect())
    }

    /// Add a catalog item (`kind` e.g. `"songs"`) to the signed-in user's library.
    pub async fn add_to_library(&self, kind: &str, id: &str) -> Result<()> {
        let url = format!("{API_BASE}/me/library?ids[{kind}]={id}");
        let resp = self.send_raw(Method::POST, &url, false, true, None).await?;
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        Ok(())
    }

    /// Mark an item as favorite (`kind` e.g. `"songs"`).
    pub async fn add_to_favorites(&self, kind: &str, id: &str) -> Result<()> {
        let url = format!("{API_BASE}/me/favorites?ids[{kind}]={id}");
        let resp = self.send_raw(Method::POST, &url, false, true, None).await?;
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        Ok(())
    }

    /// Create a library playlist, optionally seeding it with `track_id`, returning its new ID.
    pub async fn create_playlist(&self, name: &str, track_id: Option<&str>) -> Result<String> {
        let mut payload = serde_json::json!({
            "attributes": { "name": name }
        });
        if let Some(tid) = track_id
            && !tid.is_empty()
        {
            let kind = if tid.starts_with("i.") {
                "library-songs"
            } else {
                "songs"
            };
            payload["relationships"] = serde_json::json!({
                "tracks": {
                    "data": [{ "id": tid, "type": kind }]
                }
            });
        }

        let url = format!("{API_BASE}/me/library/playlists");
        let resp = self
            .send_raw(Method::POST, &url, false, false, Some(&payload))
            .await?;
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let created_id = body
            .pointer("/data/0/id")
            .or_else(|| body.pointer("/data/id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        Ok(created_id.to_owned())
    }

    /// Append a catalog song to an existing library playlist.
    pub async fn add_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let url = format!("{API_BASE}/me/library/playlists/{playlist_id}/tracks");
        let payload = serde_json::json!({
            "data": [{ "id": track_id, "type": "songs" }]
        });
        let resp = self
            .send_raw(Method::POST, &url, false, false, Some(&payload))
            .await?;
        if !resp.status().is_success() {
            return Err(self.map_http_status(resp).await);
        }
        Ok(())
    }

    /// Fetch a library playlist's metadata and tracks concurrently.
    pub async fn library_playlist(&self, id: &str) -> Result<(Playlist, Vec<Track>)> {
        let meta_client = self.clone();
        let meta_path = format!("/me/library/playlists/{id}");
        let meta_task = tokio::spawn(async move {
            let env: Response<Resource<PlaylistAttributes>> =
                meta_client.get_json(&meta_path).await?;
            let first = env.data.into_iter().next().context("playlist not found")?;
            let mut playlist = Playlist::from(first);
            playlist.library = true;
            Ok::<_, anyhow::Error>(playlist)
        });

        let tracks_path = format!("/me/library/playlists/{id}/tracks");
        let raw_tracks: Vec<Resource<SongAttributes>> = self
            .all_pages(&tracks_path, "&extend=inFavorites", PLAYLIST_MAX)
            .await?;
        let playlist = meta_task.await.context("playlist metadata task failed")??;
        let tracks = raw_tracks.into_iter().map(Track::from).collect();
        Ok((playlist, tracks))
    }

    /// Fetch a catalog playlist's metadata and tracks with library membership info.
    pub async fn playlist(&self, id: &str) -> Result<(Playlist, Vec<Track>)> {
        let meta_path = format!("/catalog/{}/playlists/{id}", self.storefront);
        let env: Response<Resource<PlaylistAttributes>> = self.get_json(&meta_path).await?;
        let first = env.data.into_iter().next().context("playlist not found")?;
        let playlist = Playlist::from(first);

        let tracks_path = format!("/catalog/{}/playlists/{id}/tracks", self.storefront);
        let raw_tracks: Vec<Resource<SongAttributes>> = self
            .all_pages(&tracks_path, "&include=library", PLAYLIST_MAX)
            .await?;
        let tracks = raw_tracks.into_iter().map(Track::from).collect();
        Ok((playlist, tracks))
    }

    /// Search the Apple Music catalog and best-effort annotate returned songs with library membership.
    pub async fn search(
        &self,
        term: &str,
        types: &str,
        limit: u32,
        offset: usize,
    ) -> Result<SearchResults> {
        let encoded_term = percent_encode(term);
        let path = format!(
            "/catalog/{}/search?types={types}&limit={limit}&offset={offset}&term={encoded_term}",
            self.storefront
        );
        let env: SearchEnvelope = self.get_json(&path).await?;

        let mut songs: Vec<Track> = env
            .results
            .songs
            .map(|r| r.data.into_iter().map(Track::from).collect())
            .unwrap_or_default();
        let albums: Vec<Album> = env
            .results
            .albums
            .map(|r| r.data.into_iter().map(Album::from).collect())
            .unwrap_or_default();
        let artists: Vec<Artist> = env
            .results
            .artists
            .map(|r| r.data.into_iter().map(Artist::from).collect())
            .unwrap_or_default();
        let playlists: Vec<Playlist> = env
            .results
            .playlists
            .map(|r| r.data.into_iter().map(Playlist::from).collect())
            .unwrap_or_default();

        if !songs.is_empty() {
            let membership = self.lookup_library_membership(&songs).await;
            for song in &mut songs {
                if let Some(cid) = song.catalog_id.as_deref()
                    && let Some(lib_id) = membership.get(cid)
                {
                    song.in_library = true;
                    song.library_id = Some(lib_id.clone());
                }
            }
        }

        Ok(SearchResults {
            songs,
            albums,
            artists,
            playlists,
        })
    }

    async fn lookup_library_membership(&self, songs: &[Track]) -> HashMap<String, String> {
        let ids: Vec<&str> = songs
            .iter()
            .filter_map(|s| s.catalog_id.as_deref())
            .collect();
        let mut map = HashMap::new();
        for chunk in ids.chunks(MEMBERSHIP_CHUNK) {
            let joined = chunk.join(",");
            let path = format!(
                "/catalog/{}/songs?ids={joined}&include=library",
                self.storefront
            );
            let Ok(env) = self
                .get_json::<Response<Resource<SongAttributes>>>(&path)
                .await
            else {
                continue;
            };
            for res in env.data {
                if let Some(lib_id) = res.library_id() {
                    map.insert(res.id, lib_id);
                }
            }
        }
        map
    }

    /// Resolve a catalog song's parent `(album_id, artist_id)` container identifiers.
    pub async fn song_containers(&self, id: &str) -> Result<(Option<String>, Option<String>)> {
        let path = format!(
            "/catalog/{}/songs/{id}?include=albums,artists",
            self.storefront
        );
        let env: Response<SongContainers> = self.get_json(&path).await?;
        let first = env.data.into_iter().next().context("song not found")?;
        let rels = first.relationships.unwrap_or_default();
        let album_id = rels
            .albums
            .and_then(|a| a.data.into_iter().next())
            .map(|r| r.id);
        let artist_id = rels
            .artists
            .and_then(|a| a.data.into_iter().next())
            .map(|r| r.id);
        Ok((album_id, artist_id))
    }

    /// Fetch timed or plain TTML lyrics for a numeric catalog song ID across Apple's endpoints.
    pub async fn lyrics(&self, song_id: &str) -> Result<Lyrics> {
        if song_id.is_empty() || !song_id.bytes().all(|b| b.is_ascii_digit()) {
            bail!("{}", t(Key::LyricsMissing));
        }

        let sf = &self.storefront;
        let endpoints = [
            (
                format!(
                    "{AMP_API_BASE}/catalog/{sf}/songs/{song_id}/syllable-lyrics?extend=ttmlLocalizations"
                ),
                true,
            ),
            (
                format!("{API_BASE}/catalog/{sf}/songs/{song_id}/lyrics"),
                false,
            ),
            (
                format!("{API_BASE}/catalog/{sf}/songs/{song_id}?include=lyrics"),
                false,
            ),
        ];

        for (url, include_media_token) in endpoints {
            let resp = self
                .send_raw(Method::GET, &url, include_media_token, false, None)
                .await?;
            if !resp.status().is_success() {
                continue;
            }
            let Ok(value) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if let Some(parsed) = lyrics::from_apple_ttml(&value) {
                return Ok(parsed);
            }
        }

        bail!("{}", t(Key::LyricsMissing))
    }

    /// Fetch a catalog album together with its tracks and library membership annotations.
    pub async fn album(&self, id: &str) -> Result<(Album, Vec<Track>)> {
        let path = format!(
            "/catalog/{}/albums/{id}?include=tracks,library",
            self.storefront
        );
        let env: Response<AlbumResource> = self.get_json(&path).await?;
        let mut res = env.data.into_iter().next().context("album not found")?;
        let tracks = res
            .relationships
            .take()
            .and_then(|r| r.tracks)
            .map(|t| t.data.into_iter().map(Track::from).collect())
            .unwrap_or_default();
        let album = Album::from(res.into_album());
        Ok((album, tracks))
    }

    /// Fetch a library album together with its tracks (marked `in_library = true`).
    pub async fn library_album(&self, id: &str) -> Result<(Album, Vec<Track>)> {
        let path = format!("/me/library/albums/{id}?include=tracks");
        let env: Response<AlbumResource> = self.get_json(&path).await?;
        let mut res = env.data.into_iter().next().context("album not found")?;
        let tracks = res
            .relationships
            .take()
            .and_then(|r| r.tracks)
            .map(|t| {
                t.data
                    .into_iter()
                    .map(|item| {
                        let mut track = Track::from(item);
                        track.in_library = true;
                        track.library_id = Some(track.id.0.clone());
                        track
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut album = Album::from(res.into_album());
        album.library = true;
        Ok((album, tracks))
    }

    /// Fetch a library artist (enriched with catalog portrait) and their library albums.
    pub async fn library_artist_albums(&self, id: &str) -> Result<(Artist, Vec<Album>)> {
        let path = format!("/me/library/artists/{id}?include=albums,catalog");
        let env: Response<ArtistResource> = self.get_json(&path).await?;
        let mut res = env.data.into_iter().next().context("artist not found")?;
        let rels = res.relationships.take().unwrap_or_default();

        let portrait = rels
            .catalog
            .and_then(|c| c.data.into_iter().next())
            .map(Artist::from);

        let mut albums: Vec<Album> = rels
            .albums
            .map(|a| a.data.into_iter().map(Album::from).collect())
            .unwrap_or_default();

        if albums.is_empty() {
            let fallback_path = format!("/me/library/artists/{id}/albums");
            albums = self
                .get_json::<Response<Resource<AlbumAttributes>>>(&fallback_path)
                .await
                .map(|r| r.data.into_iter().map(Album::from).collect())
                .unwrap_or_default();
        }
        for album in &mut albums {
            album.library = true;
        }

        let mut artist = Artist::from(res.into_artist());
        artist.library = true;
        if let Some(p) = portrait {
            if artist.name.is_empty() {
                artist.name = p.name;
            }
            artist.artwork = p.artwork;
            artist.genres = p.genres;
        }
        Ok((artist, albums))
    }

    /// Fetch a catalog artist and their catalog albums.
    pub async fn artist_albums(&self, id: &str) -> Result<(Artist, Vec<Album>)> {
        let path = format!("/catalog/{}/artists/{id}?include=albums", self.storefront);
        let env: Response<ArtistResource> = self.get_json(&path).await?;
        let mut res = env.data.into_iter().next().context("artist not found")?;
        let albums = res
            .relationships
            .take()
            .and_then(|r| r.albums)
            .map(|a| a.data.into_iter().map(Album::from).collect())
            .unwrap_or_default();
        let artist = Artist::from(res.into_artist());
        Ok((artist, albums))
    }

    /// Assemble the Discover home screen across six concurrent best-effort Apple Music shelves.
    pub async fn discover(&self) -> Discover {
        let (recent_played, recent_tracks, (rec_playlists, rec_songs), heavy, added, charts) = tokio::join!(
            self.fetch_typed_entries("/me/recent/played?limit=20&types=albums,playlists,songs"),
            self.fetch_typed_entries("/me/recent/played/tracks?limit=20"),
            self.fetch_recommendations(),
            self.fetch_typed_entries("/me/history/heavy-rotation?limit=10"),
            self.fetch_typed_entries("/me/library/recently-added?limit=20"),
            self.fetch_charts(),
        );

        let mut recently_played = Vec::new();
        let mut seen_recent = HashSet::new();
        for entry in recent_played.into_iter().chain(recent_tracks).chain(heavy) {
            if seen_recent.insert(entry.id().to_owned()) {
                recently_played.push(entry);
                if recently_played.len() >= RECENT_CAP {
                    break;
                }
            }
        }

        let mut discover = Discover::default();
        discover.recently_played = recently_played;
        discover.recommended_playlists = rec_playlists;
        discover.recommended_songs = rec_songs;
        discover.recently_added = added;
        discover.charts = charts;
        discover
    }

    async fn fetch_typed_entries(&self, path: &str) -> Vec<Entry> {
        let Ok(page) = self.get_json::<PagedTypedResponse>(path).await else {
            return Vec::new();
        };
        entries_from_list(page.data)
    }

    async fn hydrate_resources(&self, resources: Vec<TypedResource>) -> Vec<Entry> {
        let (song_ids, album_ids, playlist_ids) = stub_ids(&resources);
        let mut hydrated = entries_from_list(resources);

        let (h_songs, h_albums, h_playlists) = tokio::join!(
            self.hydrate_kind("songs", &song_ids),
            self.hydrate_kind("albums", &album_ids),
            self.hydrate_kind("playlists", &playlist_ids),
        );
        hydrated.extend(h_songs);
        hydrated.extend(h_albums);
        hydrated.extend(h_playlists);
        hydrated
    }

    async fn hydrate_kind(&self, collection: &str, ids: &[String]) -> Vec<Entry> {
        if ids.is_empty() {
            return Vec::new();
        }
        let mut lib_ids = Vec::new();
        let mut cat_ids = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if looks_library_id(id) {
                lib_ids.push(id.as_str());
            } else {
                cat_ids.push(id.as_str());
            }
        }

        let mut out = Vec::new();
        for chunk in cat_ids.chunks(HYDRATE_CHUNK) {
            let path = format!(
                "/catalog/{}/{collection}?ids={}",
                self.storefront,
                chunk.join(",")
            );
            out.extend(self.fetch_typed_entries(&path).await);
        }
        for chunk in lib_ids.chunks(HYDRATE_CHUNK) {
            let path = format!("/me/library/{collection}?ids={}", chunk.join(","));
            out.extend(self.fetch_typed_entries(&path).await);
        }
        out
    }

    async fn fetch_recommendations(&self) -> (Vec<Entry>, Vec<Track>) {
        let mut groups = Vec::new();
        let mut next_url = Some("/me/recommendations?limit=10".to_owned());
        let mut tried_unbounded = false;

        for _ in 0..MAX_REC_PAGES {
            let Some(path) = next_url.take() else {
                break;
            };
            let page = match self.get_json::<PagedTypedResponse>(&path).await {
                Ok(p) if !p.data.is_empty() => p,
                _ if groups.is_empty() && !tried_unbounded => {
                    tried_unbounded = true;
                    match self
                        .get_json::<PagedTypedResponse>("/me/recommendations")
                        .await
                    {
                        Ok(p) => p,
                        Err(_) => break,
                    }
                }
                _ => break,
            };
            groups.extend(page.data);
            next_url = page.next.map(|href| api_path(&href));
        }

        let mut raw_items = Vec::new();
        for group in &groups {
            let inline = contents_resources(group);
            let has_rich_inline = inline.iter().any(|r| {
                r.clone()
                    .into_entry()
                    .is_some_and(|e| !e.title().is_empty())
            });
            if !inline.is_empty() && has_rich_inline {
                raw_items.extend(inline);
            } else if let Some(href) = contents_href(group) {
                let mut cur = Some(href);
                for _ in 0..MAX_CONTENTS_PAGES {
                    let Some(cpath) = cur.take() else {
                        break;
                    };
                    let Ok(page) = self.get_json::<PagedTypedResponse>(&cpath).await else {
                        break;
                    };
                    raw_items.extend(page.data);
                    cur = page.next.map(|n| api_path(&n));
                }
            } else {
                raw_items.extend(inline);
            }

            let mut rel_next = next_path(group);
            for _ in 0..MAX_CONTENTS_PAGES {
                let Some(npath) = rel_next.take() else {
                    break;
                };
                let Ok(page) = self.get_json::<PagedTypedResponse>(&npath).await else {
                    break;
                };
                raw_items.extend(page.data);
                rel_next = page.next.map(|n| api_path(&n));
            }
        }

        let entries = self.hydrate_resources(raw_items).await;
        let mut rec_playlists = Vec::new();
        let mut rec_songs = Vec::new();
        let mut seen_playlists = HashSet::new();
        let mut seen_songs = HashSet::new();

        for entry in entries {
            if entry.title().is_empty() {
                continue;
            }
            match entry {
                Entry::Song(track) => {
                    let key = (track.catalog_id.clone(), track.id.0.clone());
                    if rec_songs.len() < DISCOVER_CAP && seen_songs.insert(key) {
                        rec_songs.push(track);
                    }
                }
                other => {
                    if rec_playlists.len() < DISCOVER_CAP
                        && seen_playlists.insert(other.id().to_owned())
                    {
                        rec_playlists.push(other);
                    }
                }
            }
        }

        (rec_playlists, rec_songs)
    }

    async fn fetch_charts(&self) -> Vec<Entry> {
        let sf = &self.storefront;
        let candidates = [
            format!("/catalog/{sf}/charts?types=songs,albums,playlists&limit=20"),
            format!("/catalog/{sf}/charts?types=songs,albums&limit=20"),
            format!("/catalog/{sf}/charts?chart=most-played&types=songs,albums&limit=20"),
            format!("/catalog/{sf}/charts?types=songs&limit=20"),
        ];

        for path in candidates {
            let Ok(root) = self.get_json::<serde_json::Value>(&path).await else {
                continue;
            };
            let Some(results) = root.get("results") else {
                continue;
            };
            let mut resources = Vec::new();
            for key in ["songs", "albums", "playlists"] {
                resources.extend(chart_resources(results, key));
            }
            let hydrated = self.hydrate_resources(resources).await;
            let mut unique = Vec::new();
            let mut seen = HashSet::new();
            for entry in hydrated {
                if !entry.title().is_empty() && seen.insert(entry.id().to_owned()) {
                    unique.push(entry);
                    if unique.len() >= DISCOVER_CAP {
                        break;
                    }
                }
            }
            if !unique.is_empty() {
                return unique;
            }
        }

        Vec::new()
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encode_preserves_unreserved_and_encodes_utf8() {
        assert_eq!(percent_encode("abc-123_4.5~"), "abc-123_4.5~");
        assert_eq!(percent_encode("a b+c"), "a%20b%2Bc");
        assert_eq!(percent_encode("café"), "caf%C3%A9");
    }

    #[test]
    fn mixed_helpers_remain_wired() {
        assert!(looks_library_id("i.123"));
        assert!(!looks_library_id("pl.123"));
        assert_eq!(api_path("/v1/me/recent/played"), "/me/recent/played");
    }
}
