// SPDX-License-Identifier: GPL-3.0-or-later
//! NDJSON wire protocol between `vinilod` and the Electron MusicKit sidecar.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

/// Queue repeat setting shared across sidecar, IPC, and MPRIS layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    None,
    One,
    All,
}

/// Commands serialized as JSON lines to the sidecar's stdin.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "cmd")]
pub enum Command {
    #[serde(rename = "setQueue", rename_all = "camelCase")]
    SetQueue {
        songs: Vec<String>,
        start_position: usize,
        start_playing: bool,
        start_time_ms: u64,
    },
    #[serde(rename = "play")]
    Play,
    #[serde(rename = "pause")]
    Pause,
    #[serde(rename = "playPause")]
    PlayPause,
    #[serde(rename = "next")]
    Next,
    #[serde(rename = "previous")]
    Previous,
    #[serde(rename = "setVolume")]
    SetVolume { volume: f64 },
    #[serde(rename = "changeToIndex")]
    ChangeToIndex { index: usize },
    #[serde(rename = "moveInQueue")]
    MoveInQueue { from: usize, to: usize },
    #[serde(rename = "syncQueuePosition")]
    SyncQueuePosition { index: usize },
    #[serde(rename = "playNext")]
    PlayNext { songs: Vec<String> },
    #[serde(rename = "playLater")]
    PlayLater { songs: Vec<String> },
    #[serde(rename = "clearQueue")]
    ClearQueue,
    #[serde(rename = "removeFromQueue")]
    RemoveFromQueue { index: usize },
    #[serde(rename = "seek", rename_all = "camelCase")]
    Seek { position_ms: u64 },
    #[serde(rename = "setShuffle")]
    SetShuffle { shuffle: bool },
    #[serde(rename = "setRepeat")]
    SetRepeat { mode: RepeatMode },
    #[serde(rename = "showLogin")]
    ShowLogin,
    #[serde(rename = "hide")]
    Hide,
    #[serde(rename = "authorize")]
    Authorize,
    #[serde(rename = "removeFromLibrary")]
    RemoveFromLibrary { id: String },
    #[serde(rename = "unfavorite")]
    Unfavorite { id: String },
    #[serde(rename = "signOut")]
    SignOut,
    #[serde(rename = "refreshTokens")]
    RefreshTokens,
    #[serde(rename = "quit")]
    Quit,
}

impl Command {
    /// Exact `"cmd"` wire tag name for logging and per-command rate limiting.
    pub fn name(&self) -> &'static str {
        match self {
            Self::SetQueue { .. } => "setQueue",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::PlayPause => "playPause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::SetVolume { .. } => "setVolume",
            Self::ChangeToIndex { .. } => "changeToIndex",
            Self::MoveInQueue { .. } => "moveInQueue",
            Self::SyncQueuePosition { .. } => "syncQueuePosition",
            Self::PlayNext { .. } => "playNext",
            Self::PlayLater { .. } => "playLater",
            Self::ClearQueue => "clearQueue",
            Self::RemoveFromQueue { .. } => "removeFromQueue",
            Self::Seek { .. } => "seek",
            Self::SetShuffle { .. } => "setShuffle",
            Self::SetRepeat { .. } => "setRepeat",
            Self::ShowLogin => "showLogin",
            Self::Hide => "hide",
            Self::Authorize => "authorize",
            Self::RemoveFromLibrary { .. } => "removeFromLibrary",
            Self::Unfavorite { .. } => "unfavorite",
            Self::SignOut => "signOut",
            Self::RefreshTokens => "refreshTokens",
            Self::Quit => "quit",
        }
    }
}

