// swift-tools-version: 6.0
// SPDX-FileCopyrightText: 2026 Daniel Miguel Tejedor
// SPDX-License-Identifier: GPL-3.0-or-later

import PackageDescription

// The Swift half of Vinilo Nodalia on macOS: a bridge to Now Playing and the media keys, which
// GTK cannot reach. There is no Swift interface.
//
//   ViniloKit     what any client needs and nothing that draws: the wire format, the socket,
//                 starting the daemon. Foundation only.
//   ViniloShared  the state: a mirror of what the daemon last said. No AppKit, no views.
//   ViniloSystem  macOS's Now Playing, media keys and notifications.
//   ViniloNowPlaying  the bridge itself: no window, a mirror of Vinilo's player.
let package = Package(
    name: "Vinilo",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "ViniloKit", targets: ["ViniloKit"]),
        .library(name: "ViniloShared", targets: ["ViniloShared"]),
        .executable(name: "ViniloNowPlaying", targets: ["ViniloNowPlaying"]),
    ],
    targets: [
        .target(name: "ViniloKit"),
        .target(name: "ViniloShared", dependencies: ["ViniloKit"]),
        .target(name: "ViniloSystem", dependencies: ["ViniloShared", "ViniloKit"]),
        .executableTarget(
            name: "ViniloNowPlaying", dependencies: ["ViniloShared", "ViniloKit", "ViniloSystem"]),
        .testTarget(
            name: "ViniloKitTests",
            dependencies: ["ViniloKit"],
            resources: [.copy("Fixtures")]
        ),
        .testTarget(name: "ViniloSharedTests", dependencies: ["ViniloShared", "ViniloKit"]),
    ]
)
