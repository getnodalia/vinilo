// SPDX-License-Identifier: GPL-3.0-or-later
//! Core `vinilod` orchestrator: Unix IPC server, sidecar supervisor, multi-source playback,
//! library refresh coalescing, hibernation, and slow-subscriber resynchronization.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast};
use tokio::time::{sleep, timeout};

use vinilo_core::artwork::{self, ART_SIZE};
use vinilo_core::catalog::{CATALOG_LIMIT, catalog_rows};
use vinilo_core::catalog_write;
use vinilo_core::discover::{self, Discover};
use vinilo_core::entry::Entry;
use vinilo_core::i18n::{Key, t};
use vinilo_core::ipc::{CatalogFilter, Event, PageKind, Request, Stage, Transport, WriteAction};
use vinilo_core::lastfm;
use vinilo_core::library_cache;
use vinilo_core::listen_history;
use vinilo_core::listen_stats;
use vinilo_core::lyrics;
use vinilo_core::mpris::Mpris;
use vinilo_core::music::client::Client;
use vinilo_core::music::types::{Artwork, Playlist, Track, TrackId};
use vinilo_core::page_cache;
use vinilo_core::player::protocol::{
    Command, Event as PlayerEvent, Item, PlaybackState, Queue, QueueChange,
};
use vinilo_core::player::sidecar::{self, Handle, Incoming};
use vinilo_core::provider::{self, Provider};
use vinilo_core::queue::{Start, index_at, start_index, unresolvable_ids};
use vinilo_core::session::{self, Session};
use vinilo_core::spotify;
use vinilo_core::streams::{self, StreamHit};
use vinilo_core::tidal;
use vinilo_core::unplayable;
use vinilo_core::ytmusic;

use crate::bus;
use crate::heal;
use crate::local::{self, Player as LocalPlayer};
use crate::mixer::Mixer;
use crate::spotify_play::{self, Engine as SpotifyEngine};
use crate::state::Model;
use crate::url_play;
use crate::watchdog::{self, Watch};
use crate::ytdlp;

const BACKLOG: usize = 64;
const TICK_MS: u64 = 500;
const CROSSFADE_TICK_MS: u64 = 40;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const WINDOW_IDLE_TIMEOUT: Duration = Duration::from_secs(1200);
const PARK_TTL: Duration = Duration::from_secs(60);
const IDLE_CHECK: Duration = Duration::from_secs(30);
const LIBRARY_LIMIT: usize = 10_000;
const SPOTIFY_SEARCH_TIMEOUT: Duration = Duration::from_secs(25);
const SPOTIFY_WARM_TIMEOUT: Duration = Duration::from_secs(20);
const SPOTIFY_LIBRARY_DEADLINE: Duration = Duration::from_secs(45);
const NAMED_CATALOG_TIMEOUT: Duration = Duration::from_secs(60);
const LYRICS_TIMEOUT: Duration = Duration::from_secs(10);

/// Pending Last.fm track tracked for scrobble eligibility when playback advances.
pub struct LastFmPending {
    pub artist: String,
    pub title: String,
    pub album: String,
    pub duration_ms: u64,
    pub started_unix: u64,
    pub started_at: Instant,
}

/// Shared single-threaded state owned by `vinilod` across all `LocalSet` tasks.
pub struct Daemon {
    pub model: RefCell<Model>,
    pub sidecar: RefCell<Option<Handle>>,
    pub events: broadcast::Sender<Event>,
    pub restored: Cell<bool>,
    pub restarts: Cell<u32>,
    pub last_queue: RefCell<Option<(Vec<String>, Option<String>)>>,
    pub pending_start: RefCell<Option<String>>,
    pub healed: Cell<bool>,
    pub resume_at: Cell<Option<u64>>,
    pub restart_at: RefCell<Option<String>>,
    pub after_apply: Cell<Option<String>>,
    pub mpris: RefCell<Option<Mpris>>,
    pub refreshing: Cell<Option<u64>>,
    pub authorization_generation: Cell<u64>,
    pub art_for: RefCell<Option<String>>,
    pub clients: Cell<usize>,
    pub observers: Cell<usize>,
    pub idle: Cell<bool>,
    pub wake: Notify,
    pub play_on_wake: Cell<Option<Instant>>,
    pub parked: RefCell<Option<(Instant, Request)>>,
    pub mixer: Option<Mixer>,
    pub local: RefCell<LocalPlayer>,
    pub spotify: RefCell<Option<SpotifyEngine>>,
    pub quitting: Notify,
    pub last_listen: RefCell<Option<String>>,
    pub lastfm_pending: RefCell<Option<LastFmPending>>,
    pub stream_hits: RefCell<HashMap<String, StreamHit>>,
    pub catalog_rest: RefCell<Vec<StreamHit>>,
    pub stream_play_gen: Cell<u64>,
    pub source: Provider,
    pub refresh_again: Cell<bool>,
    pub refresh_dirty: Cell<bool>,
}

impl Daemon {
    fn new(source: Provider, mixer: Option<Mixer>) -> Rc<Self> {
        let (events, _) = broadcast::channel(BACKLOG);
        Rc::new(Self {
            model: RefCell::new(Model::new()),
            sidecar: RefCell::new(None),
            events,
            restored: Cell::new(false),
            restarts: Cell::new(0),
            last_queue: RefCell::new(None),
            pending_start: RefCell::new(None),
            healed: Cell::new(false),
            resume_at: Cell::new(None),
            restart_at: RefCell::new(None),
            after_apply: Cell::new(None),
            mpris: RefCell::new(None),
            refreshing: Cell::new(None),
            authorization_generation: Cell::new(0),
            art_for: RefCell::new(None),
            clients: Cell::new(0),
            observers: Cell::new(0),
            idle: Cell::new(false),
            wake: Notify::new(),
            play_on_wake: Cell::new(None),
            parked: RefCell::new(None),
            mixer,
            local: RefCell::new(LocalPlayer::new()),
            spotify: RefCell::new(None),
            quitting: Notify::new(),
            last_listen: RefCell::new(None),
            lastfm_pending: RefCell::new(None),
            stream_hits: RefCell::new(streams::load_hits()),
            catalog_rest: RefCell::new(Vec::new()),
            stream_play_gen: Cell::new(0),
            source,
            refresh_again: Cell::new(false),
            refresh_dirty: Cell::new(false),
        })
    }

    pub fn send(&self, cmd: Command) {
        if let Some(handle) = self.sidecar.borrow().as_ref() {
            handle.send(cmd);
        } else {
            tracing::debug!(cmd = cmd.name(), "dropped: the sidecar is asleep");
        }
    }

    pub fn windows(&self) -> usize {
        self.clients.get().saturating_sub(self.observers.get())
    }

    pub fn playing(&self) -> bool {
        self.model.borrow().player.state.is_playing()
    }

    pub fn asleep(&self) -> bool {
        self.idle.get() && self.sidecar.borrow().is_none()
    }

    pub fn wake_for_request(&self) -> bool {
        if !self.asleep() {
            return false;
        }
        self.wake.notify_one();
        let should_announce = {
            let mut model = self.model.borrow_mut();
            if model.stage != Stage::Connecting {
                model.stage = Stage::Connecting;
                true
            } else {
                false
            }
        };
        if should_announce {
            self.publish(Event::Stage(Stage::Connecting));
        }
        true
    }

    pub fn publish(&self, event: Event) {
        let _ = self.events.send(event);
    }

    pub fn client(&self) -> Option<Client> {
        let tokens = self.model.borrow().tokens.clone()?;
        Some(Client::new(
            tokens.developer_token,
            tokens.music_user_token,
            tokens.storefront,
        ))
    }

    pub fn publish_snapshot(&self) {
        self.record_listen();
        let snap = self.model.borrow().snapshot();
        self.publish(Event::Snapshot(snap));
        if let Some(mpris) = self.mpris.borrow().as_ref() {
            mpris.update(bus::state(self));
        }
    }

    fn record_listen(&self) {
        let (playing, item, art_path) = {
            let model = self.model.borrow();
            (
                model.player.state.is_playing(),
                model.player.now_playing.clone(),
                model.art_path.clone(),
            )
        };
        if !playing {
            return;
        }
        let Some(item) = item else {
            return;
        };
        let Some(id) = item.catalog_id.clone().or_else(|| item.id.clone()) else {
            return;
        };

        if self.last_listen.borrow().as_deref() == Some(id.as_str()) {
            if let Some(path) = art_path.as_deref() {
                listen_stats::set_artwork_file(&id, path);
            }
            return;
        }
        self.last_listen.replace(Some(id.clone()));

        let public_plays = self
            .stream_hits
            .borrow()
            .get(&id)
            .and_then(|h| h.public_plays);
        let track = Track {
            date_added: String::new(),
            year: String::new(),
            favorite: false,
            in_library: false,
            library_id: None,
            id: TrackId(id.clone()),
            catalog_id: Some(id.clone()),
            title: item.title.clone(),
            artist: item.artist.clone(),
            album: item.album.clone(),
            duration_ms: item.duration_ms,
            track_number: item.track_number,
            artwork: item.artwork_template.clone().map(Artwork::new),
        };

        listen_stats::record_with_public(&track, item.duration_ms.max(1), public_plays);
        if let Some(path) = art_path.as_deref() {
            listen_stats::set_artwork_file(&id, path);
        } else if let Some(template) = item.artwork_template.as_deref() {
            let url = Artwork::new(template).url(ART_SIZE);
            if url.starts_with("http://") || url.starts_with("https://") {
                let cover_id = id.clone();
                tokio::spawn(async move {
                    listen_stats::cache_remote_cover(&cover_id, &url).await;
                });
            }
        }

        self.sync_lastfm(&track);
        listen_history::record(track);
    }

    fn sync_lastfm(&self, track: &Track) {
        let cfg = lastfm::load();
        if !cfg.ready() {
            return;
        }

        if let Some(prev) = self.lastfm_pending.borrow_mut().take() {
            let heard_ms = prev.started_at.elapsed().as_millis() as u64;
            if lastfm::is_scrobble_eligible(heard_ms, prev.duration_ms) {
                let scrobble_cfg = cfg.clone();
                tokio::spawn(async move {
                    let _ = lastfm::scrobble(
                        &scrobble_cfg,
                        &prev.artist,
                        &prev.title,
                        &prev.album,
                        prev.started_unix,
                    )
                    .await;
                });
            }
        }

        let artist = track.artist.clone();
        let title = track.title.clone();
        let album = track.album.clone();
        let duration_ms = track.duration_ms;

        self.lastfm_pending.replace(Some(LastFmPending {
            artist: artist.clone(),
            title: title.clone(),
            album: album.clone(),
            duration_ms,
            started_unix: lastfm::unix_now(),
            started_at: Instant::now(),
        }));

        tokio::spawn(async move {
            let _ = lastfm::update_now_playing(&cfg, &artist, &title, &album).await;
        });
    }
}

struct Observer {
    daemon: Rc<Daemon>,
    counted: bool,
}

impl Observer {
    fn new(daemon: Rc<Daemon>) -> Self {
        Self {
            daemon,
            counted: false,
        }
    }

