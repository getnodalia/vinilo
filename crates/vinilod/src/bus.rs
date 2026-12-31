// SPDX-License-Identifier: GPL-3.0-or-later
//! Headless MPRIS2 bridge connecting `vinilo_core::mpris` to `vinilod`'s `Daemon`.

use std::rc::Rc;

use vinilo_core::ipc::Transport;
use vinilo_core::mpris::{Capabilities, Mpris, MprisCommand, MprisState};
use vinilo_core::player::protocol::Command;

use crate::serve::{Daemon, route_transport};
use crate::state::Model;

/// Register the headless MPRIS D-Bus endpoint on the current Tokio `LocalSet`.
pub fn start(daemon: &Rc<Daemon>) -> Mpris {
    let weak = Rc::clone(daemon);
    let spawner = Rc::new(|fut| {
        tokio::task::spawn_local(fut);
    });
    let sink = Rc::new(move |cmd| handle_command(&weak, cmd));
    Mpris::start(spawner, sink, Capabilities::headless())
}

fn handle_command(daemon: &Rc<Daemon>, cmd: MprisCommand) {
    if let MprisCommand::GoTo { index } = cmd {
        let plan = go_to(&daemon.model.borrow(), index);
        if let Some((sidecar_cmd, arm_restart, seek_now)) = plan {
            daemon.resume_at.set(None);
            daemon.restart_at.replace(arm_restart);
            daemon.send(sidecar_cmd);
            if seek_now {
                route_transport(daemon, Transport::Seek { position_ms: 0 });
            }
        }
        return;
    }

    match mpris_transport(cmd) {
        Some(transport) => route_transport(daemon, transport),
        None => tracing::debug!(?cmd, "ignoring headless MPRIS root command"),
    }
}

fn mpris_transport(cmd: MprisCommand) -> Option<Transport> {
    match cmd {
        MprisCommand::Play => Some(Transport::Play),
        MprisCommand::Pause => Some(Transport::Pause),
        MprisCommand::PlayPause => Some(Transport::PlayPause),
        MprisCommand::Next => Some(Transport::Next),
        MprisCommand::Previous => Some(Transport::Previous),
        MprisCommand::Seek(position_ms) => Some(Transport::Seek { position_ms }),
        MprisCommand::SetShuffle(shuffle) => Some(Transport::SetShuffle { shuffle }),
        MprisCommand::SetRepeat(mode) => Some(Transport::SetRepeat { mode }),
        MprisCommand::SetVolume(volume) => Some(Transport::SetVolume { volume }),
        MprisCommand::GoTo { .. } | MprisCommand::Raise | MprisCommand::Quit => None,
    }
}

fn go_to(model: &Model, index: usize) -> Option<(Command, Option<String>, bool)> {
    let target = model.player.queue.get(index)?;
    let target_occ = &target.occurrence_id;
    let is_current = !target_occ.is_empty()
        && model
            .player
            .now_playing
            .as_ref()
            .is_some_and(|now| now.occurrence_id == *target_occ);
    let arm_restart = (!is_current && !target_occ.is_empty()).then(|| target_occ.clone());
    Some((Command::ChangeToIndex { index }, arm_restart, is_current))
}

/// Build the current [`MprisState`] snapshot from the daemon's authoritative [`Model`].
pub fn state(daemon: &Daemon) -> MprisState {
    state_from_model(&daemon.model.borrow())
}

fn state_from_model(model: &Model) -> MprisState {
    let player = &model.player;
    let current = player.now_playing.as_ref();
    MprisState {
        track_id: current.and_then(|i| i.catalog_id.clone().or_else(|| i.id.clone())),
        current_item: current.cloned(),
        queue: player.queue.clone(),
        queue_position: player.queue_position,
        title: current.map_or_else(String::new, |i| i.title.clone()),
        artist: current.map_or_else(String::new, |i| i.artist.clone()),
        album: current.map_or_else(String::new, |i| i.album.clone()),
        track_number: current.map_or(0, |i| i.track_number),
        art_path: model.art_path.clone(),
        length_ms: player.duration_ms,
        position_ms: player.interpolated_position_ms(),
        playing: player.state.is_playing(),
        stopped: player.queue.is_empty(),
        can_next: player.has_next(),
        can_previous: player.has_previous(),
        volume: model.volume,
        shuffle: player.shuffle,
        repeat: player.repeat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vinilo_core::player::protocol::Item;

    fn sample_item(id: &str, occ: &str) -> Item {
        Item {
            occurrence_id: occ.into(),
            catalog_id: Some(id.into()),
            title: "Track".into(),
            ..Item::default()
        }
    }

    #[test]
    fn mpris_volume_uses_the_shared_stream_transport() {
        assert_eq!(
            mpris_transport(MprisCommand::SetVolume(0.5)),
            Some(Transport::SetVolume { volume: 0.5 })
        );
    }

    #[test]
    fn mpris_state_includes_exact_queue_occurrence_facts() {
        let mut model = Model::new();
        let a = sample_item("song-1", "run:1");
        let b = sample_item("song-1", "run:2");
        model.player.queue = vec![a, b.clone()];
        model.player.queue_position = 1;
        model.player.now_playing = Some(b);

        let st = state_from_model(&model);
        assert_eq!(st.queue.len(), 2);
        assert_eq!(st.queue_position, 1);
        assert_eq!(
            st.current_item.as_ref().map(|i| i.occurrence_id.as_str()),
            Some("run:2")
        );
    }

    #[test]
    fn mpris_go_to_maps_to_change_to_index_and_arms_the_selected_occurrence() {
        let mut model = Model::new();
        model.player.queue = vec![sample_item("s", "run:1"), sample_item("s", "run:2")];
        model.player.now_playing = None;

        let (cmd, arm, seek_now) = go_to(&model, 1).expect("valid index");
        assert!(matches!(cmd, Command::ChangeToIndex { index: 1 }));
        assert_eq!(arm.as_deref(), Some("run:2"));
        assert!(!seek_now);
    }

    #[test]
    fn mpris_go_to_restarts_the_already_current_occurrence_without_waiting_for_an_event() {
        let mut model = Model::new();
        let first = sample_item("s", "run:1");
        model.player.queue = vec![first.clone(), sample_item("s", "run:2")];
        model.player.now_playing = Some(first);

        let (cmd, arm, seek_now) = go_to(&model, 0).expect("valid index");
        assert!(matches!(cmd, Command::ChangeToIndex { index: 0 }));
        assert_eq!(arm, None);
        assert!(seek_now);
    }
}
