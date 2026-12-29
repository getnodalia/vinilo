// SPDX-License-Identifier: GPL-3.0-or-later
//! XDG directory and edition/provider-scoped cache path resolution.

use std::env;
use std::path::PathBuf;

use crate::{edition, provider};

fn resolve_xdg_base(env_var: &str, home_fallback: &str) -> Option<PathBuf> {
    if let Ok(explicit) = env::var(env_var)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    env::var("HOME")
        .ok()
        .map(|home| PathBuf::from(home).join(home_fallback))
}

fn edition_subdir(env_var: &str, home_fallback: &str) -> Option<PathBuf> {
    Some(resolve_xdg_base(env_var, home_fallback)?.join(edition::dir_name()))
}

/// Edition-scoped cache directory (`$XDG_CACHE_HOME/<edition>` or `$HOME/.cache/<edition>`).
pub fn cache_dir() -> Option<PathBuf> {
    edition_subdir("XDG_CACHE_HOME", ".cache")
}

/// Provider-scoped JSON cache file under [`cache_dir`].
pub fn cache_file(base: &str) -> Option<PathBuf> {
    let active = provider::load().unwrap_or_default();
    let filename = match active.cache_stem() {
        Some(stem) => format!("{base}-{stem}.json"),
        None => format!("{base}.json"),
    };
    Some(cache_dir()?.join(filename))
}

/// Unscoped JSON cache file (`<base>.json`) used for legacy migration checks.
pub fn legacy_cache_file(base: &str) -> Option<PathBuf> {
    Some(cache_dir()?.join(format!("{base}.json")))
}

/// Directory storing cached album/track artwork thumbnails.
pub fn artwork_dir() -> Option<PathBuf> {
    Some(cache_dir()?.join("artwork"))
}

/// Edition-scoped runtime state directory (`$XDG_STATE_HOME/<edition>` or `$HOME/.local/state/<edition>`).
pub fn state_dir() -> Option<PathBuf> {
    edition_subdir("XDG_STATE_HOME", ".local/state")
}

/// Edition-scoped configuration directory (`$XDG_CONFIG_HOME/<edition>` or `$HOME/.config/<edition>`).
pub fn config_dir() -> Option<PathBuf> {
    edition_subdir("XDG_CONFIG_HOME", ".config")
}