    fn mark(&mut self) {
        if !self.counted {
            self.counted = true;
            self.daemon.observers.set(self.daemon.observers.get() + 1);
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if self.counted {
            self.daemon
                .observers
                .set(self.daemon.observers.get().saturating_sub(1));
        }
    }
}

fn hibernate_after(windows: usize) -> Duration {
    if windows > 0 {
        WINDOW_IDLE_TIMEOUT
    } else {
        IDLE_TIMEOUT
    }
}

fn is_fresh(at: Instant) -> bool {
    at.elapsed() <= PARK_TTL
}

fn is_stale_socket(err: &std::io::Error) -> bool {
    err.kind() == ErrorKind::ConnectionRefused
}

fn is_observe(line: &str) -> bool {
    matches!(serde_json::from_str::<Request>(line), Ok(Request::Observe))
}

fn is_state(event: &Event) -> bool {
    matches!(
        event,
        Event::Snapshot(_)
            | Event::Queue { .. }
            | Event::Stage(_)
            | Event::LibraryChanged
            | Event::LibraryRefreshing { .. }
            | Event::Discover(_)
    )
}

fn is_musickit_playback(event: &PlayerEvent) -> bool {
    matches!(
        event,
        PlayerEvent::NowPlaying { .. }
            | PlayerEvent::PlaybackState { .. }
            | PlayerEvent::Position { .. }
            | PlayerEvent::Queue(_)
            | PlayerEvent::Modes { .. }
    )
}

fn sidecar_volume(has_mixer: bool, volume: f64) -> Option<Command> {
    (!has_mixer).then(|| Command::SetVolume {
        volume: volume.clamp(0.0, 1.0),
    })
}

fn start_queue(has_mixer: bool, volume: f64, queue: Command) -> Vec<Command> {
    let mut cmds = Vec::with_capacity(2);
    if let Some(vol) = sidecar_volume(has_mixer, volume) {
        cmds.push(vol);
    }
    cmds.push(queue);
    cmds
}

fn command_for(transport: Transport) -> Option<Command> {
    match transport {
        Transport::Play => Some(Command::Play),
        Transport::Pause => Some(Command::Pause),
        Transport::PlayPause => Some(Command::PlayPause),
        Transport::Next => Some(Command::Next),
        Transport::Previous => Some(Command::Previous),
        Transport::Seek { position_ms } => Some(Command::Seek { position_ms }),
        Transport::SetShuffle { shuffle } => Some(Command::SetShuffle { shuffle }),
        Transport::SetRepeat { mode } => Some(Command::SetRepeat { mode }),
        Transport::SetVolume { .. }
        | Transport::SetCrossfade { .. }
        | Transport::SetVocalLevel { .. } => None,
    }
}

fn spotify_fallback_failed(spotify_why: &str, fallback_why: &str) -> String {
    format!("Spotify could not play this track ({spotify_why}); fallback failed: {fallback_why}")
}

fn playlist_write_needs_reread(action: WriteAction) -> bool {
    matches!(
        action,
        WriteAction::AddToPlaylist | WriteAction::RemoveFromPlaylist
    )
}

fn should_park(request: &Request, daemon: &Daemon) -> bool {
    matches!(request, Request::Play { .. } | Request::Enqueue { .. })
        && daemon.source.needs_apple()
        && daemon.asleep()
}

fn needs_opening(daemon: &Daemon) -> bool {
    let player = &daemon.model.borrow().player;
    player.now_playing.is_none() && !player.queue.is_empty()
}

/// Bind the Unix socket, launch background loops, and run the daemon until signaled.
pub async fn run() -> Result<()> {
    let path = vinilo_core::ipc::socket_path()
        .context("XDG_RUNTIME_DIR (or TMPDIR on macOS) is not set")?;

    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        match UnixStream::connect(&path).await {
            Ok(_) => bail!("a daemon is already listening on {}", path.display()),
            Err(err) if is_stale_socket(&err) => {
                tracing::info!(path = %path.display(), "removing stale daemon socket");
                let _ = tokio::fs::remove_file(&path).await;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    let source = provider::load().unwrap_or_default();
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    vinilo_core::ipc::write_runtime_identity(source);

    let local_only = !source.needs_sidecar();
    let mixer = Mixer::start();
    let daemon = Daemon::new(source, mixer);
    let mpris = bus::start(&daemon);
    daemon.mpris.replace(Some(mpris));

    spawn_accept_loop(Rc::clone(&daemon), listener);
    spawn_tick_loop(Rc::clone(&daemon));
    spawn_idle_loop(Rc::clone(&daemon));
    spawn_shutdown_loop(Rc::clone(&daemon));

    if local_only {
        if let Some(locale) = vinilo_core::i18n::load() {
            vinilo_core::i18n::set_current(locale);
        }
        daemon.model.borrow_mut().stage = Stage::Ready;
        daemon.publish(Event::Stage(Stage::Ready));
        if source.is_catalog() {
            hydrate_library_from_cache(&daemon);
            refresh_library(&daemon);
        }
        std::future::pending::<()>().await;
        return Ok(());
    }

    supervise_sidecar(&daemon).await
}

fn spawn_accept_loop(daemon: Rc<Daemon>, listener: UnixListener) {
    tokio::task::spawn_local(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    if daemon.sidecar.borrow().is_none() {
                        daemon.wake.notify_one();
                    }
                    let task_daemon = Rc::clone(&daemon);
                    tokio::task::spawn_local(async move {
                        task_daemon.clients.set(task_daemon.clients.get() + 1);
                        let res = handle_client(stream, Rc::clone(&task_daemon)).await;
                        task_daemon
                            .clients
                            .set(task_daemon.clients.get().saturating_sub(1));
                        if let Err(err) = res {
                            tracing::debug!(error = %err, "client session ended");
                        }
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "IPC accept failed");
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
}

fn spawn_tick_loop(daemon: Rc<Daemon>) {
    tokio::task::spawn_local(async move {
        let mut watch = Watch::default();
        loop {
            let period = if daemon.local.borrow().crossfade_active() {
                CROSSFADE_TICK_MS
            } else {
                TICK_MS
            };
            sleep(Duration::from_millis(period)).await;

            let local_active = daemon.local.borrow().is_active();
            let spotify_active = daemon
                .spotify
                .borrow()
                .as_ref()
                .is_some_and(SpotifyEngine::is_active);

            let mut volume_moved = false;
            if !local_active
                && !spotify_active
                && let Some(outside) = daemon.mixer.as_ref().and_then(Mixer::current)
            {
                let mut model = daemon.model.borrow_mut();
                if (outside - model.volume).abs() > 0.005 {
                    model.volume = outside;
                    volume_moved = true;
                }
            }

            if spotify_active {
                let ended = daemon
                    .spotify
                    .borrow_mut()
                    .as_mut()
                    .is_some_and(SpotifyEngine::poll_ended);
                if ended {
                    let advanced = daemon
                        .spotify
                        .borrow_mut()
                        .as_mut()
                        .and_then(|eng| eng.advance_ended().ok())
                        .unwrap_or(false);
                    if advanced {
                        publish_spotify(&daemon);
                    } else {
                        stop_spotify(&daemon);
                    }
                } else {
                    publish_spotify(&daemon);
                }
                watchdog::check(&daemon, &mut watch);
                continue;
            }

            if local_active {
                let (playing_or_xfade, need_advance) = {
                    let mut local = daemon.local.borrow_mut();
                    local.poll_warm();
                    local.tick_crossfade();
                    let advance = if local.should_begin_crossfade() {
                        local.next().ok().unwrap_or(false)
                    } else if local.ended() {
                        local.advance_ended().ok().unwrap_or(false)
                    } else {
                        false
                    };
                    (local.is_playing() || local.crossfade_active(), advance)
                };
                if need_advance || playing_or_xfade {
                    let pos_ev = daemon.local.borrow().position_event();
                    daemon.model.borrow_mut().player.apply(&pos_ev);
                    publish_local(&daemon);
                } else if volume_moved {
                    daemon.publish_snapshot();
                }
                watchdog::check(&daemon, &mut watch);
                continue;
            }

            let playing = daemon.playing();
            if volume_moved || playing {
                daemon.publish_snapshot();
            }
            watchdog::check(&daemon, &mut watch);
        }
    });
}

fn spawn_idle_loop(daemon: Rc<Daemon>) {
    tokio::task::spawn_local(async move {
        let mut unwanted_since: Option<Instant> = None;
        loop {
            sleep(IDLE_CHECK).await;
            if daemon.sidecar.borrow().is_none() || daemon.playing() {
                unwanted_since = None;
                continue;
            }
            let since = *unwanted_since.get_or_insert_with(Instant::now);
            let windows = daemon.windows();
            if since.elapsed() >= hibernate_after(windows) {
                tracing::info!(windows, "hibernating idle sidecar");
                save_session(&daemon);
                daemon.idle.set(true);
                daemon.sidecar.borrow_mut().take();
                unwanted_since = None;
                if windows == 0 {
                    daemon.model.borrow_mut().stage = Stage::Connecting;
                    daemon.publish(Event::Stage(Stage::Connecting));
                }
            }
        }
    });
}

fn spawn_shutdown_loop(daemon: Rc<Daemon>) {
    tokio::task::spawn_local(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

        tokio::select! {
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match sigint.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = daemon.quitting.notified() => {}
        }

        save_session(&daemon);
        vinilo_core::ipc::release_runtime_if_ours();
        std::process::exit(0);
    });
}

async fn supervise_sidecar(daemon: &Rc<Daemon>) -> Result<()> {
    let mut incoming: Option<tokio::sync::mpsc::UnboundedReceiver<Incoming>> = None;

    loop {
        if let Some(mut rx) = incoming.take() {
            while let Some(msg) = rx.recv().await {
                match msg {
                    Incoming::Event(ev) => on_event(daemon, ev),
                    Incoming::Unparsed(line) => {
                        tracing::warn!(raw = %line, "unparsed sidecar stdout line");
                    }
                    Incoming::Died(reason) => {
                        if daemon.idle.get() {
                            tracing::info!(reason = %reason, "hibernated sidecar stopped");
                        } else {
                            tracing::error!(reason = %reason, "sidecar died unexpectedly");
                            daemon.model.borrow_mut().stage = Stage::Broken {
                                detail: reason.clone(),
                            };
                            daemon.publish(Event::Stage(Stage::Broken { detail: reason }));
                        }
                        break;
                    }
                }
            }

            {
                let mut model = daemon.model.borrow_mut();
                model.player.state = PlaybackState::None;
            }
            daemon.restart_at.replace(None);
            daemon.publish_snapshot();
            save_session(daemon);

            if daemon.idle.replace(false) {
                daemon.wake.notified().await;
                daemon.restarts.set(0);
            }
        }

        let attempt = daemon.restarts.get();
        daemon.restarts.set(attempt.saturating_add(1));
        if attempt > 0 {
            sleep(sidecar::restart_delay(attempt - 1)).await;
        }

        daemon.model.borrow_mut().stage = Stage::Connecting;
        daemon.publish(Event::Stage(Stage::Connecting));

        match sidecar::spawn() {
            Ok((handle, rx)) => {
                daemon.sidecar.replace(Some(handle));
                daemon.restored.set(false);
                daemon.model.borrow_mut().stage = Stage::Connecting;
                incoming = Some(rx);
            }
            Err(err) => {
                let detail = err.to_string();
                tracing::error!(error = %detail, "failed to spawn sidecar");
                daemon.model.borrow_mut().stage = Stage::Broken {
                    detail: detail.clone(),
                };
                daemon.publish(Event::Stage(Stage::Broken { detail }));
            }
        }
    }
}

async fn recv(feed: &mut Option<broadcast::Receiver<Event>>) -> Result<Option<Event>, ()> {
    let Some(rx) = feed.as_mut() else {
        std::future::pending::<()>().await;
        unreachable!();
    };
    match rx.recv().await {
        Ok(event) => Ok(Some(event)),
        Err(broadcast::error::RecvError::Lagged(_)) => Ok(None),
        Err(broadcast::error::RecvError::Closed) => Err(()),
    }
}

fn resync(daemon: &Daemon, feed: &mut Option<broadcast::Receiver<Event>>) -> Vec<Event> {
    let mut answers = Vec::new();
    if let Some(rx) = feed.as_mut() {
        loop {
            match rx.try_recv() {
                Ok(ev) => {
                    if !is_state(&ev) {
                        answers.push(ev);
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
    }

    let (stage, (items, position), snapshot) = {
        let model = daemon.model.borrow();
        (model.stage.clone(), model.queue(), model.snapshot())
    };
    let refreshing = daemon.refreshing.get().is_some();

    let mut out = Vec::with_capacity(answers.len() + 5);
    out.push(Event::Stage(stage));
    out.push(Event::Queue { items, position });
    out.push(Event::Snapshot(snapshot));
    out.push(Event::LibraryChanged);
    out.extend(answers);
    out.push(Event::LibraryRefreshing { refreshing });
    out
}

async fn write_events(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    events: &[Event],
) -> Result<()> {
    for ev in events {
        let mut line = serde_json::to_string(ev)?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn handle_client(stream: UnixStream, daemon: Rc<Daemon>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let mut feed: Option<broadcast::Receiver<Event>> = None;
    let mut observer = Observer::new(Rc::clone(&daemon));

    loop {
        tokio::select! {
            biased;
            next = lines.next_line() => {
                let Some(line) = next? else {
                    return Ok(());
                };
                if line.trim().is_empty() {
                    continue;
                }
                if is_observe(&line) {
                    observer.mark();
                }
                if let Some(reply) = answer(&line, &daemon, &mut feed) {
                    write_events(&mut write_half, &[reply]).await?;
                }
            }
            ev = recv(&mut feed) => {
                match ev {
                    Ok(Some(event)) => write_events(&mut write_half, &[event]).await?,
                    Ok(None) => {
                        let batch = resync(&daemon, &mut feed);
                        write_events(&mut write_half, &batch).await?;
                    }
                    Err(()) => return Ok(()),
                }
            }
        }
    }
}

fn run_parked(daemon: &Rc<Daemon>) -> bool {
    let Some((at, req)) = daemon.parked.borrow_mut().take() else {
        return false;
    };
    if !is_fresh(at) {
        return false;
    }
    let Ok(line) = serde_json::to_string(&req) else {
        return false;
    };
    if let Some(reply) = answer(&line, daemon, &mut None) {
        daemon.publish(reply);
    }
    true
}

fn send_queue(daemon: &Daemon, cmd: Command) {
    let has_mixer = daemon.mixer.is_some();
    let volume = daemon.model.borrow().volume;
    for next in start_queue(has_mixer, volume, cmd) {
        daemon.send(next);
    }
}

fn on_event(daemon: &Rc<Daemon>, event: PlayerEvent) {
    let signed_out = matches!(
        &event,
        PlayerEvent::HookReady {
            authorized: false,
            ..
        } | PlayerEvent::Authorization { authorized: false }
            | PlayerEvent::SignedOut
    );

    match &event {
        PlayerEvent::HookReady { authorized, .. } => {
            daemon.restarts.set(0);
            set_authorization(daemon, *authorized);
        }
        PlayerEvent::Authorization { authorized } => {
            set_authorization(daemon, *authorized);
        }
        PlayerEvent::SignedOut => {
            set_authorization(daemon, false);
        }
        PlayerEvent::HookFailed { detail } => {
            daemon.model.borrow_mut().stage = Stage::Broken {
                detail: detail.clone(),
            };
            daemon.publish(Event::Stage(Stage::Broken {
                detail: detail.clone(),
            }));
        }
        PlayerEvent::Error { detail, .. } => {
            if !retry_without_dead_tracks(daemon, detail) {
                daemon.publish(Event::Error {
                    detail: detail.clone(),
                });
            }
        }
        PlayerEvent::Volume { .. } => {}
        PlayerEvent::LibraryWrite { ok, detail, .. } => {
            if *ok {
                request_library_refresh(daemon);
            } else {
                daemon.publish(Event::Error {
                    detail: detail.clone(),
                });
            }
        }
        PlayerEvent::CmdDone { cmd, .. } => {
            daemon.after_apply.set(Some(cmd.clone()));
        }
        PlayerEvent::Tokens(tokens) => {
            tracing::info!(
                storefront = %tokens.storefront,
                authorized = tokens.authorized,
                has_user_token = tokens.music_user_token.is_some(),
                "received MusicKit tokens"
            );
            let first_usable = {
                let mut model = daemon.model.borrow_mut();
                let had_user = model
                    .tokens
                    .as_ref()
                    .and_then(|t| t.music_user_token.as_ref())
                    .is_some();
                let usable_now = tokens.authorized && tokens.music_user_token.is_some();
                model.tokens = Some(tokens.clone());
                !had_user && usable_now
            };
            if first_usable {
                refresh_library(daemon);
            }
        }
        _ => {}
    }

    if signed_out {
        return;
    }

    if daemon.local.borrow().is_active() && is_musickit_playback(&event) {
        return;
    }

    daemon.model.borrow_mut().player.apply(&event);

    if matches!(
        &event,
        PlayerEvent::Queue(_) | PlayerEvent::NowPlaying { .. }
    ) {
        let (items, position) = daemon.model.borrow().queue();
        daemon.publish(Event::Queue { items, position });
        save_session(daemon);
    }

    if matches!(&event, PlayerEvent::NowPlaying { .. }) {
        heal::resume_position(daemon);
        if let Some(cmd) = restart_selected_occurrence(daemon) {
            daemon.send(cmd);
        }
        fetch_artwork(daemon);
    }

    if let Some(cmd) = daemon.after_apply.take() {
        heal::play_did_nothing(daemon, &cmd);
    }

    heal::verify_start(daemon);
    daemon.publish_snapshot();
}

fn restart_selected_occurrence(daemon: &Daemon) -> Option<Command> {
    let target = daemon.restart_at.borrow().clone()?;
    let (arrived, still_queued) = {
        let player = &daemon.model.borrow().player;
        let arrived = player
            .now_playing
            .as_ref()
            .is_some_and(|item| item.occurrence_id == target);
        let queued = player.queue.iter().any(|item| item.occurrence_id == target);
        (arrived, queued)
    };
    if arrived {
        daemon.restart_at.replace(None);
        return Some(Command::Seek { position_ms: 0 });
    }
    if !still_queued {
        daemon.restart_at.replace(None);
    }
    None
}

fn set_authorization(daemon: &Rc<Daemon>, authorized: bool) {
    let target = if authorized {
        Stage::Ready
    } else {
        Stage::SignedOut
    };
    let stage_changed = daemon.model.borrow().stage != target;
    if stage_changed {
        daemon
            .authorization_generation
            .set(daemon.authorization_generation.get().saturating_add(1));
    }

    if !authorized {
        clear_account_state(daemon);
        return;
    }

    daemon.model.borrow_mut().stage = Stage::Ready;
    daemon.publish(Event::Stage(Stage::Ready));
    daemon.send(Command::Hide);

    if !daemon.restored.replace(true) {
        let should_play = daemon.play_on_wake.take().is_some_and(is_fresh);
        if !run_parked(daemon) {
            restore_session(daemon, should_play);
        }
    }
    refresh_library(daemon);
}

fn clear_account_state(daemon: &Daemon) {
    {
        let mut model = daemon.model.borrow_mut();
        model.clear_account_state();
        model.stage = Stage::SignedOut;
    }
    daemon.last_queue.replace(None);
    daemon.pending_start.replace(None);
    daemon.healed.set(false);
    daemon.resume_at.set(None);
    daemon.restart_at.replace(None);
    daemon.after_apply.set(None);
    daemon.play_on_wake.set(None);
    daemon.parked.replace(None);
    daemon.art_for.replace(None);

    library_cache::clear();
    page_cache::clear();
    discover::clear();
    listen_history::clear();
    listen_stats::clear();
    session::clear();

    daemon.publish(Event::Stage(Stage::SignedOut));
    daemon.publish(Event::Queue {
        items: Vec::new(),
        position: 0,
    });
    daemon.publish_snapshot();
    daemon.publish(Event::LibraryChanged);
}

fn retry_without_dead_tracks(daemon: &Daemon, detail: &str) -> bool {
    let found = unresolvable_ids(detail);
    if found.is_empty() {
        return false;
    }
    let Some((songs, wanted)) = daemon.last_queue.borrow_mut().take() else {
        return false;
    };

    let (newly_dead, remaining) = {
        let mut model = daemon.model.borrow_mut();
        let before = model.dead_ids.len();
        for id in found {
            model.dead_ids.insert(id);
        }
        let added = model.dead_ids.len() - before;
        if added > 0 {
            unplayable::save(&model.dead_ids);
        }
        let filtered: Vec<String> = songs
            .into_iter()
            .filter(|id| !model.dead_ids.contains(id))
            .collect();
        (added, filtered)
    };

    if newly_dead == 0 {
        return false;
    }
    if remaining.is_empty() {
        daemon.publish(Event::Error {
            detail: t(Key::DaemonNoneStreamable).to_owned(),
        });
        return true;
    }

    let pos = start_index(&remaining, wanted.as_ref());
    daemon.pending_start.replace(remaining.get(pos).cloned());
    daemon.last_queue.replace(Some((remaining.clone(), wanted)));
    send_queue(
        daemon,
        Command::SetQueue {
            songs: remaining,
            start_position: pos,
            start_playing: true,
            start_time_ms: 0,
        },
    );
    true
}

fn save_session(daemon: &Daemon) {
    let (songs, position, position_ms) = {
        let player = &daemon.model.borrow().player;
        let ids: Vec<String> = player
            .queue
            .iter()
            .filter_map(|item| item.catalog_id.clone().or_else(|| item.id.clone()))
            .collect();
        (ids, player.queue_position, player.position_ms)
    };
    if songs.is_empty() {
        session::clear();
        return;
    }
    let start = position.min(songs.len().saturating_sub(1));
    session::save(&Session {
        songs,
        start,
        position_ms,
        provider: daemon.source.as_str().to_owned(),
    });
}

fn restore_session(daemon: &Daemon, start_playing: bool) {
    let Some(saved) = session::load() else {
        return;
    };
    if !session::playable_on_current_source(&saved) {
        return;
    }
    let start = saved.start.min(saved.songs.len().saturating_sub(1));
    daemon.send(Command::SetShuffle { shuffle: false });
    daemon
        .pending_start
        .replace(saved.songs.get(start).cloned());
    daemon
        .last_queue
        .replace(Some((saved.songs.clone(), saved.songs.get(start).cloned())));
    send_queue(
        daemon,
        Command::SetQueue {
            songs: saved.songs,
            start_position: start,
            start_playing,
            start_time_ms: saved.position_ms,
        },
    );
}

fn fetch_artwork(daemon: &Rc<Daemon>) {
    let template = daemon
        .model
        .borrow()
        .player
        .now_playing
        .as_ref()
        .and_then(|item| item.artwork_template.clone());

    if *daemon.art_for.borrow() == template {
        return;
    }
    daemon.art_for.replace(template.clone());

    let Some(template) = template else {
        daemon.model.borrow_mut().art_path = None;
        return;
    };

    let art = Artwork::new(template.clone());
    if let Some(cached) = artwork::cache_path(&art, ART_SIZE)
        && cached.is_file()
    {
        daemon.model.borrow_mut().art_path = Some(cached);
        return;
    }

    daemon.model.borrow_mut().art_path = None;
    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        if let Ok(path) = artwork::fetch(art, ART_SIZE).await
            && weak.art_for.borrow().as_deref() == Some(template.as_str())
        {
            weak.model.borrow_mut().art_path = Some(path);
            weak.publish_snapshot();
        }
    });
}

// ---------------------------------------------------------------------------
// Library refresh coalescing and multi-source fetchers
// ---------------------------------------------------------------------------

fn begin_library_refresh(daemon: &Daemon) -> Option<u64> {
    let epoch = daemon.authorization_generation.get();
    if daemon.refreshing.get() == Some(epoch) {
        return None;
    }
    daemon.refreshing.set(Some(epoch));
    daemon.publish(Event::LibraryRefreshing { refreshing: true });
    Some(epoch)
}

fn finish_library_refresh(daemon: &Daemon, generation: u64) -> bool {
    let is_current = daemon.authorization_generation.get() == generation;
    if daemon.refreshing.get() == Some(generation) {
        daemon.refreshing.set(None);
        if is_current {
            daemon.publish(Event::LibraryRefreshing { refreshing: false });
        }
        return is_current;
    }
    false
}

fn finish_and_maybe_chain(daemon: &Rc<Daemon>, generation: u64, applied: bool) {
    finish_library_refresh(daemon, generation);
    let dirty = daemon.refresh_dirty.replace(false);
    let again = daemon.refresh_again.replace(false);
    if daemon.refreshing.get().is_some() {
        return;
    }
    if dirty || (again && !applied) {
        refresh_library(daemon);
    }
}

fn request_library_refresh(daemon: &Rc<Daemon>) {
    if daemon.refreshing.get().is_some() {
        daemon.refresh_dirty.set(true);
    } else {
        refresh_library(daemon);
    }
}

fn hydrate_library_from_cache(daemon: &Daemon) {
    let lib = crate::library::Library::from_cache();
    if !lib.is_empty() {
        remember_tracks_as_hits(daemon, &lib.tracks);
        daemon.model.borrow_mut().library = lib;
        daemon.publish(Event::LibraryChanged);
    }
}

fn remember_tracks_as_hits(daemon: &Daemon, tracks: &[Track]) {
    let hits = spotify::hits_from_songs(tracks);
    if hits.is_empty() {
        return;
    }
    let mut map = daemon.stream_hits.borrow_mut();
    for hit in hits {
        map.insert(hit.id.clone(), hit);
    }
}

fn remember_hits(daemon: &Daemon, hits: &[StreamHit]) {
    if hits.is_empty() {
        return;
    }
    let mut map = daemon.stream_hits.borrow_mut();
    for hit in hits {
        map.insert(hit.id.clone(), hit.clone());
    }
    streams::save_hits(&map);
}

fn apply_partial_catalog_library(
    daemon: &Daemon,
    songs: &[Track],
    albums: &[vinilo_core::music::types::Album],
    artists: &[vinilo_core::music::types::Artist],
    playlists: &[Playlist],
) {
    if !library_cache::load().is_empty() {
        return;
    }
    let mut model = daemon.model.borrow_mut();
    if !songs.is_empty() {
        model.library.tracks = songs.to_vec();
    }
    if !albums.is_empty() {
        model.library.albums = albums.to_vec();
    }
    if !artists.is_empty() {
        model.library.artists = artists.to_vec();
    }
    if !playlists.is_empty() {
        model.library.playlists = playlists.to_vec();
    }
    library_cache::save(
        &model.library.tracks,
        &model.library.albums,
        &model.library.artists,
        &model.library.playlists,
    );
    drop(model);
    daemon.publish(Event::LibraryChanged);
}

fn apply_catalog_library(
    daemon: &Rc<Daemon>,
    songs: Vec<Track>,
    albums: Vec<vinilo_core::music::types::Album>,
    artists: Vec<vinilo_core::music::types::Artist>,
    playlists: Vec<Playlist>,
) {
    remember_tracks_as_hits(daemon, &songs);
    {
        let mut model = daemon.model.borrow_mut();
        if !songs.is_empty() {
            model.library.tracks = songs;
        }
        if !albums.is_empty() {
            model.library.albums = albums;
        }
        if !artists.is_empty() {
            model.library.artists = artists;
        }
        if !playlists.is_empty() {
            model.library.playlists = playlists;
        }
        library_cache::save(
            &model.library.tracks,
            &model.library.albums,
            &model.library.artists,
            &model.library.playlists,
        );
    }
    daemon.publish(Event::LibraryChanged);
    fetch_discover(daemon);
}

fn refresh_library(daemon: &Rc<Daemon>) {
    match daemon.source {
        Provider::AppleMusic => refresh_apple_library(daemon),
        Provider::Spotify => refresh_spotify_library(daemon),
        Provider::YoutubeMusic => refresh_named_catalog(daemon, "youtube music"),
        Provider::Tidal => refresh_named_catalog(daemon, "tidal"),
        Provider::Local => {}
    }
}

fn refresh_apple_library(daemon: &Rc<Daemon>) {
    let Some(client) = daemon.client() else {
        return;
    };
    let Some(epoch) = begin_library_refresh(daemon) else {
        return;
    };

    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let (songs, albums, artists, playlists) = tokio::join!(
            client.all_library_songs(LIBRARY_LIMIT),
            client.all_library_albums(LIBRARY_LIMIT),
            client.all_library_artists(LIBRARY_LIMIT),
            client.all_library_playlists(LIBRARY_LIMIT),
        );

        if weak.authorization_generation.get() != epoch {
            finish_and_maybe_chain(&weak, epoch, false);
            return;
        }

        match (songs, albums, artists, playlists) {
            (Ok(songs), Ok(albums), Ok(artists), Ok(playlists)) => {
                library_cache::save(&songs, &albums, &artists, &playlists);
                {
                    let mut model = weak.model.borrow_mut();
                    model.library.tracks = songs;
                    model.library.albums = albums;
                    model.library.artists = artists;
                    model.library.playlists = playlists;
                }
                weak.publish(Event::LibraryChanged);
                finish_and_maybe_chain(&weak, epoch, true);
            }
            (s, a, ar, p) => {
                for err in [s.err(), a.err(), ar.err(), p.err()].into_iter().flatten() {
                    tracing::warn!(error = %err, "Apple library refresh failed");
                }
                finish_and_maybe_chain(&weak, epoch, false);
            }
        }
    });
}

fn refresh_spotify_library(daemon: &Rc<Daemon>) {
    let Some(epoch) = begin_library_refresh(daemon) else {
        return;
    };
    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let http = streams::http_long();
        if let Ok(Err(err)) = timeout(SPOTIFY_WARM_TIMEOUT, spotify::warm_session(&http)).await {
            tracing::warn!(error = %err, "Spotify session warm failed");
            if weak.model.borrow().library.is_empty() && library_cache::load().is_empty() {
                weak.publish(Event::Error {
                    detail: err.to_string(),
                });
            }
        }

        let mut applied = false;
        for delay in [0u64, 4, 12] {
            if delay > 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            if let Some(cool) = spotify::cooldown_left() {
                sleep(cool.min(Duration::from_secs(90))).await;
            }
            if spotify::cooling_down() {
                continue;
            }

            let progress_ref = Rc::clone(&weak);
            let res = timeout(
                SPOTIFY_LIBRARY_DEADLINE,
                spotify::library_progress(&http, move |s, a, ar, p| {
                    apply_partial_catalog_library(&progress_ref, s, a, ar, p);
                }),
            )
            .await;

            match res {
                Ok(Ok(lib)) => {
                    apply_catalog_library(&weak, lib.songs, lib.albums, lib.artists, lib.playlists);
                    applied = true;
                    break;
                }
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "Spotify library refresh failed");
                    if !library_cache::load().is_empty() {
                        applied = true;
                        break;
                    }
                }
                Err(_) => {
                    tracing::warn!("Spotify library refresh timed out");
                    if !library_cache::load().is_empty() {
                        applied = true;
                        break;
                    }
                }
            }
        }

        finish_and_maybe_chain(&weak, epoch, applied);
    });
}

fn refresh_named_catalog(daemon: &Rc<Daemon>, label: &'static str) {
    let Some(epoch) = begin_library_refresh(daemon) else {
        return;
    };
    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let http = streams::http_long();
        let fetched = match weak.source {
            Provider::YoutubeMusic => timeout(NAMED_CATALOG_TIMEOUT, ytmusic::library(&http)).await,
            Provider::Tidal => timeout(NAMED_CATALOG_TIMEOUT, tidal::library(&http)).await,
            _ => {
                finish_and_maybe_chain(&weak, epoch, false);
                return;
            }
        };

        match fetched {
            Ok(Ok(lib))
                if !(lib.songs.is_empty()
                    && lib.albums.is_empty()
                    && lib.artists.is_empty()
                    && lib.playlists.is_empty()) =>
            {
                apply_catalog_library(&weak, lib.songs, lib.albums, lib.artists, lib.playlists);
                finish_and_maybe_chain(&weak, epoch, true);
            }
            Ok(Ok(_)) => {
                fetch_discover(&weak);
                finish_and_maybe_chain(&weak, epoch, false);
            }
            Ok(Err(err)) => {
                tracing::warn!(source = label, error = %err, "catalog library refresh failed");
                if library_cache::load().is_empty() && label != "youtube music" {
                    weak.publish(Event::Error {
                        detail: err.to_string(),
                    });
                }
                fetch_discover(&weak);
                finish_and_maybe_chain(&weak, epoch, false);
            }
            Err(_) => {
                tracing::warn!(source = label, "catalog library refresh timed out");
                if library_cache::load().is_empty() && label != "youtube music" {
                    weak.publish(Event::Error {
                        detail: t(Key::CatalogLibraryFailed).to_owned(),
                    });
                }
                fetch_discover(&weak);
                finish_and_maybe_chain(&weak, epoch, false);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Request dispatch and transport routing
// ---------------------------------------------------------------------------

fn answer(
    line: &str,
    daemon: &Rc<Daemon>,
    feed: &mut Option<broadcast::Receiver<Event>>,
) -> Option<Event> {
    let request: Request = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(err) => {
            tracing::warn!(error = %err, raw = %line, "unreadable client request");
            return Some(Event::Error {
                detail: format!("unreadable request: {err}"),
            });
        }
    };

    if should_park(&request, daemon) {
        daemon.parked.replace(Some((Instant::now(), request)));
        daemon.wake_for_request();
        return None;
    }

    match request {
        Request::Subscribe | Request::Observe => {
            if feed.is_none() {
                *feed = Some(daemon.events.subscribe());
            }
            if !daemon.model.borrow().library.is_empty() {
                daemon.publish(Event::LibraryChanged);
            }
            if daemon.refreshing.get().is_some() {
                daemon.publish(Event::LibraryRefreshing { refreshing: true });
            }
            Some(Event::Snapshot(daemon.model.borrow().snapshot()))
        }
        Request::Snapshot => Some(Event::Snapshot(daemon.model.borrow().snapshot())),
        Request::Stage => Some(Event::Stage(daemon.model.borrow().stage.clone())),
        Request::Queue => {
            let (items, position) = daemon.model.borrow().queue();
            Some(Event::Queue { items, position })
        }
        Request::Browse {
            view,
            query,
            offset,
            limit,
            sort,
            reverse,
        } => {
            let (entries, total) = daemon
                .model
                .borrow()
                .library
                .browse(view, &query, offset, limit, sort, reverse);
            Some(Event::Rows {
                view,
                entries,
                total,
            })
        }
        Request::SignIn => {
            daemon.send(Command::ShowLogin);
            None
        }
        Request::SignOut => {
            daemon.send(Command::SignOut);
            None
        }
        Request::Quit => {
            if daemon.windows() > 1 {
                Some(Event::Error {
                    detail: t(Key::DaemonClientStillOpen).to_owned(),
                })
            } else {
                daemon.quitting.notify_one();
                None
            }
        }
        Request::Transport(transport) => {
            route_transport(daemon, transport);
            None
        }
        Request::JumpTo { index } => handle_jump(daemon, index),
        Request::Play { ids, index, start } => handle_play(daemon, ids, index, start.into()),
        Request::PlayFiles { paths, index } => handle_play_files(daemon, paths, index),
        Request::Enqueue { ids, next } => handle_enqueue(daemon, ids, next),
        Request::RemoveFromQueue { index } => handle_remove_from_queue(daemon, index),
        Request::MoveInQueue { from, to } => handle_move_in_queue(daemon, from, to),
        Request::ClearQueue => {
            handle_clear_queue(daemon);
            None
        }
        Request::Refresh => {
            if daemon.refreshing.get().is_some() {
                daemon.refresh_again.set(true);
                daemon.publish(Event::LibraryRefreshing { refreshing: true });
            } else {
                refresh_library(daemon);
            }
            None
        }
        Request::Search {
            query,
            filter,
            offset,
        } => {
            handle_search(daemon, query, filter, offset);
            None
        }
        Request::Open { kind, id } => {
            handle_open(daemon, kind, id);
            None
        }
        Request::Discover => {
            fetch_discover(daemon);
            None
        }
        Request::Write {
            action,
            id,
            playlist_id,
            name,
        } => {
            handle_write(daemon, action, id, playlist_id, name);
            None
        }
        Request::Lyrics { id } => {
            handle_lyrics(daemon, id);
            None
        }
    }
}

/// Route a transport control to Spotify, local rodio, or the Apple Music sidecar.
pub fn route_transport(daemon: &Rc<Daemon>, transport: Transport) {
    let local_active = daemon.local.borrow().is_active();
    let spotify_active = daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active);

    if local_active || spotify_active || daemon.source.is_catalog() {
        route_local_transport(daemon, transport);
        return;
    }

    if matches!(
        transport,
        Transport::Play
            | Transport::PlayPause
            | Transport::Next
            | Transport::Previous
            | Transport::Seek { .. }
    ) && daemon.wake_for_request()
    {
        if matches!(transport, Transport::Play | Transport::PlayPause) {
            daemon.play_on_wake.set(Some(Instant::now()));
        } else {
            daemon.publish(Event::Error {
                detail: t(Key::Connecting).to_owned(),
            });
        }
        return;
    }

    if matches!(
        transport,
        Transport::Next | Transport::Previous | Transport::Seek { .. }
    ) {
        daemon.restart_at.replace(None);
    }

    match transport {
        Transport::Play | Transport::PlayPause => {
            let vol = daemon.model.borrow().volume;
            if let Some(vol_cmd) = sidecar_volume(daemon.mixer.is_some(), vol) {
                daemon.send(vol_cmd);
            }
            if needs_opening(daemon) {
                let index = daemon.model.borrow().player.queue_position;
                daemon.send(Command::ChangeToIndex { index });
            }
            if let Some(cmd) = command_for(transport) {
                daemon.send(cmd);
            }
        }
        Transport::SetVolume { volume } => {
            let clamped = volume.clamp(0.0, 1.0);
            if let Some(mixer) = daemon.mixer.as_ref() {
                mixer.set(clamped);
            } else if let Some(cmd) = sidecar_volume(false, clamped) {
                daemon.send(cmd);
            }
            daemon.model.borrow_mut().volume = clamped;
            daemon.publish_snapshot();
        }
        Transport::Seek { position_ms } => {
            daemon.model.borrow_mut().player.seeked_to(position_ms);
            daemon.publish_snapshot();
            daemon.send(Command::Seek { position_ms });
        }
        Transport::SetCrossfade { ms } => {
            daemon.local.borrow_mut().set_crossfade_ms(ms);
        }
        Transport::SetVocalLevel { level } => {
            daemon.local.borrow_mut().set_vocal_level(level);
        }
        other => {
            if let Some(cmd) = command_for(other) {
                daemon.send(cmd);
            }
        }
    }
}

fn route_local_transport(daemon: &Rc<Daemon>, transport: Transport) {
    let spotify_active = daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active);

    if spotify_active {
        let mut stop = false;
        if let Some(eng) = daemon.spotify.borrow_mut().as_mut() {
            match transport {
                Transport::Play => eng.play(),
                Transport::Pause => eng.pause(),
                Transport::PlayPause => {
                    if eng.is_playing() {
                        eng.pause();
                    } else {
                        eng.play();
                    }
                }
                Transport::Next => {
                    if !eng.next().unwrap_or(false) {
                        stop = true;
                    }
                }
                Transport::Previous => {
                    let _ = eng.previous();
                }
                Transport::Seek { position_ms } => {
                    eng.seek(position_ms);
                    daemon.model.borrow_mut().player.seeked_to(position_ms);
                }
                Transport::SetVolume { volume } => {
                    let clamped = volume.clamp(0.0, 1.0);
                    eng.set_volume(clamped);
                    daemon.model.borrow_mut().volume = clamped;
                }
                Transport::SetVocalLevel { level } => {
                    eng.set_vocal_level(level);
                    daemon.local.borrow_mut().set_vocal_level(level);
                }
                Transport::SetRepeat { mode } => {
                    eng.set_repeat(mode);
                    daemon.model.borrow_mut().player.repeat = mode;
                }
                Transport::SetShuffle { shuffle } => {
                    daemon.model.borrow_mut().player.shuffle = shuffle;
                }
                Transport::SetCrossfade { ms } => {
                    daemon.local.borrow_mut().set_crossfade_ms(ms);
                }
            }
        }
        if stop {
            stop_spotify(daemon);
        } else {
            publish_spotify(daemon);
        }
        return;
    }

    let mut need_pull_next = false;
    {
        let mut local = daemon.local.borrow_mut();
        match transport {
            Transport::Play => local.play(),
            Transport::Pause => local.pause(),
            Transport::PlayPause => local.play_pause(),
            Transport::Next => match local.next() {
                Ok(true) => {}
                Ok(false) => need_pull_next = true,
                Err(err) => daemon.publish(Event::Error { detail: err }),
            },
            Transport::Previous => {
                if let Err(err) = local.previous() {
                    daemon.publish(Event::Error { detail: err });
                }
            }
            Transport::Seek { position_ms } => {
                local.seek(position_ms);
                daemon.model.borrow_mut().player.seeked_to(position_ms);
            }
            Transport::SetVolume { volume } => {
                let clamped = volume.clamp(0.0, 1.0);
                local.set_volume(clamped);
                daemon.model.borrow_mut().volume = clamped;
            }
            Transport::SetCrossfade { ms } => local.set_crossfade_ms(ms),
            Transport::SetVocalLevel { level } => local.set_vocal_level(level),
            Transport::SetShuffle { shuffle } => {
                local.set_shuffle(shuffle);
                daemon.model.borrow_mut().player.shuffle = local.shuffle();
            }
            Transport::SetRepeat { mode } => {
                local.set_repeat(mode);
                daemon.model.borrow_mut().player.repeat = local.repeat();
            }
        }
    }

    if need_pull_next {
        pull_next_catalog(daemon);
    } else if daemon.local.borrow().is_active() {
        publish_local(daemon);
    } else {
        daemon.publish_snapshot();
    }
}

fn handle_jump(daemon: &Rc<Daemon>, index: usize) -> Option<Event> {
    if daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active)
    {
        let res = daemon
            .spotify
            .borrow_mut()
            .as_mut()
            .map(|eng| eng.jump(index));
        return match res {
            Some(Ok(())) => {
                publish_spotify(daemon);
                None
            }
            Some(Err(err)) => Some(Event::Error {
                detail: err.to_string(),
            }),
            None => None,
        };
    }

    if daemon.local.borrow().is_active() {
        return match daemon.local.borrow_mut().jump(index) {
            Ok(()) => {
                publish_local(daemon);
                None
            }
            Err(detail) => Some(Event::Error { detail }),
        };
    }

    daemon.pending_start.replace(None);
    daemon.restart_at.replace(None);
    daemon.send(Command::ChangeToIndex { index });
    if !daemon.playing() {
        daemon.send(Command::Play);
    }
    None
}

fn handle_play(daemon: &Rc<Daemon>, ids: Vec<String>, index: usize, start: Start) -> Option<Event> {
    if daemon.source.is_catalog() {
        play_streams(daemon, ids, index, start);
        return None;
    }

    let songs: Vec<String> = ids
        .into_iter()
        .filter(|id| !StreamHit::is_stream_id(id))
        .collect();
    if songs.is_empty() {
        return Some(Event::Error {
            detail: t(Key::DaemonOtherSource).to_owned(),
        });
    }

    if daemon.source.needs_apple() && daemon.sidecar.borrow().is_none() {
        daemon.wake.notify_one();
        return Some(Event::Error {
            detail: t(Key::Connecting).to_owned(),
        });
    }

    stop_local(daemon);
    play_apple(daemon, &songs, index, start);
    None
}

fn play_apple(daemon: &Daemon, songs: &[String], index: usize, start: Start) {
    let live: Vec<String> = {
        let dead = &daemon.model.borrow().dead_ids;
        songs
            .iter()
            .filter(|id| !dead.contains(*id))
            .cloned()
            .collect()
    };
    if live.is_empty() {
        daemon.publish(Event::Error {
            detail: t(Key::DaemonNothingStreamable).to_owned(),
        });
        return;
    }

    let start_pos = index.min(live.len().saturating_sub(1));
    let wanted = live.get(start_pos).cloned();

    let (same_queue, jump_target) = {
        let player = &daemon.model.borrow().player;
        let same = vinilo_core::queue::holds(&player.queue, &live);
        let target = wanted
            .as_deref()
            .and_then(|id| index_at(&player.queue, start_pos, id));
        (same, target)
    };

    if same_queue && !start.reorders() {
        if let Some(mode) = start.mode(false) {
            daemon.send(Command::SetShuffle { shuffle: mode });
        }
        if let Some(idx) = jump_target {
            daemon.send(Command::ChangeToIndex { index: idx });
            daemon.send(Command::Play);
            return;
        }
    }

    if let Some(mode) = start.mode(true) {
        daemon.send(Command::SetShuffle { shuffle: mode });
    }
    daemon.pending_start.replace(if start.reorders() {
        None
    } else {
        wanted.clone()
    });
    daemon.last_queue.replace(Some((live.clone(), wanted)));
    send_queue(
        daemon,
        Command::SetQueue {
            songs: live,
            start_position: start_pos,
            start_playing: true,
            start_time_ms: 0,
        },
    );
}

fn handle_play_files(daemon: &Rc<Daemon>, paths: Vec<String>, index: usize) -> Option<Event> {
    daemon.catalog_rest.borrow_mut().clear();
    if daemon.sidecar.borrow().is_some() {
        daemon.send(Command::Pause);
    }
    stop_spotify(daemon);

    let volume = daemon.model.borrow().volume;
    let file_paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let res = {
        let mut local = daemon.local.borrow_mut();
        local.set_volume(volume);
        local.play_paths(file_paths, index)
    };
    match res {
        Ok(()) => {
            daemon.art_for.replace(None);
            publish_local(daemon);
            None
        }
        Err(detail) => Some(Event::Error { detail }),
    }
}

fn handle_enqueue(daemon: &Rc<Daemon>, ids: Vec<String>, next: bool) -> Option<Event> {
    if daemon.source.is_catalog() {
        let hits: Vec<StreamHit> = ids
            .iter()
            .map(|id| resolve_stream_hit(daemon, id))
            .collect();
        if daemon
            .spotify
            .borrow()
            .as_ref()
            .is_some_and(SpotifyEngine::is_active)
        {
            if let Some(eng) = daemon.spotify.borrow_mut().as_mut() {
                if next {
                    eng.insert_next(hits);
                } else {
                    eng.append(hits);
                }
            }
            publish_spotify(daemon);
            return None;
        }
        if daemon.local.borrow().is_active() {
            if next {
                let mut rest = daemon.catalog_rest.borrow_mut();
                for hit in hits.into_iter().rev() {
                    rest.insert(0, hit);
                }
            } else {
                daemon.catalog_rest.borrow_mut().extend(hits);
            }
            return None;
        }
        play_streams(daemon, ids, 0, Start::InOrder);
        return None;
    }

    if daemon.local.borrow().is_active() {
        return Some(Event::Error {
            detail: t(Key::DaemonNoAppleToFile).to_owned(),
        });
    }

    let songs: Vec<String> = {
        let dead = &daemon.model.borrow().dead_ids;
        ids.into_iter()
            .filter(|id| !StreamHit::is_stream_id(id) && !dead.contains(id))
            .collect()
    };
    if songs.is_empty() {
        return Some(Event::Error {
            detail: t(Key::DaemonNothingStreamable).to_owned(),
        });
    }

    let cmd = if next {
        Command::PlayNext { songs }
    } else {
        Command::PlayLater { songs }
    };
    daemon.send(cmd);
    None
}

fn handle_remove_from_queue(daemon: &Rc<Daemon>, index: usize) -> Option<Event> {
    if daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active)
    {
        let res = daemon
            .spotify
            .borrow_mut()
            .as_mut()
            .map(|eng| eng.remove(index));
        return match res {
            Some(Ok(())) => {
                publish_spotify(daemon);
                None
            }
            Some(Err(err)) => Some(Event::Error {
                detail: err.to_string(),
            }),
            None => None,
        };
    }

