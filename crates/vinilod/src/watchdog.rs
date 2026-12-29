// SPDX-License-Identifier: GPL-3.0-or-later
//! Stall detector that kills and respawns a wedged Apple Music sidecar when position freezes.

use std::rc::Rc;
use std::time::{Duration, Instant};

use vinilo_core::i18n::{Key, t};
use vinilo_core::ipc::Event;

use crate::serve::Daemon;

const STALL_WINDOW: Duration = Duration::from_secs(12);

/// Tracks whether playback position has remained frozen across consecutive watchdog ticks.
#[derive(Default)]
pub struct Watch {
    seen: Option<(u64, Instant)>,
}

impl Watch {
    /// Reset stall tracking (called whenever paused, idle, or non-sidecar playback is active).
    pub fn disarm(&mut self) {
        self.seen = None;
    }

    /// Return `true` when `position_ms` has stayed unchanged for at least 12 seconds.
    pub fn stalled(&mut self, position_ms: u64) -> bool {
        if let Some((last_pos, since)) = self.seen
            && last_pos == position_ms
        {
            return since.elapsed() >= STALL_WINDOW;
        }
        self.seen = Some((position_ms, Instant::now()));
        false
    }
}

/// Inspect active sidecar playback and force-kill a wedged process group on stall.
pub fn check(daemon: &Rc<Daemon>, watch: &mut Watch) {
    if daemon.sidecar.borrow().is_none() || daemon.local.borrow().is_active() {
        watch.disarm();
        return;
    }

    let (playing, pos_ms) = {
        let model = daemon.model.borrow();
        (model.player.state.is_playing(), model.player.position_ms)
    };
    if !playing {
        watch.disarm();
        return;
    }

    if !watch.stalled(pos_ms) {
        return;
    }

    watch.disarm();
    tracing::error!(
        position_ms = pos_ms,
        stall_after_secs = STALL_WINDOW.as_secs(),
        "sidecar playback position stalled; killing sidecar process group"
    );
    daemon.publish(Event::Error {
        detail: t(Key::DaemonPlaybackRestarted).to_owned(),
    });
    if let Some(handle) = daemon.sidecar.borrow_mut().take() {
        handle.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moving_position_never_stalls() {
        let mut watch = Watch::default();
        for pos in (0..=60_000).step_by(500) {
            assert!(!watch.stalled(pos));
        }
    }

    #[test]
    fn a_frozen_position_stalls_only_after_the_window() {
        let mut watch = Watch::default();
        assert!(!watch.stalled(30_000));
        assert!(!watch.stalled(30_000));
        watch.seen = Some((30_000, Instant::now() - STALL_WINDOW));
        assert!(watch.stalled(30_000));
    }

    #[test]
    fn a_pause_does_not_accumulate_towards_a_stall() {
        let mut watch = Watch {
            seen: Some((30_000, Instant::now() - STALL_WINDOW)),
        };
        watch.disarm();
        assert!(!watch.stalled(30_000));
    }

    #[test]
    fn a_track_that_restarts_at_the_same_position_rearms() {
        let mut watch = Watch::default();
        assert!(!watch.stalled(1_000));
        watch.disarm();
        assert!(!watch.stalled(1_000));
        assert!(!watch.stalled(1_000));
    }
}
