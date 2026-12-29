// SPDX-License-Identifier: GPL-3.0-or-later
//! MPRIS2 D-Bus session bus export (`org.mpris.MediaPlayer2.Vinilo`) with TrackList support.

mod track_list;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;

use mpris_server::{
    LocalPlayerInterface, LocalRootInterface, LocalServer, LocalTrackListInterface, LoopStatus,
    Metadata, PlaybackRate, PlaybackStatus, Property, Signal, Time, TrackId, TrackListProperty,
    TrackListSignal, Volume, zbus,
};

use crate::mpris::track_list::{Projection, TrackListChange};
use crate::player::protocol::{Item, RepeatMode};

/// Inbound control commands delivered by external MPRIS clients over D-Bus.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MprisCommand {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    Seek(u64),
    SetShuffle(bool),
    SetRepeat(RepeatMode),
    SetVolume(f64),
    GoTo { index: usize },
    Raise,
    Quit,
}

/// Root-interface windowing capabilities advertised on D-Bus.
#[derive(Debug, Clone, Copy)]
pub struct Capabilities {
    pub can_raise: bool,
    pub can_quit: bool,
}

impl Capabilities {
    /// Windowed desktop client that can raise its window and quit.
    pub fn windowed() -> Self {
        Self {
            can_raise: true,
            can_quit: true,
        }
    }

    /// Headless background daemon without a window to raise or close.
    pub fn headless() -> Self {
        Self {
            can_raise: false,
            can_quit: false,
        }
    }
}

/// Local single-threaded future spawner provided by the host runtime (`spawn_local`).
pub type Spawn = Rc<dyn Fn(Pin<Box<dyn Future<Output = ()>>>)>;

type Sink = Rc<dyn Fn(MprisCommand)>;

/// Snapshot pushed into [`Mpris::update`] by `vinilod` or a desktop host.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MprisState {
    pub track_id: Option<String>,
    pub current_item: Option<Item>,
    pub queue: Vec<Item>,
    pub queue_position: usize,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_number: u32,
    pub art_path: Option<PathBuf>,
    pub length_ms: u64,
    pub position_ms: u64,
    pub playing: bool,
    pub stopped: bool,
    pub can_next: bool,
    pub can_previous: bool,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

struct Shared {
    state: RefCell<MprisState>,
    projection: RefCell<Projection>,
    sink: Sink,
    can: Capabilities,
}

struct Backend {
    shared: Rc<Shared>,
}

enum Emission {
    PlayerProperties(Vec<Property>),
    TrackList(TrackListChange),
    Seeked(u64),
}

struct Emitter {
    server: RefCell<Option<Rc<LocalServer<Backend>>>>,
    queue: RefCell<VecDeque<Emission>>,
    draining: Cell<bool>,
    spawn: Spawn,
}

/// Handle to the MPRIS2 D-Bus service; safe no-op if session bus registration fails.
#[derive(Clone)]
pub struct Mpris {
    shared: Rc<Shared>,
    emitter: Rc<Emitter>,
    has_published: Rc<Cell<bool>>,
}

impl fmt::Debug for Mpris {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mpris")
            .field("connected", &self.emitter.server.borrow().is_some())
            .finish()
    }
}

impl Mpris {
    /// Register `org.mpris.MediaPlayer2.Vinilo` asynchronously on the local task set.
    pub fn start(spawn: Spawn, sink: Sink, can: Capabilities) -> Self {
        let shared = Rc::new(Shared {
            state: RefCell::new(MprisState::default()),
            projection: RefCell::new(Projection::default()),
            sink,
            can,
        });
        let emitter = Rc::new(Emitter {
            server: RefCell::new(None),
            queue: RefCell::new(VecDeque::new()),
            draining: Cell::new(false),
            spawn: Rc::clone(&spawn),
        });

        let boot_shared = Rc::clone(&shared);
        let boot_emitter = Rc::clone(&emitter);
        let boot_spawn = Rc::clone(&spawn);

        (spawn)(Box::pin(async move {
            let backend = Backend {
                shared: boot_shared,
            };
            match LocalServer::new_with_track_list("Vinilo", backend).await {
                Ok(server) => {
                    let server = Rc::new(server);
                    *boot_emitter.server.borrow_mut() = Some(Rc::clone(&server));
                    let runner = Rc::clone(&server);
                    (boot_spawn)(Box::pin(async move {
                        runner.run().await;
                    }));
                    boot_emitter.kick();
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to publish MPRIS service on session bus");
                }
            }
        }));

        Self {
            shared,
            emitter,
            has_published: Rc::new(Cell::new(false)),
        }
    }