    if daemon.local.borrow().is_active() {
        return match daemon.local.borrow_mut().remove(index) {
            Ok(()) => {
                publish_local(daemon);
                None
            }
            Err(detail) => Some(Event::Error { detail }),
        };
    }

    let is_playing_slot = {
        let player = &daemon.model.borrow().player;
        !player.queue.is_empty() && index == player.queue_position
    };
    if is_playing_slot {
        return Some(Event::Error {
            detail: t(Key::DaemonCantRemovePlaying).to_owned(),
        });
    }
    daemon.send(Command::RemoveFromQueue { index });
    None
}

fn handle_move_in_queue(daemon: &Rc<Daemon>, from: usize, to: usize) -> Option<Event> {
    if daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active)
    {
        let res = daemon
            .spotify
            .borrow_mut()
            .as_mut()
            .map(|eng| eng.move_item(from, to));
        return match res {
            Some(Ok(())) => {
                publish_spotify(daemon);
                None
            }
            Some(Err(err)) => Some(Event::Error {
                detail: err.to_string(),
            }),
            None => None,
        };
    }

    if daemon.local.borrow().is_active() {
        return match daemon.local.borrow_mut().move_item(from, to) {
            Ok(()) => {
                publish_local(daemon);
                None
            }
            Err(detail) => Some(Event::Error { detail }),
        };
    }

    if daemon.model.borrow_mut().player.move_item(from, to) {
        daemon.send(Command::MoveInQueue { from, to });
        let (items, position) = daemon.model.borrow().queue();
        return Some(Event::Queue { items, position });
    }
    None
}

