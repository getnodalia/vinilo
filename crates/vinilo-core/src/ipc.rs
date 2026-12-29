// SPDX-License-Identifier: GPL-3.0-or-later
//! Unix socket NDJSON wire protocol and daemon lifecycle management between frontends and `vinilod`.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::discover::Discover;
use crate::edition;
use crate::entry::Entry;
use crate::i18n::{Key, t};
use crate::player::protocol::{Item, RepeatMode};
use crate::provider::{self, Provider};
use crate::queue::Start;
use crate::sort::SortBy;

const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STOP_GRACE_TIMEOUT: Duration = Duration::from_millis(1_500);
const SIGTERM_WAIT: Duration = Duration::from_millis(400);
const SIGKILL_WAIT: Duration = Duration::from_millis(100);
const SPAWN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn runtime_dir() -> Option<PathBuf> {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    #[cfg(target_os = "macos")]
    if let Ok(dir) = env::var("TMPDIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    None
}

fn runtime_file(ext: &str) -> Option<PathBuf> {
    Some(runtime_dir()?.join(edition::runtime_name(ext)))
}

/// Edition-scoped Unix domain socket path for `vinilod`.
pub fn socket_path() -> Option<PathBuf> {
    runtime_file("sock")
}

/// Record the running daemon PID and active provider beside the runtime socket.
pub fn write_runtime_identity(source: Provider) {
    if let Some(pid_path) = runtime_file("pid") {
        let _ = fs::write(pid_path, std::process::id().to_string());
    }
    if let Some(src_path) = runtime_file("source") {
        let _ = fs::write(src_path, source.as_str());
    }
}

/// Remove the daemon PID and source stamp files on a best-effort basis.
pub fn clear_runtime_identity() {
    if let Some(pid_path) = runtime_file("pid") {
        let _ = fs::remove_file(pid_path);
    }
    if let Some(src_path) = runtime_file("source") {
        let _ = fs::remove_file(src_path);
    }
}

fn read_running_pid() -> Option<u32> {
    let raw = fs::read_to_string(runtime_file("pid")?).ok()?;
    raw.trim().parse::<u32>().ok()
}

fn read_running_source() -> Option<Provider> {
    let raw = fs::read_to_string(runtime_file("source")?).ok()?;
    Provider::parse(&raw)
}

/// True when a running daemon is stamped with a different provider than `wanted`.
pub fn source_needs_replace(running: Option<Provider>, wanted: Provider) -> bool {
    running.is_some_and(|active| active != wanted)
}

/// Remove the socket and identity files only if this process still owns `.pid`.
pub fn release_runtime_if_ours() {
    if read_running_pid() == Some(std::process::id()) {
        if let Some(sock) = socket_path() {
            let _ = fs::remove_file(sock);
        }
        clear_runtime_identity();
    }
}

fn pid_is_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 probes existence without delivering a signal.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn pid_is_vinilod(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 64];
        // SAFETY: libc::proc_name writes a NUL-terminated process name into `buf`.
        let len = unsafe {
            libc::proc_name(
                pid as libc::c_int,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
            )
        };
        if len <= 0 {
            return false;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..end]).ok() == Some("vinilod")
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .is_some_and(|name| name.trim() == "vinilod")
    }
}

/// Gracefully ask any running `vinilod` to quit, falling back to `SIGTERM`/`SIGKILL` if verified.
pub fn stop_running_daemon() {
    let target_pid = read_running_pid();
    let Some(sock) = socket_path() else {
        return;
    };

    if let Ok(mut stream) = UnixStream::connect(&sock) {
        let _ = stream.write_all(b"{\"req\":\"quit\"}\n");
        let _ = stream.flush();
    }

    let deadline = Instant::now() + STOP_GRACE_TIMEOUT;
    while Instant::now() < deadline {
        let sock_gone = !sock.exists();
        let pid_dead = target_pid.is_none_or(|pid| !pid_is_alive(pid));
        if sock_gone && pid_dead {
            if read_running_pid() == target_pid {
                clear_runtime_identity();
            }
            return;
        }
        thread::sleep(STOP_POLL_INTERVAL);
    }

    if let Some(pid) = target_pid
        && read_running_pid() == Some(pid)
        && pid != std::process::id()
        && pid_is_alive(pid)
        && pid_is_vinilod(pid)
    {
        // SAFETY: verified target PID is a live `vinilod` process different from self.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        thread::sleep(SIGTERM_WAIT);
        if read_running_pid() == Some(pid) && pid_is_alive(pid) {
            // SAFETY: escalated cleanup of unresponsive `vinilod`.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            thread::sleep(SIGKILL_WAIT);
        }
    }

    if let Some(current_pid) = read_running_pid()
        && Some(current_pid) != target_pid
    {
        return;
    }

    let _ = fs::remove_file(&sock);
    if read_running_pid() == target_pid {
        clear_runtime_identity();
    }
}

