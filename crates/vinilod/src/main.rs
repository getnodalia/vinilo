// SPDX-License-Identifier: GPL-3.0-or-later
//! Background playback and library daemon (`vinilod`) running on a single-threaded Tokio LocalSet.

mod bus;
mod heal;
mod library;
mod local;
#[cfg(target_os = "linux")]
mod mixer;
#[cfg(not(target_os = "linux"))]
#[path = "mixer_none.rs"]
mod mixer;
mod serve;
mod spotify_play;
mod state;
mod tls;
mod url_play;
mod vocal;
mod watchdog;
mod ytdlp;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

fn build_log_filter() -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("vinilod=info,vinilo_core=info"))
}

#[cfg(target_os = "macos")]
fn open_macos_log_file() -> Option<std::fs::File> {
    let home = std::env::var("HOME").ok()?;
    let log_dir = std::path::PathBuf::from(home).join("Library/Logs/Vinilo");
    std::fs::create_dir_all(&log_dir).ok()?;
    let log_path = log_dir.join(format!("{}.log", vinilo_core::edition::dir_name()));
    std::fs::File::create(log_path).ok()
}

#[cfg(target_os = "macos")]
fn install_panic_logger() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(%info, "panic");
        previous(info);
    }));
}

fn init_logging() {
    #[cfg(target_os = "macos")]
    if let Some(file) = open_macos_log_file() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(build_log_filter())
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
        install_panic_logger();
        return;
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(build_log_filter())
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() -> anyhow::Result<()> {
    init_logging();
    tls::install_provider();

    if let Some(locale) = vinilo_core::i18n::load() {
        vinilo_core::i18n::set_current(locale);
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the runtime")?;
    let local_set = tokio::task::LocalSet::new();
    local_set.block_on(&runtime, serve::run())
}
