// SPDX-FileCopyrightText: 2026 Daniel Miguel Tejedor
// SPDX-License-Identifier: GPL-3.0-or-later

// Which requests the hidden player window does not need to make. Kept apart from
// main.js so it can be tested without Electron.

// Only what a person looking at the page would use. Scripts, XHR/fetch, media,
// websockets and everything licence-related are never listed here: they are what
// playback is made of.
const SKIPPED_TYPES = new Set(['image', 'font'])

/**
 * @param {{ enabled: boolean, shown: () => boolean }} options
 *   `shown` says whether the window is on screen, which is when it needs to look right.
 */
function createSlimPage({ enabled, shown }) {
  return (resourceType) => enabled && !shown() && SKIPPED_TYPES.has(resourceType)
}

module.exports = { createSlimPage, SKIPPED_TYPES }