fn handle_clear_queue(daemon: &Rc<Daemon>) {
    let spotify_active = daemon
        .spotify
        .borrow()
        .as_ref()
        .is_some_and(SpotifyEngine::is_active);
    if daemon.local.borrow().is_active() || spotify_active {
        stop_local(daemon);
        stop_spotify(daemon);
        daemon.publish(Event::Queue {
            items: Vec::new(),
            position: 0,
        });
        daemon.publish_snapshot();
        return;
    }

    daemon.send(Command::ClearQueue);
    daemon.last_queue.replace(None);
    daemon.pending_start.replace(None);
    session::clear();
}

// ---------------------------------------------------------------------------
// Local / Spotify / Stream playback orchestration
// ---------------------------------------------------------------------------

fn stop_local(daemon: &Daemon) {
    daemon.catalog_rest.borrow_mut().clear();
    if daemon.local.borrow().is_active() {
        daemon.local.borrow_mut().stop();
        let mut model = daemon.model.borrow_mut();
        model.player = vinilo_core::player::PlayerState::new();
        model.art_path = None;
        daemon.art_for.replace(None);
    }
}

fn stop_spotify(daemon: &Daemon) {
    if let Some(mut eng) = daemon.spotify.borrow_mut().take() {
        eng.stop();
        let mut model = daemon.model.borrow_mut();
        model.player = vinilo_core::player::PlayerState::new();
        model.art_path = None;
        daemon.art_for.replace(None);
        daemon.publish(Event::Queue {
            items: Vec::new(),
            position: 0,
        });
        daemon.publish_snapshot();
    }
}

