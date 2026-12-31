#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify that Flatpak's cargo-sources.json covers every package and git pin in Cargo.lock."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

NAME_LINE = re.compile(r'^name = "(.+)"$', re.MULTILINE)
VERSION_LINE = re.compile(r'^version = "(.+)"$', re.MULTILINE)
SOURCE_LINE = re.compile(r'^source = ', re.MULTILINE)
GIT_SOURCE_LINE = re.compile(r'^source = "git\+', re.MULTILINE)
GIT_REV_LINE = re.compile(r'^source = "git\+([^?#"]+)\?rev=([0-9a-f]+)', re.MULTILINE)


def parse_lock_packages(lock_text: str) -> tuple[list[tuple[str, str, bool]], list[tuple[str, str]]]:
    """Return external (name, version, is_git) packages and unique sorted (url, rev) git pins."""
    external: list[tuple[str, str, bool]] = []
    for section in lock_text.split("[[package]]")[1:]:
        if not SOURCE_LINE.search(section):
            continue
        name_match = NAME_LINE.search(section)
        version_match = VERSION_LINE.search(section)
        if not name_match or not version_match:
            continue
        is_git = bool(GIT_SOURCE_LINE.search(section))
        external.append((name_match.group(1), version_match.group(1), is_git))

    git_pins = sorted(set(GIT_REV_LINE.findall(lock_text)))
    return external, git_pins


def locate_cargo_config(entries: list[object]) -> dict[str, object]:
    """Return the generated cargo config source entry from cargo-sources.json."""
    for entry in entries:
        if (
            isinstance(entry, dict)
            and entry.get("dest") == "cargo"
            and entry.get("dest-filename") in ("config", "config.toml")
        ):
            return entry
    raise StopIteration("cargo config entry not found in cargo-sources.json")


def find_gaps(
    packages: list[tuple[str, str, bool]],
    git_pins: list[tuple[str, str]],
    entries: list[object],
) -> tuple[list[str], list[tuple[str, str]], dict[str, object]]:
    dests = {
        entry["dest"]
        for entry in entries
        if isinstance(entry, dict) and isinstance(entry.get("dest"), str)
    }

    missing_crates: list[str] = []
    for name, version, is_git in packages:
        expected = f"cargo/vendor/{name}" if is_git else f"cargo/vendor/{name}-{version}"
        if expected not in dests:
            missing_crates.append(f"{name} {version}")

    config_entry = locate_cargo_config(entries)
    config_text = str(config_entry.get("contents", ""))
    missing_revs = [(url, rev) for url, rev in git_pins if f'rev = "{rev}"' not in config_text]
    return missing_crates, missing_revs, config_entry


def append_git_replacements(
    config_entry: dict[str, object],
    missing_revs: list[tuple[str, str]],
) -> None:
    """Append TOML replacement sections for each unreplaced (url, rev) pin."""
    body = str(config_entry.get("contents", "")).rstrip("\n")
    blocks: list[str] = []
    for url, rev in missing_revs:
        repo_name = url.rstrip("/").rsplit("/", 1)[-1].removesuffix(".git")
        section_name = f"{repo_name}-{rev[:7]}"
        blocks.append(
            f'\n[source."{section_name}"]\n'
            f'git = "{url}"\n'
            f'rev = "{rev}"\n'
            f'replace-with = "vendored-sources"\n'
        )
    config_entry["contents"] = body + "\n" + "".join(blocks)


def main(argv: list[str]) -> int:
    repo_root = Path(__file__).resolve().parents[2]
    lock_path = repo_root / "Cargo.lock"
    sources_path = repo_root / "packaging" / "flatpak" / "cargo-sources.json"

    lock_text = lock_path.read_text(encoding="utf-8")
    sources = json.loads(sources_path.read_text(encoding="utf-8"))

    packages, git_pins = parse_lock_packages(lock_text)
    missing_crates, missing_revs, config_entry = find_gaps(packages, git_pins, sources)

    if missing_revs and "--fix" in argv:
        append_git_replacements(config_entry, missing_revs)
        sources_path.write_text(json.dumps(sources, indent=4), encoding="utf-8")
        missing_revs = []

    if missing_revs:
        print(
            f"packaging/flatpak/cargo-sources.json does not replace "
            f"{len(missing_revs)} git revision(s):"
        )
        for url, rev in missing_revs:
            print(f"  {url} {rev}")
        print()
        print("Add them:  packaging/flatpak/check-sources.py --fix")

    if missing_crates:
        print(
            f"packaging/flatpak/cargo-sources.json is stale — "
            f"{len(missing_crates)} crate(s) missing:"
        )
        for item in missing_crates:
            print(f"  {item}")
        print()
        print("Regenerate it:  packaging/flatpak/generate-sources.sh")

    return 1 if (missing_crates or missing_revs) else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
