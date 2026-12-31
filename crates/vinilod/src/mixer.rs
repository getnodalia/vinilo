// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PulseAudio/PipeWire stream volume controller targeting Vinilo's sink inputs.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::{Operation, State as OpState};
use libpulse_binding::proplist::properties;
use libpulse_binding::volume::{ChannelVolumes, Volume};

const TARGET_STREAM_NAME: &str = "Vinilo";
const UNKNOWN_LEVEL: u32 = u32::MAX;
const SCALE: f64 = 10_000.0;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

enum Request {
    Set(f64),
}

/// Asynchronous PulseAudio/PipeWire sink-input volume handle.
pub struct Mixer {
    tx: mpsc::Sender<Request>,
    observed: Arc<AtomicU32>,
}

impl Mixer {
    /// Start the dedicated PulseAudio mainloop thread; returns `None` if PulseAudio is unavailable.
    pub fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let observed = Arc::new(AtomicU32::new(UNKNOWN_LEVEL));
        let worker_observed = Arc::clone(&observed);

        thread::Builder::new()
            .name("vinilod-mixer".to_owned())
            .spawn(move || run_worker(rx, ready_tx, worker_observed))
            .ok()?;

        match ready_rx.recv_timeout(CONNECT_TIMEOUT) {
            Ok(true) => Some(Self { tx, observed }),
            _ => None,
        }
    }

    /// Update Vinilo's stream volume (clamped to `0.0..=1.0`) and mirror it immediately in `observed`.
    pub fn set(&self, volume: f64) {
        let clamped = volume.clamp(0.0, 1.0);
        self.observed
            .store((clamped * SCALE) as u32, Ordering::Relaxed);
        let _ = self.tx.send(Request::Set(clamped));
    }

    /// Latest observed external stream volume (`0.0..=1.0`), or `None` when no stream is active.
    pub fn current(&self) -> Option<f64> {
        let raw = self.observed.load(Ordering::Relaxed);
        (raw != UNKNOWN_LEVEL).then(|| f64::from(raw) / SCALE)
    }
}

fn is_ours(application_name: Option<&str>) -> bool {
    application_name == Some(TARGET_STREAM_NAME)
}

fn connect_pulse() -> Option<(Mainloop, Context)> {
    let mut mainloop = Mainloop::new()?;
    let mut context = Context::new(&mainloop, "vinilod")?;
    context.connect(None, FlagSet::NOFLAGS, None).ok()?;

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        match mainloop.iterate(true) {
            IterateResult::Success(_) => {}
            IterateResult::Quit(_) | IterateResult::Err(_) => return None,
        }
        match context.get_state() {
            State::Ready => return Some((mainloop, context)),
            State::Failed | State::Terminated => return None,
            _ => {}
        }
    }
}

fn wait_operation<T: ?Sized>(mainloop: &mut Mainloop, op: Operation<T>) {
    while op.get_state() == OpState::Running {
        match mainloop.iterate(true) {
            IterateResult::Success(_) => {}
            IterateResult::Quit(_) | IterateResult::Err(_) => break,
        }
    }
}

fn find_vinilo_streams(mainloop: &mut Mainloop, context: &Context) -> Vec<(u32, u8, f64)> {
    let found = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&found);
    let op = context.introspect().get_sink_input_info_list(move |res| {
        if let ListResult::Item(info) = res {
            let app_name = info.proplist.get_str(properties::APPLICATION_NAME);
            if is_ours(app_name.as_deref()) {
                let channels = info.channel_map.len();
                let level = f64::from(info.volume.max().0) / f64::from(Volume::NORMAL.0);
                sink.borrow_mut().push((info.index, channels, level));
            }
        }
    });
    wait_operation(mainloop, op);
    found.take()
}

fn apply_volume(mainloop: &mut Mainloop, context: &Context, level: f64) {
    let streams = find_vinilo_streams(mainloop, context);
    for (index, channels, _) in streams {
        let mut vols = ChannelVolumes::default();
        let linear = Volume((level.clamp(0.0, 1.0) * f64::from(Volume::NORMAL.0)) as u32);
        vols.set(channels, linear);
        let op = context
            .introspect()
            .set_sink_input_volume(index, &vols, None);
        wait_operation(mainloop, op);
    }
}

fn poll_volume(mainloop: &mut Mainloop, context: &Context, observed: &AtomicU32) {
    let streams = find_vinilo_streams(mainloop, context);
    if let Some((_, _, level)) = streams.first() {
        observed.store((level.clamp(0.0, 1.0) * SCALE) as u32, Ordering::Relaxed);
    } else {
        observed.store(UNKNOWN_LEVEL, Ordering::Relaxed);
    }
}

fn run_worker(
    rx: mpsc::Receiver<Request>,
    ready_tx: mpsc::SyncSender<bool>,
    observed: Arc<AtomicU32>,
) {
    let Some((mut mainloop, context)) = connect_pulse() else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    loop {
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(Request::Set(volume)) => apply_volume(&mut mainloop, &context, volume),
            Err(mpsc::RecvTimeoutError::Timeout) => poll_volume(&mut mainloop, &context, &observed),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_stream_is_touched() {
        assert!(is_ours(Some("Vinilo")));
        assert!(!is_ours(Some("Vinilo Helper")));
        assert!(!is_ours(Some("vinilo")));
        assert!(!is_ours(Some("Firefox")));
        assert!(!is_ours(None));
    }
}