fn cut_catalogue_playback(daemon: &Daemon) {
    daemon.catalog_rest.borrow_mut().clear();
    if daemon.local.borrow().is_active() {
        daemon.local.borrow_mut().stop();
    }
    if let Some(mut eng) = daemon.spotify.borrow_mut().take() {
        eng.stop();
    }
}

fn publish_local(daemon: &Rc<Daemon>) {
    let (now_ev, state_ev, pos_ev, art_path) = {
        let local = daemon.local.borrow();
        (
            local.now_playing_event(),
            local.playback_event(),
            local.position_event(),
            local.art_path(),
        )
    };
    {
        let mut model = daemon.model.borrow_mut();
        model.player.apply(&now_ev);
        model.player.apply(&state_ev);
        model.player.apply(&pos_ev);
        if art_path.is_some() {
            model.art_path = art_path;
        }
    }
    if daemon.model.borrow().art_path.is_none() {
        fetch_artwork(daemon);
    }
    let (items, position) = daemon.model.borrow().queue();
    daemon.publish(Event::Queue { items, position });
    daemon.publish_snapshot();
}

fn hit_to_item(hit: &StreamHit, idx: usize) -> Item {
    Item {
        occurrence_id: format!("stream:{idx}:{}", hit.id),
        id: Some(hit.id.clone()),
        catalog_id: Some(hit.id.clone()),
        title: hit.title.clone(),
        artist: hit.artist.clone(),
        album: hit.album.clone(),
        duration_ms: hit.duration_ms,
        track_number: 0,
        artwork_template: hit.artwork.clone(),
    }
}