    /// Reconcile player and TrackList state, queueing ordered D-Bus diffs.
    pub fn update(&self, next: MprisState) {
        let first = !self.has_published.replace(true);
        let prev = self.shared.state.replace(next.clone());

        let tl_change = self.shared.projection.borrow_mut().reconcile(
            &next.queue,
            next.queue_position,
            next.current_item.as_ref(),
            prev.art_path.as_deref(),
            next.art_path.as_deref(),
        );
        let current_tid = self.shared.projection.borrow().current();

        let props = diff_player_properties(first, &prev, &next, current_tid);
        if !props.is_empty() {
            self.emitter.push(Emission::PlayerProperties(props));
        }
        if tl_change != TrackListChange::None {
            self.emitter.push(Emission::TrackList(tl_change));
        }
    }

    /// Emit the MPRIS `Seeked` signal for `position_ms`.
    pub fn seeked(&self, position_ms: u64) {
        self.emitter.push(Emission::Seeked(position_ms));
    }
}

impl Emitter {
    fn push(self: &Rc<Self>, item: Emission) {
        self.queue.borrow_mut().push_back(item);
        self.kick();
    }

    fn kick(self: &Rc<Self>) {
        if self.draining.get() || self.server.borrow().is_none() {
            return;
        }
        self.draining.set(true);
        let this = Rc::clone(self);
        (self.spawn)(Box::pin(async move {
            loop {
                let next = this.queue.borrow_mut().pop_front();
                let Some(emission) = next else {
                    this.draining.set(false);
                    break;
                };
                let server = this.server.borrow().clone();
                let Some(server) = server else {
                    this.draining.set(false);
                    break;
                };
                emit_one(&server, emission).await;
            }
        }));
    }
}

async fn emit_one(server: &LocalServer<Backend>, emission: Emission) {
    match emission {
        Emission::PlayerProperties(props) => {
            for prop in props {
                if let Err(err) = server.properties_changed([prop]).await {
                    tracing::warn!(error = %err, "MPRIS PropertiesChanged failed");
                }
            }
        }
        Emission::TrackList(TrackListChange::None) => {}
        Emission::TrackList(TrackListChange::Replaced { tracks, current }) => {
            if let Err(err) = server
                .track_list_emit(TrackListSignal::TrackListReplaced {
                    tracks: tracks.clone(),
                    current_track: current,
                })
                .await
            {
                tracing::warn!(error = %err, "MPRIS TrackListReplaced signal failed");
            }
            if let Err(err) = server
                .track_list_properties_changed([TrackListProperty::Tracks])
                .await
            {
                tracing::warn!(error = %err, "MPRIS TrackList Tracks property change failed");
            }
        }
        Emission::TrackList(TrackListChange::MetadataChanged(items)) => {
            for (track_id, metadata) in items {
                if let Err(err) = server
                    .track_list_emit(TrackListSignal::TrackMetadataChanged { track_id, metadata })
                    .await
                {
                    tracing::warn!(error = %err, "MPRIS TrackMetadataChanged signal failed");
                }
            }
        }
        Emission::Seeked(position_ms) => {
            let sig = Signal::Seeked {
                position: Time::from_millis(position_ms as i64),
            };
            if let Err(err) = server.emit(sig).await {
                tracing::warn!(error = %err, "MPRIS Seeked signal failed");
            }
        }
    }
}

fn playback_status(state: &MprisState) -> PlaybackStatus {
    if state.stopped {
        PlaybackStatus::Stopped
    } else if state.playing {
        PlaybackStatus::Playing
    } else {
        PlaybackStatus::Paused
    }
}

fn repeat_to_loop(mode: RepeatMode) -> LoopStatus {
    match mode {
        RepeatMode::None => LoopStatus::None,
        RepeatMode::One => LoopStatus::Track,
        RepeatMode::All => LoopStatus::Playlist,
    }
}

fn loop_to_repeat(status: LoopStatus) -> RepeatMode {
    match status {
        LoopStatus::None => RepeatMode::None,
        LoopStatus::Track => RepeatMode::One,
        LoopStatus::Playlist => RepeatMode::All,
    }
}

fn build_player_metadata(state: &MprisState, current_tid: Option<TrackId>) -> Metadata {
    let mut builder = Metadata::builder().title(&state.title);
    if let Some(tid) = current_tid {
        builder = builder.trackid(tid);
    }
    if !state.artist.is_empty() {
        builder = builder.artist([state.artist.as_str()]);
    }
    if !state.album.is_empty() {
        builder = builder.album(&state.album);
    }
    if state.track_number > 0 {
        builder = builder.track_number(state.track_number as i32);
    }
    if state.length_ms > 0 {
        builder = builder.length(Time::from_millis(state.length_ms as i64));
    }
    if let Some(path) = state.art_path.as_ref() {
        builder = builder.art_url(format!("file://{}", path.display()));
    }
    builder.build()
}

