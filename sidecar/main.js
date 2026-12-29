// SPDX-License-Identifier: GPL-3.0-or-later
'use strict';

const path = require('node:path');
const readline = require('node:readline');
const { app, BrowserWindow, components, ipcMain, powerSaveBlocker, session, shell } = require('electron');
const { createSlimPage } = require('./slim-page');

const APPLE_MUSIC_URL = 'https://music.apple.com/';
const SESSION_PARTITION = 'persist:vinilo';
const EDITION_RE = /^[a-z0-9][a-z0-9-]{0,15}$/;
const READY_TIMEOUT_MS = 60_000;
const PROBE_INTERVAL_MS = 500;
const TOKEN_REFRESH_COUNT = 10;
const TOKEN_REFRESH_INTERVAL_MS = 1_000;
const WINDOW_WIDTH = 1100;
const WINDOW_HEIGHT = 760;

const debugVisible = process.argv.includes('--debug') || process.env.VINILO_SHOW_SIDECAR === '1';
const traceDispatch = process.env.VINILO_SIDECAR_TRACE === '1';
const windowMode = process.env.VINILO_SIDECAR_WINDOW || 'hidden';
const slimEnabled = process.env.VINILO_SIDECAR_FULL_PAGE !== '1' && !debugVisible;

let mainWindow = null;
let windowShown = debugVisible;
let hookReady = false;
let suspensionBlockerId = null;
let probeInterval = null;
let tokenInterval = null;
const queuedCommands = [];

const shouldSkipResource = createSlimPage({
  enabled: slimEnabled,
  shown: () => windowShown,
});

function emitEvent(payload) {
  process.stdout.write(`${JSON.stringify(payload)}\n`);
}

function logErr(...parts) {
  process.stderr.write(`[sidecar] ${parts.join(' ')}\n`);
}

function isAllowedOrigin(rawUrl) {
  try {
    const { hostname } = new URL(rawUrl);
    return hostname === 'apple.com' || hostname.endsWith('.apple.com') || hostname === 'mzstatic.com' || hostname.endsWith('.mzstatic.com');
  } catch {
    return false;
  }
}

function configureAppIdentity() {
  app.setName('Vinilo');
  const rawEdition = (process.env.VINILO_EDITION || '').trim().toLowerCase();
  if (rawEdition && rawEdition !== 'nodalia' && EDITION_RE.test(rawEdition)) {
    app.setPath('userData', path.join(app.getPath('appData'), `Vinilo-${rawEdition}`));
  }

  if (process.platform === 'linux' && typeof app.setDesktopName === 'function') {
    app.setDesktopName('dev.danielmiguelt.Vinilo.desktop');
  }
  if (process.platform === 'darwin' && app.dock) {
    app.dock.hide();
  }

  app.commandLine.appendSwitch('disable-features', 'MediaSessionService,HardwareMediaKeyHandling');
  app.commandLine.appendSwitch('disk-cache-size', '209715200');
  app.commandLine.appendSwitch('autoplay-policy', 'no-user-gesture-required');
  app.commandLine.appendSwitch('disable-gpu');
  app.commandLine.appendSwitch('disable-renderer-backgrounding');
  app.commandLine.appendSwitch('disable-background-timer-throttling');
  app.commandLine.appendSwitch('disable-backgrounding-occluded-windows');
}

function stopTimers() {
  if (probeInterval !== null) {
    clearInterval(probeInterval);
    probeInterval = null;
  }
  if (tokenInterval !== null) {
    clearInterval(tokenInterval);
    tokenInterval = null;
  }
}

function ensurePowerBlocker() {
  if (suspensionBlockerId === null) {
    suspensionBlockerId = powerSaveBlocker.start('prevent-app-suspension');
  }
}

function concealWindow() {
  windowShown = false;
  ensurePowerBlocker();
  if (!mainWindow || mainWindow.isDestroyed()) {
    return;
  }
  if (windowMode === 'hidden') {
    mainWindow.hide();
    logErr(`window concealed (mode=${windowMode}, disk-cache-size=${app.commandLine.getSwitchValue('disk-cache-size')})`);
    return;
  }
  mainWindow.setOpacity(0);
  mainWindow.setIgnoreMouseEvents(true);
  mainWindow.setSkipTaskbar(true);
  mainWindow.setSize(1, 1);
  mainWindow.showInactive();
}

