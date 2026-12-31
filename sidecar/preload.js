// SPDX-License-Identifier: GPL-3.0-or-later
'use strict';

const { ipcRenderer } = require('electron');
const { createOccurrenceId, createQueueIdentityProbe } = require('./queue-identity');

const READY_TIMEOUT_MS = 60_000;
const READY_POLL_MS = 250;
const PROBE_ENABLED = process.env.VINILO_QUEUE_IDENTITY_PROBE === '1';

const PLAYBACK_STATE_NAMES = [
  'none',
  'loading',
  'playing',
  'paused',
  'stopped',
  'ended',
  'seeking',
  'unknown',
  'waiting',
  'stalled',
  'completed',
];

const occurrenceIdOf = createOccurrenceId();
const probeQueueIdentity = PROBE_ENABLED ? createQueueIdentityProbe(occurrenceIdOf) : null;

let mk = null;
let lastTokenSignature = null;

function sendEvent(payload) {
  ipcRenderer.send('vinilo:event', payload);
}

function writeDiag(...parts) {
  if (process.stderr && typeof process.stderr.write === 'function') {
    process.stderr.write(`[sidecar:preload] ${parts.join(' ')}\n`);
  }
}

function firstPresent(...accessors) {
  for (const getter of accessors) {
    try {
      const val = getter();
      if (val !== undefined && val !== null && val !== '') {
        return val;
      }
    } catch {
      // Ignore missing nested properties across MusicKit builds.
    }
  }
  return null;
}

function stateNameOf(code) {
  if (typeof code === 'number' && code >= 0 && code < PLAYBACK_STATE_NAMES.length) {
    return PLAYBACK_STATE_NAMES[code];
  }
  return 'unknown';
}

function repeatNameOf(code) {
  if (code === 1) {
    return 'one';
  }
  if (code === 2) {
    return 'all';
  }
  return 'none';
}

function encodeQueueItem(item) {
  if (!item) {
    return null;
  }
  return {
    occurrenceId: occurrenceIdOf(item),
    id: firstPresent(() => item.id, () => item.playbackId),
    catalogId: firstPresent(() => item.catalogId, () => item.container && item.container.id),
    title: firstPresent(() => item.title, () => item.attributes && item.attributes.name) || '',
    artist: firstPresent(() => item.artistName, () => item.attributes && item.attributes.artistName) || '',
    album: firstPresent(() => item.albumName, () => item.attributes && item.attributes.albumName) || '',
    durationMs: firstPresent(() => item.playbackDuration, () => item.attributes && item.attributes.durationInMillis) || 0,
    trackNumber: firstPresent(() => item.trackNumber, () => item.attributes && item.attributes.trackNumber) || 0,
    artworkTemplate: firstPresent(() => item.artwork && item.artwork.url, () => item.attributes && item.attributes.artwork && item.attributes.artwork.url),
  };
}

function snapshotQueue(reason) {
  const items = (mk && mk.queue && Array.isArray(mk.queue.items)) ? mk.queue.items : [];
  const rawPos = mk && mk.queue ? mk.queue.position : 0;
  const position = typeof rawPos === 'number' ? rawPos : 0;

  if (probeQueueIdentity) {
    const current = mk ? mk.nowPlayingItem : null;
    sendEvent({
      event: 'queue-identity-probe',
      reason,
      position,
      entries: probeQueueIdentity(items),
      current: current ? probeQueueIdentity([current])[0] : null,
    });
  }

  return {
    reason,
    position,
    items: items.map(encodeQueueItem),
  };
}

function collectTokens() {
  if (!mk) {
    return null;
  }
  const developerToken = firstPresent(
    () => mk.developerToken,
    () => mk.api && mk.api.developerToken,
    () => mk._api && mk._api.developerToken,
    () => window.MusicKit && window.MusicKit._instance && window.MusicKit._instance.developerToken
  );
  if (!developerToken) {
    return null;
  }
  return {
    developerToken,
    musicUserToken: firstPresent(() => mk.musicUserToken, () => mk.api && mk.api.userToken),
    storefront: firstPresent(() => mk.storefrontId, () => mk.api && mk.api.storefrontId, () => mk.storefrontCountryCode) || 'us',
    authorized: Boolean(firstPresent(() => mk.isAuthorized)),
  };
}

function publishTokensIfChanged() {
  const tokens = collectTokens();
  if (!tokens) {
    return;
  }
  const serialized = JSON.stringify(tokens);
  if (serialized === lastTokenSignature) {
    return;
  }
  lastTokenSignature = serialized;
  sendEvent({ event: 'tokens', ...tokens });
}

function publishModes() {
  if (!mk) {
    return;
  }
  sendEvent({
    event: 'modes',
    shuffle: mk.shuffleMode === 1,
    repeat: repeatNameOf(mk.repeatMode),
  });
}