fn metadata_changed(prev: &MprisState, next: &MprisState) -> bool {
    let prev_occ = prev.current_item.as_ref().map(|i| i.occurrence_id.as_str());
    let next_occ = next.current_item.as_ref().map(|i| i.occurrence_id.as_str());
    prev.track_id != next.track_id
        || prev_occ != next_occ
        || prev.title != next.title
        || prev.artist != next.artist
        || prev.album != next.album
        || prev.track_number != next.track_number
        || prev.art_path != next.art_path
        || prev.length_ms != next.length_ms
}

fn diff_player_properties(
    first: bool,
    prev: &MprisState,
    next: &MprisState,
    current_tid: Option<TrackId>,
) -> Vec<Property> {
    let mut changed = Vec::new();
    if first || metadata_changed(prev, next) {
        changed.push(Property::Metadata(build_player_metadata(next, current_tid)));
    }
    if first || playback_status(prev) != playback_status(next) {
        changed.push(Property::PlaybackStatus(playback_status(next)));
    }
    if first || prev.can_next != next.can_next {
        changed.push(Property::CanGoNext(next.can_next));
    }
    if first || prev.can_previous != next.can_previous {
        changed.push(Property::CanGoPrevious(next.can_previous));
    }
    if first || (prev.volume - next.volume).abs() > f64::EPSILON {
        changed.push(Property::Volume(next.volume));
    }
    if first || prev.shuffle != next.shuffle {
        changed.push(Property::Shuffle(next.shuffle));
    }
    if first || prev.repeat != next.repeat {
        changed.push(Property::LoopStatus(repeat_to_loop(next.repeat)));
    }
    changed
}