fn publish_spotify(daemon: &Rc<Daemon>) {
    let events = {
        let sp = daemon.spotify.borrow();
        let Some(eng) = sp.as_ref() else {
            return;
        };
        let queue_items: Vec<Item> = eng
            .queue()
            .iter()
            .enumerate()
            .map(|(i, h)| hit_to_item(h, i))
            .collect();
        let pos = eng.index();
        let current = queue_items.get(pos).cloned();
        let dur = current.as_ref().map_or(0, |i| i.duration_ms);
        let state = if eng.is_playing() {
            PlaybackState::Playing
        } else {
            PlaybackState::Paused
        };
        let repeat = eng.repeat();
        (
            PlayerEvent::NowPlaying {
                item: current,
                queue: Queue {
                    reason: QueueChange::Position,
                    position: pos as i64,
                    items: queue_items,
                },
            },
            PlayerEvent::PlaybackState { state },
            PlayerEvent::Position {
                position_ms: eng.position_ms(),
                duration_ms: dur,
            },
            repeat,
        )
    };
    {
        let mut model = daemon.model.borrow_mut();
        model.player.apply(&events.0);
        model.player.apply(&events.1);
        model.player.apply(&events.2);
        model.player.repeat = events.3;
    }
    fetch_artwork(daemon);
    let (items, position) = daemon.model.borrow().queue();
    daemon.publish(Event::Queue { items, position });
    daemon.publish_snapshot();
}

fn resolve_stream_hit(daemon: &Daemon, id: &str) -> StreamHit {
    if let Some(hit) = daemon.stream_hits.borrow().get(id) {
        return hit.clone();
    }
    StreamHit {
        id: id.to_owned(),
        title: id.to_owned(),
        artist: String::new(),
        album: String::new(),
        duration_ms: 0,
        artwork: id.strip_prefix("yt:").map(streams::youtube_thumb),
        public_plays: None,
        play_query: id.to_owned(),
    }
}

async fn hydrate_hit(hit: StreamHit) -> StreamHit {
    if !streams::title_is_raw_id(&hit.id, &hit.title) {
        return hit;
    }
    let http = streams::http_long();
    if hit.id.starts_with("sp:") {
        if let Ok(full) = spotify::track_hit(&http, &hit.id).await {
            return full;
        }
    } else if hit.id.starts_with("yt:")
        && let Ok(full) = ytmusic::video_hit(&http, &hit.id).await
    {
        return full;
    }
    hit
}

async fn fetch_stream_audio(hit: &StreamHit) -> Result<PathBuf, String> {
    let dir = vinilo_core::paths::cache_dir()
        .ok_or_else(|| t(Key::DaemonNoCacheDir).to_owned())?
        .join("streams");
    let _ = tokio::fs::create_dir_all(&dir).await;

    if hit.id.starts_with("yt:") {
        let http = streams::http_long();
        if let Ok(path) = ytmusic::download_audio(&http, &hit.id, &dir).await {
            return local::prepare_playable(path);
        }
    }

    let hit_clone = hit.clone();
    let dir_clone = dir.clone();
    let raw = tokio::task::spawn_blocking(move || ytdlp::download(&hit_clone, &dir_clone))
        .await
        .map_err(|err| err.to_string())??;
    local::prepare_playable(raw)
}

fn play_streams(daemon: &Rc<Daemon>, ids: Vec<String>, index: usize, _start: Start) {
    let epoch = daemon.stream_play_gen.get().saturating_add(1);
    daemon.stream_play_gen.set(epoch);

    if daemon.sidecar.borrow().is_some() {
        daemon.send(Command::Pause);
    }
    cut_catalogue_playback(daemon);

    let hits: Vec<StreamHit> = ids
        .iter()
        .map(|id| resolve_stream_hit(daemon, id))
        .collect();
    if hits.is_empty() {
        daemon.publish(Event::Error {
            detail: t(Key::DaemonNothingStreamable).to_owned(),
        });
        return;
    }

    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let http = streams::http_long();
        let mut hydrated = Vec::with_capacity(hits.len());
        for hit in hits {
            hydrated.push(hydrate_hit(hit).await);
        }
        if weak.stream_play_gen.get() != epoch {
            return;
        }
        remember_hits(&weak, &hydrated);

        let start_idx = index.min(hydrated.len().saturating_sub(1));
        let volume = weak.model.borrow().volume;
        let vocal = weak.local.borrow().vocal_level();

        let mut spotify_err: Option<String> = None;
        if spotify_play::all_spotify(&hydrated) {
            match SpotifyEngine::start(hydrated.clone(), start_idx, volume, vocal).await {
                Ok(engine) => {
                    if weak.stream_play_gen.get() != epoch {
                        return;
                    }
                    weak.spotify.replace(Some(engine));
                    publish_spotify(&weak);
                    return;
                }
                Err(err) => {
                    spotify_err = Some(err.to_string());
                }
            }
        }

        let first = hydrated[start_idx].clone();
        let rest: Vec<StreamHit> = hydrated.iter().skip(start_idx + 1).cloned().collect();
        weak.catalog_rest.replace(rest.clone());

        if first.id.starts_with("yt:")
            && let Ok(stream) = ytmusic::resolve_audio_url(&http, &first.id).await
        {
            if weak.stream_play_gen.get() != epoch {
                return;
            }
            if let Some(cache_dir) = vinilo_core::paths::cache_dir() {
                let target = cache_dir.join("streams").join(format!(
                    "{}.{}",
                    first.id.replace(':', "_"),
                    stream.ext
                ));
                url_play::cache_url_in_background(
                    stream.url.clone(),
                    stream.user_agent.to_owned(),
                    target,
                );
            }
            let stream_dur = stream.duration_ms;
            let play_res = {
                let mut local = weak.local.borrow_mut();
                local.set_volume(volume);
                let res = local.play_stream_hits(vec![(first.clone(), stream)], 0);
                if res.is_ok() {
                    if stream_dur > 0 {
                        local.set_current_duration_ms(stream_dur);
                    }
                    local.patch_current_meta(&first);
                }
                res
            };
            if play_res.is_ok() {
                weak.art_for.replace(None);
                publish_local(&weak);
                let preload_ids: Vec<String> = rest.iter().take(4).map(|h| h.id.clone()).collect();
                let preload_http = http.clone();
                tokio::spawn(async move {
                    ytmusic::preload_audio_urls(&preload_http, &preload_ids).await;
                });
                prefetch_stream_hits(Rc::clone(&weak), epoch);
                return;
            }
        }

        if first.id.starts_with("td:")
            && let Ok(url) = tidal::stream_url(&http, &first.id).await
        {
            if weak.stream_play_gen.get() != epoch {
                return;
            }
            let play_res = {
                let mut local = weak.local.borrow_mut();
                local.set_volume(volume);
                local.play_remote(first.clone(), url, "Vinilo")
            };
            if play_res.is_ok() {
                weak.art_for.replace(None);
                publish_local(&weak);
                prefetch_stream_hits(Rc::clone(&weak), epoch);
                return;
            }
        }

        match fetch_stream_audio(&first).await {
            Ok(path) => {
                if weak.stream_play_gen.get() != epoch {
                    return;
                }
                let play_res = {
                    let mut local = weak.local.borrow_mut();
                    local.set_volume(volume);
                    local.play_hits(vec![(path, first)], 0)
                };
                match play_res {
                    Ok(()) => {
                        weak.art_for.replace(None);
                        publish_local(&weak);
                        prefetch_stream_hits(Rc::clone(&weak), epoch);
                    }
                    Err(detail) => weak.publish(Event::Error { detail }),
                }
            }
            Err(fallback_why) => {
                let detail = match spotify_err {
                    Some(sp_why) => spotify_fallback_failed(&sp_why, &fallback_why),
                    None => fallback_why,
                };
                weak.publish(Event::Error { detail });
            }
        }
    });
}

fn pull_next_catalog(daemon: &Rc<Daemon>) {
    let next = {
        let mut rest = daemon.catalog_rest.borrow_mut();
        if rest.is_empty() {
            None
        } else {
            Some(rest.remove(0))
        }
    };
    let Some(hit) = next else {
        return;
    };
    let rest_ids: Vec<String> = std::iter::once(hit.id)
        .chain(daemon.catalog_rest.borrow().iter().map(|h| h.id.clone()))
        .collect();
    play_streams(daemon, rest_ids, 0, Start::InOrder);
}

