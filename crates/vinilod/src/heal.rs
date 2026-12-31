// SPDX-License-Identifier: GPL-3.0-or-later
//! Self-healing recovery hooks for MusicKit sidecar state divergence.

use vinilo_core::player::protocol::Command;
use vinilo_core::queue::holds;

use crate::serve::Daemon;

/// Reseat the current queue index once if `play` or `playPause` settled without starting playback.
pub fn play_did_nothing(daemon: &Daemon, cmd: &str) {
    if !matches!(cmd, "play" | "playPause") {
        return;
    }

    let (busy, playing) = {
        let state = daemon.model.borrow().player.state;
        (state.is_busy(), state.is_playing())
    };

    if busy {
        return;
    }
    if playing {
        daemon.healed.set(false);
        return;
    }
    if daemon.healed.get() {
        tracing::warn!(
            cmd,
            "play remained idle after reseat; suppressing retry loop"
        );
        return;
    }

    daemon.healed.set(true);
    reseat_current(daemon, "play produced no playback");
}

fn reseat_current(daemon: &Daemon, reason: &str) {
    let (index, len, position_ms) = {
        let player = &daemon.model.borrow().player;
        (
            player.queue_position,
            player.queue.len(),
            player.interpolated_position_ms(),
        )
    };
    if len == 0 || index >= len {
        return;
    }

    tracing::warn!(
        index,
        position_ms,
        reason,
        "reseating current MusicKit queue item"
    );
    daemon
        .resume_at
        .set((position_ms > 0).then_some(position_ms));
    daemon.send(Command::ChangeToIndex { index });
}

/// Apply any deferred resume seek once `NowPlaying` establishes the current item.
pub fn resume_position(daemon: &Daemon) {
    if let Some(position_ms) = daemon.resume_at.take() {
        daemon.send(Command::Seek { position_ms });
    }
}

/// After `setQueue` settles with a current item, correct MusicKit if it landed on the wrong track.
pub fn verify_start(daemon: &Daemon) {
    let Some(wanted) = daemon.pending_start.borrow().clone() else {
        return;
    };

    let mismatch_target = {
        let model = daemon.model.borrow();
        let player = &model.player;
        if player.queue.is_empty() {
            return;
        }
        if let Some((sent_songs, _)) = daemon.last_queue.borrow().as_ref()
            && !holds(&player.queue, sent_songs)
        {
            return;
        }
        if player.now_playing.is_none() || player.state.is_busy() {
            return;
        }

        player
            .queue
            .iter()
            .position(|item| {
                item.catalog_id.as_deref().or(item.id.as_deref()) == Some(wanted.as_str())
            })
            .filter(|&idx| idx != player.queue_position)
    };

    daemon.pending_start.replace(None);
    if let Some(index) = mismatch_target {
        tracing::info!(
            wanted = %wanted,
            index,
            "correcting MusicKit queue start index"
        );
        daemon.send(Command::ChangeToIndex { index });
    }
}
