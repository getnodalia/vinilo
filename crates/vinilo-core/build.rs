// SPDX-License-Identifier: GPL-3.0-or-later
//! Export the workspace root path to the compiler for dev-tree sidecar discovery.

use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = PathBuf::from(manifest)
            .parent()
            .and_then(|p| p.parent())
            .map(PathBuf::from);
        if let Some(dir) = root {
            println!("cargo::rustc-env=VINILO_WORKSPACE_ROOT={}", dir.display());
        }
    }
}