struct FlockGuard(File);

impl FlockGuard {
    fn acquire(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        // SAFETY: locking an open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: unlocking the file descriptor before closing.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Connect to the running `vinilod`, replacing it if the provider changed or spawning `exe` if absent.
pub fn connect_or_spawn(exe: &Path) -> io::Result<UnixStream> {
    let sock = socket_path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "runtime directory unavailable"))?;
    let lock_path = runtime_file("lock")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "runtime directory unavailable"))?;
    let _lock = FlockGuard::acquire(&lock_path)?;

    let wanted = provider::load().unwrap_or_default();
    if let Ok(stream) = UnixStream::connect(&sock) {
        if !source_needs_replace(read_running_source(), wanted) {
            return Ok(stream);
        }
        drop(stream);
        stop_running_daemon();
    }

    let inherit_logs = env::var_os("RUST_LOG").is_some();
    let mut cmd = StdCommand::new(exe);
    cmd.stdin(Stdio::null());
    if !inherit_logs {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    // SAFETY: `setsid()` is async-signal-safe and detaches the daemon into its own session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let _ = thread::Builder::new()
        .name("vinilod-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });

    let deadline = Instant::now() + SPAWN_CONNECT_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(&sock) {
            return Ok(stream);
        }
        thread::sleep(STOP_POLL_INTERVAL);
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the daemon did not start listening",
    ))
}

// ---------------------------------------------------------------------------
// Wire protocol types (NDJSON)
// ---------------------------------------------------------------------------

/// Requests sent by frontends to `vinilod`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "req")]
pub enum Request {
    #[serde(rename = "transport")]
    Transport(Transport),
    #[serde(rename = "jumpTo")]
    JumpTo { index: usize },
    #[serde(rename = "snapshot")]
    Snapshot,
    #[serde(rename = "queue")]
    Queue,
    #[serde(rename = "stage")]
    Stage,
    #[serde(rename = "subscribe")]
    Subscribe,
    #[serde(rename = "observe")]
    Observe,
    #[serde(rename = "signIn")]
    SignIn,
    #[serde(rename = "signOut")]
    SignOut,
    #[serde(rename = "browse")]
    Browse {
        view: View,
        #[serde(default)]
        query: String,
        #[serde(default)]
        offset: usize,
        #[serde(default)]
        limit: usize,
        #[serde(default)]
        sort: SortBy,
        #[serde(default)]
        reverse: bool,
    },
    #[serde(rename = "search")]
    Search {
        query: String,
        #[serde(default)]
        filter: CatalogFilter,
        #[serde(default)]
        offset: usize,
    },
    #[serde(rename = "open")]
    Open { kind: PageKind, id: String },
    #[serde(rename = "discover")]
    Discover,
    #[serde(rename = "enqueue")]
    Enqueue {
        ids: Vec<String>,
        #[serde(default)]
        next: bool,
    },
    #[serde(rename = "removeFromQueue")]
    RemoveFromQueue { index: usize },
    #[serde(rename = "moveInQueue")]
    MoveInQueue { from: usize, to: usize },
    #[serde(rename = "clearQueue")]
    ClearQueue,
    #[serde(rename = "write")]
    Write {
        action: WriteAction,
        id: String,
        #[serde(default)]
        playlist_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
    },
    #[serde(rename = "refresh")]
    Refresh,
    #[serde(rename = "play")]
    Play {
        ids: Vec<String>,
        #[serde(default)]
        index: usize,
        #[serde(default)]
        start: PlayMode,
    },
    #[serde(rename = "playFiles")]
    PlayFiles {
        paths: Vec<String>,
        #[serde(default)]
        index: usize,
    },
    #[serde(rename = "lyrics")]
    Lyrics { id: String },
    #[serde(rename = "quit")]
    Quit,
}

/// Playback transport actions flattened under `{"req":"transport", "cmd": ...}`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Transport {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    Seek { position_ms: u64 },
    SetVolume { volume: f64 },
    SetCrossfade { ms: u64 },
    SetVocalLevel { level: f64 },
    SetShuffle { shuffle: bool },
    SetRepeat { mode: RepeatMode },
}

/// Category filter for catalog search queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CatalogFilter {
    #[default]
    All,
    Songs,
    Albums,
    Artists,
    Playlists,
}

impl CatalogFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Songs,
        Self::Albums,
        Self::Artists,
        Self::Playlists,
    ];

    /// Localized label for the filter dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => t(Key::FilterEverything),
            Self::Songs => t(Key::Songs),
            Self::Albums => t(Key::Albums),
            Self::Artists => t(Key::Artists),
            Self::Playlists => t(Key::Playlists),
        }
    }

    /// Apple Music search `types=` query parameter value.
    pub fn types(self) -> &'static str {
        match self {
            Self::All => "songs,albums,artists,playlists",
            Self::Songs => "songs",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Playlists => "playlists",
        }
    }
}

