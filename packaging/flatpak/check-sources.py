#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Miguel Rincon
# SPDX-License-Identifier: GPL-3.0-or-later
"""Is every locked crate vendored for the offline Flatpak build?

`flatpak-builder` forbids network access, so a crate missing from
`cargo-sources.json` is not a slow build — it is `no matching package named X`
and a failed release. Adding a dependency and forgetting to regenerate is the
only way that happens, and it is easy to do.

**This runs in `make check` because the Flatpak job does not run on pull
requests.** It only builds on pushes to `main`, so without this the first sign
of a stale source list is a red X on an already-merged commit — which is
exactly how it was found. Parsing two files catches it in seconds instead.

It also checks that the build's cargo config replaces every git revision the
lockfile names. The generator writes one entry per repository URL, so two pins
of the same repository (`nodalia-gtk` and `nodalia-update` in nodalia-design)
lose one and the offline build cannot check it out, which is how 0.4.0 failed.
`--fix` adds the missing entries; `generate-sources.sh` runs it.

No network and no dependencies: it compares names, not hashes. A wrong hash is
a different failure and one the real build will catch.
"""

import json
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[2]
lock = (root / "Cargo.lock").read_text()
sources = root / "packaging" / "flatpak" / "cargo-sources.json"
blob = sources.read_text()
generated = json.loads(blob)
destinations = {
    entry.get("dest")
    for entry in generated
    if isinstance(entry, dict) and entry.get("dest")
}

missing = []
for block in lock.split("[[package]]")[1:]:
    name = re.search(r'^name = "(.+)"$', block, re.M)
    version = re.search(r'^version = "(.+)"$', block, re.M)
    # No `source` means a path dependency — one of our own crates, built from
    # the tree rather than fetched, so it is never in the vendor list.
    if not (name and version and re.search(r"^source = ", block, re.M)):
        continue
    name, version = name.group(1), version.group(1)
    if re.search(r"^source = .git[+]", block, re.M):
        present = f"cargo/vendor/{name}" in destinations
    else:
        present = f"cargo/vendor/{name}-{version}" in destinations

    if not present:
        missing.append(f"{name} {version}")

config = next(
    entry
    for entry in generated
    if entry.get("dest") == "cargo" and entry.get("dest-filename") in ("config", "config.toml")
)
pins = sorted(set(re.findall(r'^source = "git[+]([^?#"]+)[?]rev=([0-9a-f]+)', lock, re.M)))
unreplaced = [(url, rev) for url, rev in pins if f'rev = "{rev}"' not in config["contents"]]

if unreplaced and "--fix" in sys.argv[1:]:
    for url, rev in unreplaced:
        config["contents"] += (
            f'\n[source."{url.rsplit("/", 1)[1]}-{rev[:7]}"]\n'
            f'git = "{url}"\n'
            'replace-with = "vendored-sources"\n'
            f'rev = "{rev}"\n'
        )
    sources.write_text(json.dumps(generated, indent=4))
    unreplaced = []

if unreplaced:
    print(f"{sources.relative_to(root)} does not replace {len(unreplaced)} git revision(s):")
    for url, rev in unreplaced:
        print(f"  {url} {rev}")
    print("\nAdd them:  packaging/flatpak/check-sources.py --fix")

if missing:
    print(f"{sources.relative_to(root)} is stale — {len(missing)} crate(s) missing:")
    for one in missing:
        print(f"  {one}")
    print("\nRegenerate it:  packaging/flatpak/generate-sources.sh")

if missing or unreplaced:
    sys.exit(1)
