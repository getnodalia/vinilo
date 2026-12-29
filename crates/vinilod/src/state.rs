// SPDX-License-Identifier: GPL-3.0-or-later
//! Authoritative in-memory daemon model and IPC client projection helpers.

use std::collections::HashSet;
use std::path::PathBuf;

use vinilo_core::ipc::{QueueItem, Snapshot, Stage};
use vinilo_core::player::PlayerState;
use vinilo_core::player::protocol::Tokens;

use crate::library::Library;

/// Authoritative playback, auth, cache, and artwork state held by `vinilod`.
pub struct Model {
    pub player: PlayerState,
    pub stage: Stage,
    pub volume: f64,
    pub tokens: Option<Tokens>,
    pub library: Library,
    pub dead_ids: HashSet<String>,
    pub art_path: Option<PathBuf>,
}

impl Model {
    /// Initialize daemon model from disk caches with full volume (`1.0`).
    pub fn new() -> Self {
        Self {
            player: PlayerState::new(),
            stage: Stage::Connecting,
            volume: 1.0,
            tokens: None,
            library: Library::from_cache(),
            dead_ids: vinilo_core::unplayable::load(),
            art_path: None,
        }
    }

    /// Drop user-specific player, auth, library, and artwork state while preserving volume and dead IDs.
    pub fn clear_account_state(&mut self) {
        self.player = PlayerState::new();
        self.tokens = None;
        self.library = Library::default();
        self.art_path = None;
    }

    /// Project the current playback state onto an IPC [`Snapshot`].
    pub fn snapshot(&self) -> Snapshot {
        let active_item = self
            .player
            .now_playing
            .as_ref()
            .or_else(|| self.player.queue.get(self.player.queue_position));

        let (track_id, title, artist, album) = match active_item {
            Some(item) => (
                item.catalog_id.clone().or_else(|| item.id.clone()),
                item.title.clone(),
                item.artist.clone(),
                item.album.clone(),
            ),
            None => (None, String::new(), String::new(), String::new()),
        };

        Snapshot {
            track_id,
            title,
            artist,
            album,
            art_path: self.art_path.as_ref().map(|p| p.display().to_string()),
            position_ms: self.player.position_ms,
            duration_ms: self.player.duration_ms,
            playing: self.player.state.is_playing(),
            busy: self.player.state.is_busy(),
            volume: self.volume,
            shuffle: self.player.shuffle,
            repeat: self.player.repeat,
            can_next: self.player.has_next(),
            can_previous: self.player.has_previous(),
        }
    }

    /// Project the current queue into compact IPC [`QueueItem`] rows plus active index.
    pub fn queue(&self) -> (Vec<QueueItem>, usize) {
        let items = self.player.queue.iter().map(QueueItem::from).collect();
        (items, self.player.queue_position)
    }
}