/// Library / playlist write operations requested by frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteAction {
    Favorite,
    Unfavorite,
    AddToLibrary,
    RemoveFromLibrary,
    CreatePlaylist,
    AddToPlaylist,
    RemoveFromPlaylist,
}

/// Library browse tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum View {
    Songs,
    Albums,
    Artists,
    Playlists,
}

/// Detail page targets opened from container rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PageKind {
    Album,
    Artist,
    Playlist,
    LibraryAlbum,
    LibraryArtist,
    LibraryPlaylist,
}

/// User gesture that initiated a `Request::Play`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlayMode {
    #[default]
    Clicked,
    InOrder,
    Shuffled,
}

impl From<PlayMode> for Start {
    fn from(mode: PlayMode) -> Self {
        match mode {
            PlayMode::Clicked => Start::Clicked,
            PlayMode::InOrder => Start::InOrder,
            PlayMode::Shuffled => Start::Shuffled,
        }
    }
}

/// Events broadcast or replied by `vinilod` to connected frontends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum Event {
    #[serde(rename = "snapshot")]
    Snapshot(Snapshot),
    #[serde(rename = "queue")]
    Queue {
        items: Vec<QueueItem>,
        position: usize,
    },
    #[serde(rename = "stage")]
    Stage(Stage),
    #[serde(rename = "rows")]
    Rows {
        view: View,
        entries: Vec<Entry>,
        total: usize,
    },
    #[serde(rename = "results")]
    Results {
        query: String,
        entries: Vec<Entry>,
        offset: usize,
        more: bool,
    },
    #[serde(rename = "page")]
    Page {
        kind: PageKind,
        id: String,
        header: Entry,
        entries: Vec<Entry>,
    },
    #[serde(rename = "discover")]
    Discover(Discover),
    #[serde(rename = "libraryChanged")]
    LibraryChanged,
    #[serde(rename = "libraryRefreshing")]
    LibraryRefreshing { refreshing: bool },
    #[serde(rename = "lyrics")]
    Lyrics {
        id: String,
        lyrics: Option<Lyrics>,
        #[serde(default)]
        error: Option<String>,
    },
    #[serde(rename = "error")]
    Error { detail: String },
}

/// Parsed lyrics payload (timed or unsynced).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Lyrics {
    pub synced: bool,
    pub lines: Vec<LyricLine>,
}

/// Single line of timed or plain lyrics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LyricLine {
    pub start_ms: u64,
    pub text: String,
}

/// Compact queue row projected onto IPC clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QueueItem {
    pub id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
}

impl From<&Item> for QueueItem {
    fn from(item: &Item) -> Self {
        Self {
            id: item.catalog_id.clone().or_else(|| item.id.clone()),
            title: item.title.clone(),
            artist: item.artist.clone(),
            album: item.album.clone(),
            duration_ms: item.duration_ms,
        }
    }
}

/// Player status snapshot pushed to clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub track_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_path: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub playing: bool,
    pub busy: bool,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub can_next: bool,
    pub can_previous: bool,
}

/// High-level daemon readiness stage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(tag = "stage", rename_all = "camelCase")]
pub enum Stage {
    #[default]
    Connecting,
    Ready,
    SignedOut,
    Broken {
        detail: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_replacement_only_when_different() {
        assert!(!source_needs_replace(None, Provider::AppleMusic));
        assert!(!source_needs_replace(
            Some(Provider::Spotify),
            Provider::Spotify
        ));
        assert!(source_needs_replace(
            Some(Provider::AppleMusic),
            Provider::Spotify
        ));
    }

    #[test]
    fn unknown_request_rejected_and_transport_flattened() {
        assert!(serde_json::from_str::<Request>(r#"{"req":"doesNotExist"}"#).is_err());
        let json =
            serde_json::to_string(&Request::Transport(Transport::Seek { position_ms: 4200 }))
                .unwrap();
        assert_eq!(
            json,
            r#"{"req":"transport","cmd":"seek","position_ms":4200}"#
        );
    }

    #[test]
    fn write_playlist_fields_default_for_older_clients() {
        let parsed: Request =
            serde_json::from_str(r#"{"req":"write","action":"favorite","id":"123"}"#).unwrap();
        match parsed {
            Request::Write {
                action,
                id,
                playlist_id,
                name,
            } => {
                assert_eq!(action, WriteAction::Favorite);
                assert_eq!(id, "123");
                assert_eq!(playlist_id, None);
                assert_eq!(name, None);
            }
            _ => panic!("expected Write"),
        }
    }
}