function revealWindow() {
  const wasSlimHidden = slimEnabled && !windowShown;
  windowShown = true;
  if (!mainWindow || mainWindow.isDestroyed()) {
    return;
  }
  if (wasSlimHidden) {
    mainWindow.webContents.reload();
  }
  mainWindow.setOpacity(1);
  mainWindow.setIgnoreMouseEvents(false);
  mainWindow.setSkipTaskbar(false);
  mainWindow.setSize(WINDOW_WIDTH, WINDOW_HEIGHT);
  mainWindow.center();
  mainWindow.show();
  mainWindow.focus();
}

function scheduleTokenNudges() {
  if (tokenInterval !== null) {
    clearInterval(tokenInterval);
    tokenInterval = null;
  }
  let remaining = TOKEN_REFRESH_COUNT;
  tokenInterval = setInterval(() => {
    if (remaining <= 0 || !mainWindow || mainWindow.isDestroyed()) {
      clearInterval(tokenInterval);
      tokenInterval = null;
      return;
    }
    remaining -= 1;
    mainWindow.webContents.send('vinilo:command', { cmd: 'refreshTokens' });
  }, TOKEN_REFRESH_INTERVAL_MS);
}

function startMusicKitProbe() {
  stopTimers();
  const deadline = Date.now() + READY_TIMEOUT_MS;
  let wired = false;

  probeInterval = setInterval(async () => {
    if (wired || !mainWindow || mainWindow.isDestroyed()) {
      if (probeInterval !== null) {
        clearInterval(probeInterval);
        probeInterval = null;
      }
      return;
    }

    if (Date.now() > deadline) {
      clearInterval(probeInterval);
      probeInterval = null;
      emitEvent({ event: 'hook-failed', detail: 'MusicKit never appeared on music.apple.com' });
      return;
    }

    if (mainWindow.webContents.isLoadingMainFrame()) {
      return;
    }

    let ready = false;
    try {
      ready = Boolean(
        await mainWindow.webContents.executeJavaScript('window.__viniloReady ? window.__viniloReady() : false')
      );
    } catch (err) {
      logErr('probe executeJavaScript error:', String(err));
      return;
    }

    if (ready && !wired && mainWindow && !mainWindow.isDestroyed()) {
      wired = true;
      if (probeInterval !== null) {
        clearInterval(probeInterval);
        probeInterval = null;
      }
      mainWindow.webContents.send('vinilo:wire');
      scheduleTokenNudges();
    }
  }, PROBE_INTERVAL_MS);
}

function drainQueuedCommands() {
  if (!mainWindow || mainWindow.isDestroyed()) {
    return;
  }
  while (queuedCommands.length > 0) {
    const next = queuedCommands.shift();
    mainWindow.webContents.send('vinilo:command', next);
  }
}

async function performSignOut() {
  if (mainWindow && !mainWindow.isDestroyed()) {
    try {
      mainWindow.webContents.send('vinilo:command', { cmd: 'unauthorize' });
    } catch (err) {
      logErr('unauthorize notification failed:', String(err));
    }
  }

  try {
    const partSession = session.fromPartition(SESSION_PARTITION);
    await partSession.clearStorageData({
      storages: ['cookies', 'localstorage', 'sessionstorage', 'indexdb', 'websql', 'serviceworkers', 'cachestorage'],
    });
  } catch (err) {
    logErr('clearStorageData failed:', String(err));
    emitEvent({ event: 'error', code: 'sign-out-failed', detail: String(err) });
    return;
  }

  if (mainWindow && !mainWindow.isDestroyed()) {
    hookReady = false;
    try {
      await mainWindow.loadURL(APPLE_MUSIC_URL);
      startMusicKitProbe();
    } catch (err) {
      logErr('post-sign-out reload failed:', String(err));
    }
  }

  emitEvent({ event: 'signed-out' });
}