/// Events deserialized from JSON lines emitted by the sidecar's stdout.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "event")]
pub enum Event {
    #[serde(rename = "ready")]
    Ready { debug: bool },
    #[serde(rename = "widevine-ready")]
    WidevineReady,
    #[serde(rename = "hook-boot")]
    HookBoot {
        #[serde(default)]
        ready_state: String,
        #[serde(default)]
        href: String,
    },
    #[serde(rename = "hook-ready")]
    HookReady {
        authorized: bool,
        version: String,
        #[serde(default)]
        trigger: String,
    },
    #[serde(rename = "hook-failed")]
    HookFailed { detail: String },
    #[serde(rename = "modes")]
    Modes {
        #[serde(default)]
        shuffle: bool,
        #[serde(default)]
        repeat: RepeatMode,
    },
    #[serde(rename = "hook-warning")]
    HookWarning { detail: String },
    #[serde(rename = "volume")]
    Volume { volume: f64 },
    #[serde(rename = "tokens")]
    Tokens(Tokens),
    #[serde(rename = "playbackState")]
    PlaybackState { state: PlaybackState },
    #[serde(rename = "nowPlaying")]
    NowPlaying { item: Option<Item>, queue: Queue },
    #[serde(rename = "position", rename_all = "camelCase")]
    Position {
        #[serde(deserialize_with = "deserialize_ms")]
        position_ms: u64,
        #[serde(deserialize_with = "deserialize_ms")]
        duration_ms: u64,
    },
    #[serde(rename = "queue")]
    Queue(Queue),
    #[serde(rename = "authorization")]
    Authorization { authorized: bool },
    #[serde(rename = "window-hidden")]
    WindowHidden,
    #[serde(rename = "library-write")]
    LibraryWrite {
        kind: String,
        id: String,
        ok: bool,
        #[serde(default)]
        detail: String,
    },
    #[serde(rename = "signed-out")]
    SignedOut,
    #[serde(rename = "ack")]
    Ack { id: u64 },
    #[serde(rename = "cmd-recv")]
    CmdRecv { cmd: String },
    #[serde(rename = "cmd-queued")]
    CmdQueued { cmd: String, depth: u32 },
    #[serde(rename = "cmd-done", rename_all = "camelCase")]
    CmdDone {
        cmd: String,
        #[serde(default)]
        state: i32,
        #[serde(default)]
        queue_len: i32,
    },
    #[serde(rename = "error")]
    Error { code: String, detail: String },
}

fn default_storefront() -> String {
    "us".to_owned()
}

/// Harvested MusicKit authentication tokens (secret values redacted in `Debug`).
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub developer_token: String,
    pub music_user_token: Option<String>,
    #[serde(default = "default_storefront")]
    pub storefront: String,
    #[serde(default)]
    pub authorized: bool,
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("developer_token", &"<redacted>")
            .field(
                "music_user_token",
                &self.music_user_token.as_ref().map(|_| "<redacted>"),
            )
            .field("storefront", &self.storefront)
            .field("authorized", &self.authorized)
            .finish()
    }
}

/// Sidecar / MusicKit playback lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackState {
    #[default]
    None,
    Loading,
    Playing,
    Paused,
    Stopped,
    Ended,
    Seeking,
    Waiting,
    Stalled,
    Completed,
    #[serde(other)]
    Unknown,
}

impl PlaybackState {
    /// True while audio is actively advancing or scrubbing.
    pub fn is_playing(self) -> bool {
        matches!(self, Self::Playing | Self::Seeking)
    }

    /// True while playback is loading or buffering.
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Loading | Self::Waiting | Self::Stalled)
    }
}

/// Cause of an emitted queue snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueChange {
    Items,
    #[default]
    Position,
}

fn default_queue_position() -> i64 {
    -1
}

/// Snapshot of the MusicKit queue and reported active position.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Queue {
    #[serde(default)]
    pub reason: QueueChange,
    #[serde(default = "default_queue_position")]
    pub position: i64,
    #[serde(default)]
    pub items: Vec<Item>,
}

impl Queue {
    /// Bounded `usize` index if `position` is non-negative and within `items`.
    pub fn index(&self) -> Option<usize> {
        let idx = usize::try_from(self.position).ok()?;
        (idx < self.items.len()).then_some(idx)
    }
}

/// Serialized MusicKit queue entry.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    #[serde(default)]
    pub occurrence_id: String,
    pub id: Option<String>,
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default, deserialize_with = "deserialize_ms")]
    pub duration_ms: u64,
    #[serde(default)]
    pub track_number: u32,
    pub artwork_template: Option<String>,
}

fn deserialize_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let raw = f64::deserialize(deserializer)?;
    if raw.is_finite() && raw > 0.0 {
        Ok(raw.round() as u64)
    } else {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_debug_redacts_secrets() {
        let tok = Tokens {
            developer_token: "super-secret-dev".into(),
            music_user_token: Some("super-secret-user".into()),
            storefront: "es".into(),
            authorized: true,
        };
        let rendered = format!("{tok:?}");
        assert!(!rendered.contains("super-secret-dev"));
        assert!(!rendered.contains("super-secret-user"));
        assert!(rendered.contains("es"));
    }

    #[test]
    fn negative_or_non_finite_ms_clamp_to_zero() {
        let ev: Event = serde_json::from_str(
            r#"{"event":"position","positionMs":-544000,"durationMs":12345.6}"#,
        )
        .unwrap();
        let Event::Position {
            position_ms,
            duration_ms,
        } = ev
        else {
            panic!("expected position");
        };
        assert_eq!(position_ms, 0);
        assert_eq!(duration_ms, 12346);
    }

    #[test]
    fn unknown_playback_state_decodes_safely() {
        let ev: Event =
            serde_json::from_str(r#"{"event":"playbackState","state":"futuristic"}"#).unwrap();
        assert!(matches!(
            ev,
            Event::PlaybackState {
                state: PlaybackState::Unknown
            }
        ));
    }
}
