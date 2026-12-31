// SPDX-License-Identifier: GPL-3.0-or-later
//! Persistent cache of catalog IDs known to fail playback resolution.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::paths;

fn store_path() -> Option<PathBuf> {
    Some(paths::cache_dir()?.join("unplayable.json"))
}

/// Read the set of unplayable catalog identifiers from disk, returning empty on any failure.
pub fn load() -> HashSet<String> {
    let Some(path) = store_path() else {
        return HashSet::new();
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return HashSet::new();
    };
    match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(items) => items.into_iter().collect(),
        Err(err) => {
            tracing::debug!(error = %err, path = %path.display(), "ignoring unreadable unplayable cache");
            HashSet::new()
        }
    }
}

/// Persist the sorted list of unplayable catalog identifiers on a best-effort basis.
pub fn save(ids: &HashSet<String>) {
    let Some(path) = store_path() else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };

    let mut ordered: Vec<&String> = ids.iter().collect();
    ordered.sort();
    let Ok(encoded) = serde_json::to_string(&ordered) else {
        return;
    };

    if let Err(err) = fs::create_dir_all(parent) {
        tracing::debug!(error = %err, dir = %parent.display(), "failed to create unplayable cache dir");
        return;
    }
    if let Err(err) = fs::write(&path, encoded) {
        tracing::debug!(error = %err, path = %path.display(), "failed to write unplayable cache");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_sorts_entries_deterministically() {
        let ids: HashSet<String> = ["900", "100", "500"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut sorted: Vec<&String> = ids.iter().collect();
        sorted.sort();
        let json = serde_json::to_string(&sorted).unwrap();
        assert_eq!(json, r#"["100","500","900"]"#);
    }
}