function dispatchCommand(msg) {
  if (!msg || typeof msg.cmd !== 'string') {
    emitEvent({ event: 'error', code: 'bad-command', detail: 'missing cmd' });
    return;
  }

  switch (msg.cmd) {
    case 'showLogin':
      if (mainWindow) {
        revealWindow();
      }
      return;
    case 'hide':
      if (mainWindow) {
        concealWindow();
      }
      return;
    case 'quit':
      app.exit(0);
      return;
    case 'signOut':
      performSignOut().catch((err) => logErr('signOut failed:', String(err)));
      return;
    default:
      break;
  }

  if (!hookReady) {
    queuedCommands.push(msg);
    logErr(`queued ${msg.cmd} (depth=${queuedCommands.length})`);
    emitEvent({ event: 'cmd-queued', cmd: msg.cmd, depth: queuedCommands.length });
    return;
  }

  if (mainWindow && !mainWindow.isDestroyed()) {
    if (traceDispatch) {
      logErr(
        `dispatch ${msg.cmd} visible=${mainWindow.isVisible()} crashed=${mainWindow.webContents.isCrashed()}`
      );
    }
    mainWindow.webContents.send('vinilo:command', msg);
  }
}

async function createHostWindow() {
  mainWindow = new BrowserWindow({
    width: WINDOW_WIDTH,
    height: WINDOW_HEIGHT,
    show: debugVisible,
    skipTaskbar: true,
    autoHideMenuBar: true,
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      partition: SESSION_PARTITION,
      contextIsolation: false,
      nodeIntegration: false,
      sandbox: false,
      backgroundThrottling: false,
    },
  });

  const wc = mainWindow.webContents;

  wc.on('will-navigate', (event, targetUrl) => {
    if (!isAllowedOrigin(targetUrl)) {
      event.preventDefault();
      shell.openExternal(targetUrl);
    }
  });

  wc.setWindowOpenHandler(({ url }) => {
    if (isAllowedOrigin(url)) {
      return { action: 'allow' };
    }
    shell.openExternal(url);
    return { action: 'deny' };
  });

  wc.session.webRequest.onBeforeRequest({ urls: ['https://*/*'] }, (details, callback) => {
    callback({ cancel: shouldSkipResource(details.resourceType) });
  });

  wc.session.setPermissionRequestHandler((_webContents, permission, callback) => {
    callback(permission === 'media');
  });

  wc.on('did-start-navigation', (...args) => {
    let isMainFrame = false;
    let isSameDocument = false;
    const first = args[0];
    if (first && typeof first === 'object' && 'isMainFrame' in first) {
      isMainFrame = Boolean(first.isMainFrame);
      isSameDocument = Boolean(first.isSameDocument);
    } else {
      isSameDocument = Boolean(args[2]);
      isMainFrame = Boolean(args[3]);
    }
    if (isMainFrame && !isSameDocument) {
      hookReady = false;
      logErr('main-frame navigation invalidated hook; re-arming MusicKit probe');
      startMusicKitProbe();
    }
  });

  mainWindow.on('close', (event) => {
    event.preventDefault();
    concealWindow();
    emitEvent({ event: 'window-hidden' });
  });

  await mainWindow.loadURL(APPLE_MUSIC_URL);
  if (!debugVisible) {
    concealWindow();
  }
  startMusicKitProbe();
}

process.on('uncaughtException', (err) => {
  emitEvent({ event: 'error', code: 'uncaught', detail: String((err && err.stack) || '') });
});

app.on('window-all-closed', () => {});

configureAppIdentity();

app.whenReady().then(async () => {
  try {
    await components.whenReady();
    logErr('widevine status:', JSON.stringify(components.status()));
    emitEvent({ event: 'widevine-ready' });
  } catch (err) {
    emitEvent({ event: 'error', code: 'widevine-unavailable', detail: String(err || '') });
    app.exit(1);
    return;
  }

  ipcMain.on('vinilo:event', (_event, payload) => {
    if (payload && payload.event === 'queue-identity-probe') {
      logErr('queue-identity-probe:', JSON.stringify(payload));
      return;
    }
    if (payload && payload.event === 'hook-ready') {
      hookReady = true;
      drainQueuedCommands();
    }
    emitEvent(payload);
  });

  await createHostWindow();

  const input = readline.createInterface({ input: process.stdin });
  input.on('line', (line) => {
    if (!line.trim()) {
      return;
    }
    let parsed;
    try {
      parsed = JSON.parse(line);
    } catch (err) {
      emitEvent({ event: 'error', code: 'bad-command', detail: String(err || '') });
      return;
    }
    try {
      dispatchCommand(parsed);
    } catch (err) {
      emitEvent({ event: 'error', code: 'dispatch-failed', detail: String(err || '') });
    }
  });
  input.on('close', () => {
    app.exit(0);
  });

  emitEvent({ event: 'ready', debug: debugVisible });
});