fn prefetch_stream_hits(daemon: Rc<Daemon>, epoch: u64) {
    tokio::task::spawn_local(async move {
        let http = streams::http_long();
        loop {
            if daemon.stream_play_gen.get() != epoch {
                return;
            }
            let batch: Vec<StreamHit> = {
                let mut rest = daemon.catalog_rest.borrow_mut();
                let take = rest.len().min(2);
                rest.drain(..take).collect()
            };
            if batch.is_empty() {
                return;
            }
            for hit in batch {
                if daemon.stream_play_gen.get() != epoch {
                    return;
                }
                if hit.id.starts_with("yt:")
                    && let Ok(stream) = ytmusic::resolve_audio_url(&http, &hit.id).await
                {
                    if daemon.stream_play_gen.get() != epoch {
                        return;
                    }
                    daemon.local.borrow_mut().append_stream_hit(hit, stream);
                    continue;
                }
                if let Ok(path) = fetch_stream_audio(&hit).await {
                    if daemon.stream_play_gen.get() != epoch {
                        return;
                    }
                    daemon.local.borrow_mut().append_hit(path, hit);
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Async data handlers: Search, Open, Discover, Write, Lyrics
// ---------------------------------------------------------------------------

fn handle_search(daemon: &Rc<Daemon>, query: String, filter: CatalogFilter, offset: usize) {
    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        if weak.source.is_catalog() {
            if offset > 0 {
                weak.publish(Event::Results {
                    query,
                    entries: Vec::new(),
                    offset,
                    more: false,
                });
                return;
            }
            let http = streams::http();
            let res: Result<(Vec<StreamHit>, Vec<Entry>), String> = match weak.source {
                Provider::Spotify => {
                    match timeout(SPOTIFY_SEARCH_TIMEOUT, spotify::search(&http, &query)).await {
                        Ok(Ok(page)) => Ok(spotify::catalog_entries(page, filter)),
                        Ok(Err(err)) => Err(err.to_string()),
                        Err(_) => Err(t(Key::SpotifyTimeout).to_owned()),
                    }
                }
                Provider::YoutubeMusic => {
                    let q = query.clone();
                    match tokio::task::spawn_blocking(move || ytdlp::search(&q)).await {
                        Ok(Ok(hits)) => {
                            let entries = hits.iter().cloned().map(StreamHit::into_entry).collect();
                            Ok((hits, entries))
                        }
                        Ok(Err(err)) => Err(err),
                        Err(err) => Err(err.to_string()),
                    }
                }
                Provider::Tidal => match streams::search_tidal(&http, &query).await {
                    Ok(hits) => {
                        let entries = hits.iter().cloned().map(StreamHit::into_entry).collect();
                        Ok((hits, entries))
                    }
                    Err(err) => Err(err.to_string()),
                },
                _ => Ok((Vec::new(), Vec::new())),
            };
            match res {
                Ok((hits, entries)) => {
                    remember_hits(&weak, &hits);
                    weak.publish(Event::Results {
                        query,
                        entries,
                        offset,
                        more: false,
                    });
                }
                Err(detail) => weak.publish(Event::Error { detail }),
            }
            return;
        }

        let Some(client) = weak.client() else {
            weak.publish(Event::Error {
                detail: t(Key::DaemonNotSignedIn).to_owned(),
            });
            return;
        };
        match client
            .search(&query, filter.types(), CATALOG_LIMIT, offset)
            .await
        {
            Ok(found) => {
                let (entries, paged) = catalog_rows(filter, found, offset == 0);
                weak.publish(Event::Results {
                    query,
                    entries,
                    offset,
                    more: paged >= CATALOG_LIMIT as usize,
                });
            }
            Err(err) => weak.publish(Event::Error {
                detail: err.to_string(),
            }),
        }
    });
}

fn handle_open(daemon: &Rc<Daemon>, kind: PageKind, id: String) {
    let cached = page_cache::load(kind, &id);
    if let Some(ref hit) = cached {
        daemon.publish(Event::Page {
            kind,
            id: id.clone(),
            header: hit.header.clone(),
            entries: hit.entries.clone(),
        });
    }

    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let fetched: Result<(Entry, Vec<Entry>)> = if weak.source == Provider::Spotify {
            let http = streams::http_long();
            spotify::open(&http, kind, &id).await
        } else if weak.source == Provider::YoutubeMusic {
            let http = streams::http_long();
            ytmusic::open(&http, kind, &id).await
        } else {
            let Some(client) = weak.client() else {
                if cached.is_none() {
                    weak.publish(Event::Error {
                        detail: t(Key::DaemonNotSignedIn).to_owned(),
                    });
                }
                return;
            };
            match kind {
                PageKind::Album => client
                    .album(&id)
                    .await
                    .map(|(a, ts)| (Entry::Album(a), ts.into_iter().map(Entry::Song).collect())),
                PageKind::LibraryAlbum => client
                    .library_album(&id)
                    .await
                    .map(|(a, ts)| (Entry::Album(a), ts.into_iter().map(Entry::Song).collect())),
                PageKind::Artist => client.artist_albums(&id).await.map(|(a, als)| {
                    (
                        Entry::Artist(a),
                        als.into_iter().map(Entry::Album).collect(),
                    )
                }),
                PageKind::LibraryArtist => {
                    client.library_artist_albums(&id).await.map(|(a, als)| {
                        (
                            Entry::Artist(a),
                            als.into_iter().map(Entry::Album).collect(),
                        )
                    })
                }
                PageKind::Playlist => client.playlist(&id).await.map(|(p, ts)| {
                    (
                        Entry::Playlist(p),
                        ts.into_iter().map(Entry::Song).collect(),
                    )
                }),
                PageKind::LibraryPlaylist => client.library_playlist(&id).await.map(|(p, ts)| {
                    (
                        Entry::Playlist(p),
                        ts.into_iter().map(Entry::Song).collect(),
                    )
                }),
            }
        };

        match fetched {
            Ok((header, entries)) => {
                let songs: Vec<Track> = entries
                    .iter()
                    .filter_map(|e| match e {
                        Entry::Song(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect();
                remember_tracks_as_hits(&weak, &songs);
                page_cache::save(kind, &id, &header, &entries);
                let unchanged = cached
                    .as_ref()
                    .is_some_and(|prev| page_cache::same(prev, &header, &entries));
                if !unchanged {
                    weak.publish(Event::Page {
                        kind,
                        id,
                        header,
                        entries,
                    });
                }
            }
            Err(err) => {
                if cached.is_none() {
                    weak.publish(Event::Error {
                        detail: err.to_string(),
                    });
                }
            }
        }
    });
}

fn catalog_homemade(daemon: &Daemon) -> Discover {
    let model = daemon.model.borrow();
    let history = listen_history::load();
    discover::homemade(
        &model.library.tracks,
        &model.library.albums,
        &model.library.playlists,
        &history,
    )
}

fn fetch_discover(daemon: &Rc<Daemon>) {
    let homemade = catalog_homemade(daemon);
    if daemon.source == Provider::Local {
        daemon.publish(Event::Discover(homemade));
        return;
    }

    if matches!(daemon.source, Provider::Spotify | Provider::YoutubeMusic) {
        daemon.publish(Event::Discover(homemade.clone()));
    }

    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let mut fresh = match weak.source {
            Provider::AppleMusic => {
                let Some(client) = weak.client() else {
                    weak.publish(Event::Discover(homemade));
                    return;
                };
                client.discover().await
            }
            Provider::Spotify => {
                let http = streams::http_long();
                let snapshot_lib = {
                    let model = weak.model.borrow();
                    spotify::Library {
                        songs: model.library.tracks.clone(),
                        albums: model.library.albums.clone(),
                        artists: model.library.artists.clone(),
                        playlists: model.library.playlists.clone(),
                    }
                };
                spotify::discover(&http, &snapshot_lib)
                    .await
                    .unwrap_or_default()
            }
            Provider::YoutubeMusic => {
                let http = streams::http_long();
                ytmusic::discover(&http).await.unwrap_or_default()
            }
            Provider::Tidal | Provider::Local => Discover::default(),
        };

        fresh.fill_gaps(homemade);
        fresh.fill_gaps(discover::load());
        discover::save(&fresh);
        weak.publish(Event::Discover(fresh));
    });
}

fn insert_created_playlist(daemon: &Daemon, id: String, name: String) {
    let playlist = Playlist {
        id,
        date_added: String::new(),
        last_modified: String::new(),
        name,
        curator: String::new(),
        description: String::new(),
        artwork: None,
        library: true,
    };
    {
        let mut model = daemon.model.borrow_mut();
        model.library.playlists.insert(0, playlist);
        library_cache::save(
            &model.library.tracks,
            &model.library.albums,
            &model.library.artists,
            &model.library.playlists,
        );
    }
    daemon.publish(Event::LibraryChanged);
}

fn handle_write(
    daemon: &Rc<Daemon>,
    action: WriteAction,
    id: String,
    playlist_id: Option<String>,
    name: Option<String>,
) {
    if daemon.source.is_catalog() {
        let weak = Rc::clone(daemon);
        tokio::task::spawn_local(async move {
            let http = streams::http_long();
            match catalog_write::apply(
                &http,
                weak.source,
                action,
                &id,
                playlist_id.as_deref(),
                name.as_deref(),
            )
            .await
            {
                Ok(created_id) => {
                    if action == WriteAction::CreatePlaylist {
                        if let Some(pid) = created_id {
                            insert_created_playlist(&weak, pid, name.unwrap_or_default());
                        }
                    } else if playlist_write_needs_reread(action) {
                        request_library_refresh(&weak);
                    }
                }
                Err(err) => weak.publish(Event::Error {
                    detail: err.to_string(),
                }),
            }
        });
        return;
    }

    match action {
        WriteAction::RemoveFromLibrary => {
            daemon.send(Command::RemoveFromLibrary { id });
        }
        WriteAction::Unfavorite => {
            daemon.send(Command::Unfavorite { id });
        }
        other => {
            let Some(client) = daemon.client() else {
                daemon.publish(Event::Error {
                    detail: t(Key::DaemonNotSignedIn).to_owned(),
                });
                return;
            };
            let weak = Rc::clone(daemon);
            tokio::task::spawn_local(async move {
                let res = match other {
                    WriteAction::Favorite => {
                        client.add_to_favorites("songs", &id).await.map(|_| None)
                    }
                    WriteAction::AddToLibrary => {
                        client.add_to_library("songs", &id).await.map(|_| None)
                    }
                    WriteAction::CreatePlaylist => {
                        let title = name.clone().unwrap_or_default();
                        let seed = (!id.is_empty()).then_some(id.as_str());
                        client.create_playlist(&title, seed).await.map(Some)
                    }
                    WriteAction::AddToPlaylist => {
                        let pid = playlist_id.as_deref().unwrap_or_default();
                        client.add_to_playlist(pid, &id).await.map(|_| None)
                    }
                    WriteAction::RemoveFromPlaylist => Ok(None),
                    WriteAction::RemoveFromLibrary | WriteAction::Unfavorite => Ok(None),
                };

                match res {
                    Ok(created_id) => {
                        if other == WriteAction::CreatePlaylist {
                            if let Some(pid) = created_id
                                && !pid.is_empty()
                            {
                                insert_created_playlist(&weak, pid, name.unwrap_or_default());
                            }
                        } else {
                            request_library_refresh(&weak);
                        }
                    }
                    Err(err) => weak.publish(Event::Error {
                        detail: err.to_string(),
                    }),
                }
            });
        }
    }
}

fn handle_lyrics(daemon: &Rc<Daemon>, id: String) {
    let weak = Rc::clone(daemon);
    tokio::task::spawn_local(async move {
        let http = streams::http();
        let apple = weak.client();
        match timeout(LYRICS_TIMEOUT, lyrics::for_id(&http, apple.as_ref(), &id)).await {
            Ok(Ok(found)) => weak.publish(Event::Lyrics {
                id,
                lyrics: Some(found),
                error: None,
            }),
            Ok(Err(err)) => weak.publish(Event::Lyrics {
                id,
                lyrics: None,
                error: Some(err.to_string()),
            }),
            Err(_) => weak.publish(Event::Lyrics {
                id,
                lyrics: None,
                error: Some(t(Key::LyricsMissing).to_owned()),
            }),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use vinilo_core::player::protocol::{RepeatMode, Tokens};

    fn test_daemon() -> Rc<Daemon> {
        Daemon::new(Provider::AppleMusic, None)
    }

    #[test]
    fn a_failed_spotify_fallback_leads_with_spotify() {
        let msg = spotify_fallback_failed("spotify connect", "yt-dlp is not installed");
        assert!(msg.starts_with("Spotify could not play this track (spotify connect)"));
        assert!(msg.ends_with("yt-dlp is not installed"));
    }

    #[test]
    fn volume_reaches_musickit_only_without_a_mixer() {
        assert!(matches!(
            sidecar_volume(false, 0.4),
            Some(Command::SetVolume { volume }) if (volume - 0.4).abs() < f64::EPSILON
        ));
        assert!(matches!(
            sidecar_volume(false, 3.0),
            Some(Command::SetVolume { volume }) if (volume - 1.0).abs() < f64::EPSILON
        ));
        assert!(sidecar_volume(true, 0.4).is_none());
    }

    #[test]
    fn a_new_queue_starts_at_the_sliders_volume() {
        let q = Command::SetQueue {
            songs: vec!["1".into()],
            start_position: 0,
            start_playing: true,
            start_time_ms: 0,
        };
        let without_mixer: Vec<&str> = start_queue(false, 0.5, q.clone())
            .iter()
            .map(Command::name)
            .collect();
        let with_mixer: Vec<&str> = start_queue(true, 0.5, q)
            .iter()
            .map(Command::name)
            .collect();
        assert_eq!(without_mixer, vec!["setVolume", "setQueue"]);
        assert_eq!(with_mixer, vec!["setQueue"]);
    }

    #[test]
    fn only_connection_refused_marks_a_stale_socket() {
        assert!(is_stale_socket(&std::io::Error::from(
            ErrorKind::ConnectionRefused
        )));
        assert!(!is_stale_socket(&std::io::Error::from(
            ErrorKind::WouldBlock
        )));
        assert!(!is_stale_socket(&std::io::Error::from(
            ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn an_observer_never_keeps_the_last_window_from_quitting() {
        let d = test_daemon();
        d.clients.set(2);
        d.observers.set(1);
        assert!(answer(r#"{"req":"quit"}"#, &d, &mut None).is_none());

        d.observers.set(0);
        assert!(matches!(
            answer(r#"{"req":"quit"}"#, &d, &mut None),
            Some(Event::Error { .. })
        ));
    }

    #[test]
    fn observing_subscribes_and_is_recognised() {
        assert!(is_observe(r#"{"req":"observe"}"#));
        assert!(!is_observe(r#"{"req":"subscribe"}"#));
        let d = test_daemon();
        let mut feed = None;
        let reply = answer(r#"{"req":"observe"}"#, &d, &mut feed);
        assert!(matches!(reply, Some(Event::Snapshot(_))));
        assert!(feed.is_some());
    }

    #[test]
    fn a_legacy_musickit_volume_event_cannot_replace_stream_volume() {
        let d = test_daemon();
        d.model.borrow_mut().volume = 0.75;
        on_event(&d, PlayerEvent::Volume { volume: 0.0 });
        assert!((d.model.borrow().volume - 0.75).abs() < f64::EPSILON);
    }

    #[test]
    fn authorization_completion_makes_the_daemon_ready() {
        let d = test_daemon();
        d.model.borrow_mut().stage = Stage::SignedOut;
        on_event(&d, PlayerEvent::Authorization { authorized: true });
        assert_eq!(d.model.borrow().stage, Stage::Ready);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sign_in_tokens_retry_the_library_refresh() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let d = test_daemon();
                on_event(
                    &d,
                    PlayerEvent::Tokens(Tokens {
                        developer_token: "dev".into(),
                        music_user_token: Some("user".into()),
                        storefront: "us".into(),
                        authorized: true,
                    }),
                );
                assert_eq!(d.refreshing.get(), Some(0));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_subscriber_that_falls_behind_is_resynced_not_dropped() {
        let d = test_daemon();
        d.refreshing.set(Some(0));
        let mut feed = Some(d.events.subscribe());

        for _ in 0..(BACKLOG + 8) {
            d.publish(Event::Snapshot(d.model.borrow().snapshot()));
        }
        d.publish(Event::Error {
            detail: "answer".into(),
        });

        assert!(matches!(recv(&mut feed).await, Ok(None)));
        let batch = resync(&d, &mut feed);
        assert!(matches!(batch.first(), Some(Event::Stage(_))));
        assert!(matches!(batch.get(1), Some(Event::Queue { .. })));
        assert!(matches!(batch.get(2), Some(Event::Snapshot(_))));
        assert!(matches!(batch.get(3), Some(Event::LibraryChanged)));
        assert_eq!(
            batch
                .iter()
                .filter(|e| matches!(e, Event::Snapshot(_)))
                .count(),
            1
        );
        assert!(
            batch
                .iter()
                .any(|e| matches!(e, Event::Error { detail } if detail == "answer"))
        );
        assert!(matches!(
            batch.last(),
            Some(Event::LibraryRefreshing { refreshing: true })
        ));

        d.publish(Event::LibraryChanged);
        assert!(matches!(
            recv(&mut feed).await,
            Ok(Some(Event::LibraryChanged))
        ));
    }

    #[test]
    fn stale_refresh_cannot_finish_or_release_the_current_guard() {
        let d = test_daemon();
        d.model.borrow_mut().stage = Stage::SignedOut;
        let signed_out_gen = begin_library_refresh(&d).expect("first gen");
        d.authorization_generation.set(signed_out_gen + 1);

        let current_gen = begin_library_refresh(&d).expect("overwrites stale gen");
        assert_eq!(current_gen, signed_out_gen + 1);
        assert!(begin_library_refresh(&d).is_none());

        let mut rx = d.events.subscribe();
        assert!(!finish_library_refresh(&d, signed_out_gen));
        assert_eq!(d.refreshing.get(), Some(current_gen));
        assert!(rx.try_recv().is_err());

        assert!(finish_library_refresh(&d, current_gen));
        assert_eq!(d.refreshing.get(), None);
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::LibraryRefreshing { refreshing: false })
        ));
    }

    #[test]
    fn refresh_during_a_fetch_is_queued_instead_of_dropping() {
        let d = test_daemon();
        d.refreshing.set(Some(0));
        let mut rx = d.events.subscribe();
        let _ = answer(r#"{"req":"refresh"}"#, &d, &mut None);
        assert!(d.refresh_again.get());
        assert_eq!(d.refreshing.get(), Some(0));
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::LibraryRefreshing { refreshing: true })
        ));
    }

    #[test]
    fn a_failed_refresh_runs_the_one_that_arrived_while_it_was_busy() {
        let d = test_daemon();
        d.refreshing.set(Some(0));
        d.refresh_again.set(true);
        finish_and_maybe_chain(&d, 0, false);
        assert!(!d.refresh_again.get());
        assert_eq!(d.refreshing.get(), None);
    }

    #[test]
    fn creating_a_playlist_does_not_reread_the_library() {
        assert!(!playlist_write_needs_reread(WriteAction::CreatePlaylist));
        assert!(!playlist_write_needs_reread(WriteAction::Favorite));
        assert!(playlist_write_needs_reread(WriteAction::AddToPlaylist));
        assert!(playlist_write_needs_reread(WriteAction::RemoveFromPlaylist));
    }

    #[test]
    fn a_write_during_a_fetch_refreshes_again_even_after_success() {
        let d = test_daemon();
        d.refreshing.set(Some(0));
        request_library_refresh(&d);
        assert!(d.refresh_dirty.get());
        finish_and_maybe_chain(&d, 0, true);
        assert!(!d.refresh_dirty.get());
    }

    #[test]
    fn sign_out_clears_account_state_and_notifies_clients() {
        let d = test_daemon();
        {
            let mut m = d.model.borrow_mut();
            m.volume = 0.6;
            m.dead_ids.insert("dead-1".into());
            m.tokens = Some(Tokens {
                developer_token: "d".into(),
                music_user_token: Some("u".into()),
                storefront: "us".into(),
                authorized: true,
            });
            m.art_path = Some(PathBuf::from("/tmp/art.jpg"));
            m.player.queue.push(Item::default());
        }
        d.healed.set(true);
        d.resume_at.set(Some(1000));
        d.restart_at.replace(Some("occ:1".into()));

        let mut rx = d.events.subscribe();
        on_event(&d, PlayerEvent::Authorization { authorized: false });
        assert!(d.model.borrow().tokens.is_none());
        assert!(d.model.borrow().player.queue.is_empty());
        assert!((d.model.borrow().volume - 0.6).abs() < f64::EPSILON);
        assert!(d.model.borrow().dead_ids.contains("dead-1"));
        assert!(!d.healed.get());
        assert_eq!(d.resume_at.get(), None);
        assert!(matches!(rx.try_recv(), Ok(Event::Stage(Stage::SignedOut))));
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::Queue { items, position: 0 }) if items.is_empty()
        ));
        assert!(matches!(rx.try_recv(), Ok(Event::Snapshot(_))));
        assert!(matches!(rx.try_recv(), Ok(Event::LibraryChanged)));

        on_event(&d, PlayerEvent::SignedOut);
        assert!(matches!(rx.try_recv(), Ok(Event::Stage(Stage::SignedOut))));
        assert!(matches!(rx.try_recv(), Ok(Event::Queue { .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Snapshot(_))));
        assert!(matches!(rx.try_recv(), Ok(Event::LibraryChanged)));
    }

    #[test]
    fn sign_out_confirmation_is_a_cleanup_backstop() {
        let d = test_daemon();
        d.model.borrow_mut().stage = Stage::Ready;
        let mut rx = d.events.subscribe();
        on_event(&d, PlayerEvent::SignedOut);
        assert_eq!(d.model.borrow().stage, Stage::SignedOut);
        assert!(matches!(rx.try_recv(), Ok(Event::Stage(Stage::SignedOut))));
        assert!(matches!(rx.try_recv(), Ok(Event::Queue { .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Snapshot(_))));
        assert!(matches!(rx.try_recv(), Ok(Event::LibraryChanged)));
    }

    #[test]
    fn sign_out_removes_account_persistence() {
        if std::env::var("VINILO_TEST_SIGNOUT_CHILD").is_ok() {
            let d = test_daemon();
            on_event(&d, PlayerEvent::SignedOut);
            return;
        }
        let tmp = std::env::temp_dir().join(format!("vinilo-signout-{}", std::process::id()));
        let cache = tmp.join("cache");
        let state = tmp.join("state");
        let cfg = tmp.join("config");
        let _ = std::fs::create_dir_all(cache.join("vinilo"));
        let _ = std::fs::create_dir_all(state.join("vinilo"));
        let _ = std::fs::create_dir_all(cfg.join("vinilo"));
        let lib_file = cache.join("vinilo").join("library.json");
        let sess_file = state.join("vinilo").join("session.json");
        std::fs::write(&lib_file, "{}").unwrap();
        std::fs::write(&sess_file, "{}").unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "serve::tests::sign_out_removes_account_persistence",
                "--nocapture",
            ])
            .env("VINILO_TEST_SIGNOUT_CHILD", "1")
            .env("XDG_CACHE_HOME", &cache)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_CONFIG_HOME", &cfg)
            .env_remove("VINILO_EDITION")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!lib_file.exists());
        assert!(!sess_file.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn every_transport_verb_has_a_sidecar_command() {
        let all = [
            (Transport::Play, true),
            (Transport::Pause, true),
            (Transport::PlayPause, true),
            (Transport::Next, true),
            (Transport::Previous, true),
            (Transport::Seek { position_ms: 10 }, true),
            (Transport::SetShuffle { shuffle: true }, true),
            (
                Transport::SetRepeat {
                    mode: RepeatMode::One,
                },
                true,
            ),
            (Transport::SetVolume { volume: 0.5 }, false),
            (Transport::SetCrossfade { ms: 2000 }, false),
            (Transport::SetVocalLevel { level: 0.5 }, false),
        ];
        for (verb, expected) in all {
            assert_eq!(command_for(verb).is_some(), expected, "{verb:?}");
        }
    }

    #[test]
    fn selected_occurrence_is_restarted_only_after_it_arrives() {
        let d = test_daemon();
        let a = Item {
            occurrence_id: "run:1".into(),
            ..Item::default()
        };
        let b = Item {
            occurrence_id: "run:2".into(),
            ..Item::default()
        };
        {
            let mut m = d.model.borrow_mut();
            m.player.queue = vec![a.clone(), b.clone()];
            m.player.now_playing = Some(a);
        }
        d.restart_at.replace(Some("run:2".into()));
        assert!(restart_selected_occurrence(&d).is_none());
        assert_eq!(d.restart_at.borrow().as_deref(), Some("run:2"));

        d.model.borrow_mut().player.now_playing = Some(b);
        assert!(matches!(
            restart_selected_occurrence(&d),
            Some(Command::Seek { position_ms: 0 })
        ));
        assert!(d.restart_at.borrow().is_none());
    }

    #[test]
    fn musickit_cannot_put_the_last_apple_track_over_a_local_file() {
        let d = test_daemon();
        let local_art = PathBuf::from("/tmp/local-cover.jpg");
        d.local
            .borrow_mut()
            .hold_for_test("Local Song", "Local Artist", Some(local_art.clone()));
        publish_local(&d);

        on_event(
            &d,
            PlayerEvent::NowPlaying {
                item: Some(Item {
                    title: "Apple Track".into(),
                    ..Item::default()
                }),
                queue: Queue::default(),
            },
        );
        on_event(
            &d,
            PlayerEvent::PlaybackState {
                state: PlaybackState::Paused,
            },
        );
        assert_eq!(
            d.model
                .borrow()
                .player
                .now_playing
                .as_ref()
                .map(|i| i.title.as_str()),
            Some("Local Song")
        );
        assert_eq!(d.model.borrow().art_path, Some(local_art));
    }

    #[test]
    fn local_volume_moves_the_rodio_gain() {
        let d = test_daemon();
        d.local.borrow_mut().hold_for_test("Song", "Artist", None);
        route_local_transport(&d, Transport::SetVolume { volume: 0.25 });
        assert!((d.local.borrow().volume() - 0.25).abs() < f64::EPSILON);
        assert!((d.model.borrow().volume - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn an_open_window_keeps_the_player_longer_but_not_for_ever() {
        assert_eq!(hibernate_after(0), IDLE_TIMEOUT);
        assert!(hibernate_after(1) > hibernate_after(0));
        assert!(hibernate_after(3) <= Duration::from_secs(3600));
    }

    #[test]
    fn an_observer_is_not_a_window() {
        let d = test_daemon();
        d.clients.set(3);
        d.observers.set(1);
        assert_eq!(d.windows(), 2);
        d.observers.set(5);
        assert_eq!(d.windows(), 0);
    }

    #[test]
    fn only_a_sidecar_put_down_on_purpose_is_woken() {
        let d = test_daemon();
        d.idle.set(false);
        assert!(!d.wake_for_request());
        d.idle.set(true);
        assert!(d.wake_for_request());
    }

    #[test]
    fn play_on_a_sleeping_player_is_remembered_not_dropped() {
        let d = test_daemon();
        d.idle.set(true);
        d.model.borrow_mut().stage = Stage::Ready;
        let mut rx = d.events.subscribe();
        route_transport(&d, Transport::Play);
        assert!(d.play_on_wake.get().is_some());
        assert!(matches!(rx.try_recv(), Ok(Event::Stage(Stage::Connecting))));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn next_on_a_sleeping_player_says_it_is_connecting() {
        let d = test_daemon();
        d.idle.set(true);
        d.model.borrow_mut().stage = Stage::Ready;
        let mut rx = d.events.subscribe();
        route_transport(&d, Transport::Next);
        assert!(d.play_on_wake.get().is_none());
        assert!(matches!(rx.try_recv(), Ok(Event::Stage(Stage::Connecting))));
        assert!(matches!(rx.try_recv(), Ok(Event::Error { .. })));
    }

    #[test]
    fn a_play_request_for_a_sleeping_player_is_parked_and_run_when_it_is_back() {
        let d = test_daemon();
        d.idle.set(true);
        let reply = answer(r#"{"req":"play","ids":["123456"]}"#, &d, &mut None);
        assert!(reply.is_none());
        assert!(d.parked.borrow().is_some());

        d.idle.set(false);
        assert!(run_parked(&d));
        assert!(!run_parked(&d));
    }

    #[test]
    fn a_press_that_is_too_old_is_not_acted_on() {
        let now = Instant::now();
        assert!(is_fresh(now));
        assert!(!is_fresh(now - (PARK_TTL + Duration::from_secs(1))));
    }

    #[test]
    fn volume_on_a_sleeping_player_does_not_wake_it() {
        let d = test_daemon();
        d.idle.set(true);
        route_transport(&d, Transport::SetVolume { volume: 0.5 });
        assert!(d.asleep());
    }
}