function attachMusicKitListeners() {
  const subscribe = (eventName, handler) => {
    try {
      mk.addEventListener(eventName, handler);
    } catch {
      sendEvent({ event: 'hook-warning', detail: `no event ${eventName}` });
    }
  };

  subscribe('playbackStateDidChange', (ev) => {
    const code = ev && typeof ev.state === 'number' ? ev.state : mk.playbackState;
    sendEvent({ event: 'playbackState', state: stateNameOf(code) });
  });

  subscribe('nowPlayingItemDidChange', (ev) => {
    const item = ev && ev.item !== undefined ? ev.item : mk.nowPlayingItem;
    sendEvent({
      event: 'nowPlaying',
      item: encodeQueueItem(item),
      queue: snapshotQueue('position'),
    });
  });

  subscribe('playbackTimeDidChange', (ev) => {
    const curSec = ev && typeof ev.currentPlaybackTime === 'number' ? ev.currentPlaybackTime : mk.currentPlaybackTime || 0;
    const durSec = ev && typeof ev.currentPlaybackDuration === 'number' ? ev.currentPlaybackDuration : mk.currentPlaybackDuration || 0;
    sendEvent({
      event: 'position',
      positionMs: Math.round(curSec * 1000),
      durationMs: Math.round(durSec * 1000),
    });
  });

  subscribe('shuffleModeDidChange', () => publishModes());
  subscribe('repeatModeDidChange', () => publishModes());
  subscribe('queueItemsDidChange', () => sendEvent({ event: 'queue', ...snapshotQueue('items') }));
  subscribe('queuePositionDidChange', () => sendEvent({ event: 'queue', ...snapshotQueue('position') }));
  subscribe('authorizationStatusDidChange', () => {
    publishTokensIfChanged();
    sendEvent({ event: 'authorization', authorized: Boolean(firstPresent(() => mk.isAuthorized)) });
  });
}

function bindMusicKit(trigger) {
  if (mk) {
    return true;
  }
  let instance = null;
  try {
    instance = window.MusicKit && typeof window.MusicKit.getInstance === 'function' ? window.MusicKit.getInstance() : null;
  } catch {
    return false;
  }
  if (!instance) {
    return false;
  }
  mk = instance;

  if (typeof mk.volume === 'number' && mk.volume !== 1) {
    try {
      mk.volume = 1;
    } catch (err) {
      mk = null;
      sendEvent({ event: 'hook-failed', detail: `unable to reset MusicKit volume: ${String(err)}` });
      return false;
    }
  }

  attachMusicKitListeners();
  publishTokensIfChanged();
  sendEvent({
    event: 'hook-ready',
    trigger,
    authorized: Boolean(firstPresent(() => mk.isAuthorized)),
    version: (window.MusicKit && window.MusicKit.version) || 'unknown',
  });
  sendEvent({ event: 'queue', ...snapshotQueue('items') });
  return true;
}

function assertQueueIndex(index, label) {
  if (!mk || !mk.queue || !Array.isArray(mk.queue.items)) {
    throw new Error('queue unavailable');
  }
  if (!Number.isInteger(index) || index < 0 || index >= mk.queue.items.length) {
    throw new Error(`${label} out of range: ${index}`);
  }
}

async function enqueueSongs(methodName, songs) {
  if (!mk || typeof mk[methodName] !== 'function') {
    throw new Error(`${methodName} not supported by MusicKit`);
  }
  if (!Array.isArray(songs) || songs.length === 0) {
    throw new Error(`${methodName} requires a non-empty songs array`);
  }
  const before = mk.queue && Array.isArray(mk.queue.items) ? mk.queue.items.length : 0;
  await mk[methodName]({ songs });
  const after = mk.queue && Array.isArray(mk.queue.items) ? mk.queue.items.length : 0;
  sendEvent({ event: 'queue', ...snapshotQueue('items') });
  if (after <= before) {
    throw new Error(`${methodName} did not append items (before=${before}, after=${after})`);
  }
}

async function allowEmptyAcceptedBody(action) {
  try {
    return await action();
  } catch (err) {
    const emptyBody = err && (err.body === undefined || err.body === null || err.body === '');
    if (err instanceof SyntaxError && emptyBody) {
      return null;
    }
    throw err;
  }
}

async function runLibraryWrite(kind, id, action) {
  try {
    await allowEmptyAcceptedBody(action);
    sendEvent({ event: 'library-write', kind, id, ok: true, detail: '' });
  } catch (err) {
    const detail = String((err && err.message) || err || '');
    writeDiag('library write failed:', kind, id, detail);
    sendEvent({ event: 'library-write', kind, id, ok: false, detail });
  }
}