impl LocalRootInterface for Backend {
    async fn raise(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Raise);
        Ok(())
    }

    async fn quit(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Quit);
        Ok(())
    }

    async fn can_quit(&self) -> zbus::fdo::Result<bool> {
        Ok(self.shared.can.can_quit)
    }

    async fn fullscreen(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> zbus::Result<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> zbus::fdo::Result<bool> {
        Ok(self.shared.can.can_raise)
    }

    async fn has_track_list(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn identity(&self) -> zbus::fdo::Result<String> {
        Ok("Vinilo".to_owned())
    }

    async fn desktop_entry(&self) -> zbus::fdo::Result<String> {
        Ok(crate::APP_ID.to_owned())
    }

    async fn supported_uri_schemes(&self) -> zbus::fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn supported_mime_types(&self) -> zbus::fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

impl LocalPlayerInterface for Backend {
    async fn next(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Next);
        Ok(())
    }

    async fn previous(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Previous);
        Ok(())
    }

    async fn pause(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Pause);
        Ok(())
    }

    async fn play_pause(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::PlayPause);
        Ok(())
    }

    async fn stop(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Pause);
        Ok(())
    }

    async fn play(&self) -> zbus::fdo::Result<()> {
        (self.shared.sink)(MprisCommand::Play);
        Ok(())
    }

    async fn seek(&self, offset: Time) -> zbus::fdo::Result<()> {
        let base = i128::from(self.shared.state.borrow().position_ms);
        let delta = i128::from(offset.as_millis());
        let target = (base + delta).clamp(0, i128::from(u64::MAX)) as u64;
        (self.shared.sink)(MprisCommand::Seek(target));
        Ok(())
    }

    async fn set_position(&self, track_id: TrackId, position: Time) -> zbus::fdo::Result<()> {
        let current = self.shared.projection.borrow().current();
        if current.as_ref() == Some(&track_id) && position.as_millis() >= 0 {
            (self.shared.sink)(MprisCommand::Seek(position.as_millis() as u64));
        }
        Ok(())
    }

    async fn open_uri(&self, _uri: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn playback_status(&self) -> zbus::fdo::Result<PlaybackStatus> {
        Ok(playback_status(&self.shared.state.borrow()))
    }

    async fn loop_status(&self) -> zbus::fdo::Result<LoopStatus> {
        Ok(repeat_to_loop(self.shared.state.borrow().repeat))
    }

    async fn set_loop_status(&self, loop_status: LoopStatus) -> zbus::Result<()> {
        (self.shared.sink)(MprisCommand::SetRepeat(loop_to_repeat(loop_status)));
        Ok(())
    }

    async fn rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> zbus::Result<()> {
        Ok(())
    }

    async fn shuffle(&self) -> zbus::fdo::Result<bool> {
        Ok(self.shared.state.borrow().shuffle)
    }

    async fn set_shuffle(&self, shuffle: bool) -> zbus::Result<()> {
        (self.shared.sink)(MprisCommand::SetShuffle(shuffle));
        Ok(())
    }

    async fn metadata(&self) -> zbus::fdo::Result<Metadata> {
        let tid = self.shared.projection.borrow().current();
        Ok(build_player_metadata(&self.shared.state.borrow(), tid))
    }

    async fn volume(&self) -> zbus::fdo::Result<Volume> {
        Ok(self.shared.state.borrow().volume)
    }

    async fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        (self.shared.sink)(MprisCommand::SetVolume(volume.clamp(0.0, 1.0)));
        Ok(())
    }

    async fn position(&self) -> zbus::fdo::Result<Time> {
        Ok(Time::from_millis(
            self.shared.state.borrow().position_ms as i64,
        ))
    }

    async fn minimum_rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> zbus::fdo::Result<bool> {
        Ok(self.shared.state.borrow().can_next)
    }

    async fn can_go_previous(&self) -> zbus::fdo::Result<bool> {
        Ok(self.shared.state.borrow().can_previous)
    }

    async fn can_play(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_pause(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_seek(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_control(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }
}

impl LocalTrackListInterface for Backend {
    async fn get_tracks_metadata(
        &self,
        track_ids: Vec<TrackId>,
    ) -> zbus::fdo::Result<Vec<Metadata>> {
        let art = self.shared.state.borrow().art_path.clone();
        Ok(self
            .shared
            .projection
            .borrow()
            .metadata_for(&track_ids, art.as_deref()))
    }

    async fn add_track(
        &self,
        _uri: mpris_server::Uri,
        _after_track: TrackId,
        _set_as_current: bool,
    ) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "TrackList is read-only".into(),
        ))
    }

    async fn remove_track(&self, _track_id: TrackId) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "TrackList is read-only".into(),
        ))
    }

    async fn go_to(&self, track_id: TrackId) -> zbus::fdo::Result<()> {
        if track_id == TrackId::NO_TRACK {
            return Ok(());
        }
        if let Some(index) = self.shared.projection.borrow().queue_index_for(&track_id) {
            (self.shared.sink)(MprisCommand::GoTo { index });
        }
        Ok(())
    }

    async fn tracks(&self) -> zbus::fdo::Result<Vec<TrackId>> {
        Ok(self.shared.projection.borrow().tracks())
    }

    async fn can_edit_tracks(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_backend() -> (Backend, Rc<RefCell<Vec<MprisCommand>>>) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let sink_log = Rc::clone(&log);
        let shared = Rc::new(Shared {
            state: RefCell::new(MprisState::default()),
            projection: RefCell::new(Projection::default()),
            sink: Rc::new(move |cmd| sink_log.borrow_mut().push(cmd)),
            can: Capabilities::headless(),
        });
        (Backend { shared }, log)
    }

    #[test]
    fn playback_status_and_loop_mapping_cover_all_states() {
        let mut st = MprisState {
            stopped: true,
            playing: true,
            ..MprisState::default()
        };
        assert_eq!(playback_status(&st), PlaybackStatus::Stopped);
        st.stopped = false;
        assert_eq!(playback_status(&st), PlaybackStatus::Playing);
        st.playing = false;
        assert_eq!(playback_status(&st), PlaybackStatus::Paused);

        for mode in [RepeatMode::None, RepeatMode::One, RepeatMode::All] {
            assert_eq!(loop_to_repeat(repeat_to_loop(mode)), mode);
        }
    }

    #[test]
    fn metadata_diff_ignores_position_shuffle_and_repeat() {
        let base = MprisState {
            title: "Song".into(),
            length_ms: 100_000,
            ..MprisState::default()
        };
        let mut moved = base.clone();
        moved.position_ms = 50_000;
        moved.shuffle = true;
        moved.repeat = RepeatMode::All;
        assert!(!metadata_changed(&base, &moved));
    }

    #[tokio::test]
    async fn set_position_and_go_to_ignore_stale_track_ids() {
        let (backend, log) = test_backend();
        let a = Item {
            occurrence_id: "g:1".into(),
            title: "A".into(),
            ..Item::default()
        };
        let b = Item {
            occurrence_id: "g:2".into(),
            title: "B".into(),
            ..Item::default()
        };
        backend
            .shared
            .projection
            .borrow_mut()
            .reconcile(&[a.clone(), b], 0, Some(&a), None, None);

        let tracks = backend.tracks().await.unwrap();
        assert_eq!(tracks.len(), 2);

        let stale = TrackId::try_from("/dev/danielmiguelt/Vinilo/tracklist/999").unwrap();
        backend
            .set_position(stale.clone(), Time::from_millis(5_000))
            .await
            .unwrap();
        backend.go_to(stale).await.unwrap();
        assert!(log.borrow().is_empty());

        backend
            .set_position(tracks[0].clone(), Time::from_millis(5_000))
            .await
            .unwrap();
        backend.go_to(tracks[1].clone()).await.unwrap();
        assert_eq!(
            *log.borrow(),
            vec![MprisCommand::Seek(5_000), MprisCommand::GoTo { index: 1 }]
        );
    }
}
