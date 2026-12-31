# Vinilo on macOS

Vinilo for macOS is **Vinilo Nodalia**: the GTK 4 interface in the Nodalia Design Language
(`crates/vinilo`), the same as on Linux, on top of the shared engine `vinilod`.

Until 0.3.0 there was a second edition, Vinilo Native, written in SwiftUI. It was removed: one
interface on every platform is less to build and to keep working. Its settings lived in
`vinilo-native` folders and are safe to delete.

| | Vinilo Nodalia |
| --- | --- |
| Interface | GTK 4 in the Nodalia Design Language (`crates/vinilo`) |
| Window controls | the system's (the Nodalia ones are Linux-only) |
| Bundle | `Vinilo Nodalia.app`, `dev.danielmiguelt.Vinilo` |
| DMG | `Vinilo-<version>-nodalia-macos-arm64.dmg` |
| Built by | `packaging/macos/bundle.sh` |

## The Swift part

GTK cannot reach macOS's Now Playing or the media keys, so `platforms/apple` holds a small
Swift program, `ViniloNowPlaying`, that the app starts beside itself. It has no window: it
mirrors the player into Control Center and the media keys, and sends the keys back.

- **`ViniloKit`**: what any client needs and nothing that draws. The wire format, the socket and
  starting the daemon. Foundation only.
- **`ViniloShared`**: `PlayerStore`, a mirror of what the daemon last said, never a second
  source of truth.
- **`ViniloSystem`**: Now Playing, media keys and notifications.

The queue stays with the player. The bridge sends a request and waits for the echo, so the system
never shows a state the player is not in; that is also what keeps transitions gapless.

## Editions in the engine

`VINILO_EDITION` names the daemon's socket, its settings, its caches and the sidecar's browser
profile, so two front ends running at once never open each other's files. Leaving it unset gives
the Nodalia names, which is what keeps existing installs where they were. No second edition ships
today; the setting stays for the next one.

## What is verified, and what is not

Checked by CI on a release tag: clippy and the Rust tests, the Swift tests (`swift test`), that the
bundle builds, and that nothing the binaries link to lies outside it.

Not verified, because it needs a Mac and a castLabs account:

- **Apple Music playing full songs.** Apple's licence server answers an unsigned Widevine player
  with 90-second previews. Release builds VMP-sign the Electron through castLabs EVS
  (`packaging/macos/vmp_sign.sh`, before the code signature). It needs the repository secrets
  `EVS_ACCOUNT_NAME` and `EVS_PASSWD`. Without them the build warns and stays unsigned, and Vinilo
  does not offer Apple Music on macOS rather than offer a player that cannot finish a song.
- **Frame rate and memory** of the interface. No figure is claimed until it has been measured
  on a Mac.

## Signing

The DMG is signed ad-hoc: enough to run, not enough to avoid Gatekeeper's first-open prompt
(right-click, **Open**). Developer ID signing and notarization will be added when the
certificates exist as repository secrets; until then nothing here claims them.

## Running the Swift tests

```bash
swift test --package-path platforms/apple
```

The tests cover the wire format against recorded daemon lines, the strings in both languages,
and the store's behaviour against a recording stand-in for the daemon.
