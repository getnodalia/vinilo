// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared domain, protocol, persistence, and provider logic for Vinilo.

pub mod artwork;
pub mod catalog;
pub mod catalog_write;
pub mod discover;
pub mod edition;
pub mod entry;
pub mod i18n;
pub mod ipc;
pub mod lastfm;
pub mod library_cache;
pub mod listen_history;
pub mod listen_stats;
pub mod local_files;
pub mod lyrics;
pub mod mpris;
pub mod music;
pub mod page_cache;
pub mod paths;
pub mod player;
pub mod protocol_digest;
pub mod provider;
pub mod queue;
pub mod session;
pub mod setup;
pub mod sort;
pub mod spotify;
pub mod streams;
pub mod tidal;
pub mod unplayable;
pub mod version;
pub mod ytmusic;

/// Reverse-DNS desktop application identifier shared by UI and D-Bus services.
pub const APP_ID: &str = "dev.danielmiguelt.Vinilo";
