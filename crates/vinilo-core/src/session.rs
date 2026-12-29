// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistence for the resumable playback session across daemon restarts.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::provider::{self, Provider};
use crate::streams::StreamHit;

/// Minimal queue/position snapshot stored in `$XDG_STATE_HOME/<edition>/session.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub songs: Vec<String>,
    #[serde(default)]
    pub start: usize,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub provider: String,
}

fn session_path() -> Option<PathBuf> {
    Some(paths::state_dir()?.join("session.json"))
}

/// Load the saved playback session if present, valid, and non-empty.
pub fn load() -> Option<Session> {
    let path = session_path()?;
    let raw = fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<Session>(&raw) {
        Ok(session) if !session.songs.is_empty() => Some(session),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(error = %err, path = %path.display(), "ignoring unreadable session file");
            None
        }
    }
}

/// True when `session` matches the active music source and can be restored safely.
pub fn playable_on_current_source(session: &Session) -> bool {
    let active = provider::load().unwrap_or_default();
    let has_streams = session.songs.iter().any(|id| StreamHit::is_stream_id(id));

    match active {
        Provider::AppleMusic => {
            (session.provider.is_empty() || session.provider == Provider::AppleMusic.as_str())
                && !has_streams
        }
        Provider::Local => false,
        Provider::Spotify | Provider::YoutubeMusic | Provider::Tidal => {
            session.provider == active.as_str() || (session.provider.is_empty() && has_streams)
        }
    }
}

/// Persist `session` to disk on a best-effort basis.
pub fn save(session: &Session) {
    let Some(path) = session_path() else {
        return;
    };
    if let Some(dir) = path.parent()
        && let Err(err) = fs::create_dir_all(dir)
    {
        tracing::warn!(error = %err, dir = %dir.display(), "failed to create session directory");
        return;
    }
    let encoded = match serde_json::to_string(session) {
        Ok(json) => json,
        Err(err) => {
            tracing::warn!(error = %err, "failed to serialize session");
            return;
        }
    };
    if let Err(err) = fs::write(&path, encoded) {
        tracing::warn!(error = %err, path = %path.display(), "failed to write session file");
    }
}

/// Delete the saved session file if present.
pub fn clear() {
    if let Some(path) = session_path() {
        let _ = fs::remove_file(path);
    }
}