const commandHandlers = {
  async setQueue({ songs, startPosition = 0, startPlaying = true, startTimeMs = 0 }) {
    await mk.setQueue({
      songs,
      startWith: startPosition,
      startPosition,
      startPlaying,
      startTime: startTimeMs / 1000,
    });
  },
  async play() {
    await mk.play();
  },
  async pause() {
    await mk.pause();
  },
  async playPause() {
    if (mk.isPlaying) {
      await mk.pause();
    } else {
      await mk.play();
    }
  },
  async next() {
    await mk.skipToNextItem();
  },
  async previous() {
    await mk.skipToPreviousItem();
  },
  async changeToIndex({ index }) {
    await mk.changeToMediaAtIndex(index);
  },
  async setVolume({ volume }) {
    const numeric = Number(volume);
    if (!Number.isFinite(numeric)) {
      throw new Error(`invalid volume: ${volume}`);
    }
    if (!('volume' in mk)) {
      throw new Error('MusicKit volume property unavailable');
    }
    mk.volume = Math.max(0, Math.min(1, numeric));
  },
  async syncQueuePosition({ index }) {
    assertQueueIndex(index, 'index');
    mk.queue.position = index;
  },
  async moveInQueue({ from, to }) {
    if (!mk.queue || typeof mk.queue.splice !== 'function') {
      throw new Error('queue.splice unavailable');
    }
    assertQueueIndex(from, 'from');
    assertQueueIndex(to, 'to');
    if (from === to) {
      return;
    }
    const removed = mk.queue.splice(from, 1);
    if (!Array.isArray(removed) || removed.length !== 1) {
      throw new Error(`queue.splice(${from}, 1) did not remove one item`);
    }
    mk.queue.splice(to, 0, removed[0]);
  },
  async removeFromQueue({ index }) {
    if (!mk.queue || typeof mk.queue.remove !== 'function') {
      throw new Error('queue.remove unavailable');
    }
    assertQueueIndex(index, 'index');
    mk.queue.remove(index);
  },
  async playNext({ songs }) {
    await enqueueSongs('playNext', songs);
  },
  async playLater({ songs }) {
    await enqueueSongs('playLater', songs);
  },
  async clearQueue() {
    await mk.stop();
    if (typeof mk.clearQueue === 'function') {
      await mk.clearQueue();
    } else if (mk.queue && typeof mk.queue.splice === 'function' && Array.isArray(mk.queue.items)) {
      mk.queue.splice(0, mk.queue.items.length);
    } else {
      await mk.setQueue({ songs: [] });
    }
    sendEvent({ event: 'queue', ...snapshotQueue('items') });
    const remaining = mk.queue && Array.isArray(mk.queue.items) ? mk.queue.items.length : 0;
    if (remaining > 0) {
      throw new Error(`queue still has ${remaining} item(s) after clearQueue`);
    }
  },
  async seek({ positionMs }) {
    await mk.seekToTime(positionMs / 1000);
  },
  async setShuffle({ shuffle }) {
    mk.shuffleMode = shuffle ? 1 : 0;
    publishModes();
    sendEvent({ event: 'queue', ...snapshotQueue('items') });
  },
  async setRepeat({ mode }) {
    mk.repeatMode = mode === 'one' ? 1 : mode === 'all' ? 2 : 0;
    publishModes();
  },
  async removeFromLibrary({ id }) {
    await runLibraryWrite('remove', id, () => mk.api.delete(`/v1/me/library/songs/${encodeURIComponent(id)}`));
  },
  async unfavorite({ id }) {
    await runLibraryWrite('unfavorite', id, () => mk.api.delete(`/v1/me/favorites?ids[songs]=${encodeURIComponent(id)}`));
  },
  async authorize() {
    await mk.authorize();
  },
  async unauthorize() {
    await mk.unauthorize();
  },
  async refreshTokens() {
    publishTokensIfChanged();
  },
};

function startSelfPoll() {
  const deadline = Date.now() + READY_TIMEOUT_MS;
  const poll = () => {
    if (bindMusicKit('self-poll') || Date.now() >= deadline) {
      return;
    }
    setTimeout(poll, READY_POLL_MS);
  };
  poll();
}

window.__viniloReady = () => {
  try {
    return Boolean(window.MusicKit && window.MusicKit.getInstance());
  } catch {
    return false;
  }
};

sendEvent({
  event: 'hook-boot',
  readyState: typeof document !== 'undefined' && document.readyState ? document.readyState : 'no-document',
  href: typeof location !== 'undefined' && location.href ? location.href : 'unknown',
});

if (typeof document !== 'undefined' && document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', startSelfPoll, { once: true });
} else {
  startSelfPoll();
}

ipcRenderer.on('vinilo:wire', () => {
  if (!bindMusicKit('main-probe') && !mk) {
    sendEvent({ event: 'hook-failed', detail: 'MusicKit vanished between probe and wire' });
  }
});

ipcRenderer.on('vinilo:command', async (_event, msg) => {
  const cmd = msg && msg.cmd;
  sendEvent({ event: 'cmd-recv', cmd });
  const handler = typeof cmd === 'string' ? commandHandlers[cmd] : undefined;
  if (!handler) {
    sendEvent({ event: 'error', code: 'unknown-command', detail: cmd });
    return;
  }
  try {
    await handler(msg);
    const state = mk && typeof mk.playbackState === 'number' ? mk.playbackState : -1;
    const queueLen = mk && mk.queue && Array.isArray(mk.queue.items) ? mk.queue.items.length : -1;
    sendEvent({ event: 'cmd-done', cmd, state, queueLen });
  } catch (err) {
    const detail = (err && err.message) ? err.message : String(err || '');
    sendEvent({ event: 'error', code: 'command-failed', detail: `${cmd}: ${detail}` });
  }
});
