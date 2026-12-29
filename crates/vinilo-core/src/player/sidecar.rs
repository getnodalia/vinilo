// SPDX-License-Identifier: GPL-3.0-or-later
//! Sidecar locator, Widevine VMP signature check, process spawning, and rate-limited command handle.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::mpsc;

use crate::player::protocol::{Command, Event};

const MAX_PER_SECOND: u32 = 250;
const RATE_WINDOW: Duration = Duration::from_secs(1);

/// Inbound messages emitted by the sidecar supervision tasks.
#[derive(Debug)]
pub enum Incoming {
    Event(Event),
    Unparsed(String),
    Died(String),
}

#[derive(Debug)]
struct WindowCounter {
    started: Instant,
    sent: u32,
    warned: bool,
}

/// Rate-limited command sender and process-group killer for a spawned sidecar.
#[derive(Debug, Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Command>,
    pgid: Option<u32>,
    limiter: Arc<Mutex<HashMap<&'static str, WindowCounter>>>,
}

impl Handle {
    /// Terminate the entire Electron process group with `SIGKILL`.
    pub fn kill(&self) {
        if let Some(pgid) = self.pgid {
            tracing::warn!(pgid, "killing sidecar process group");
            // SAFETY: libc::kill on a negative process group id belonging to the child we spawned
            // with process_group(0).
            unsafe {
                libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
            }
        }
    }

    /// Queue `cmd` for the sidecar unless its command name exceeded 250 sends in the current second.
    pub fn send(&self, cmd: Command) {
        let name = cmd.name();
        let allowed = match self.limiter.lock() {
            Ok(mut table) => {
                let now = Instant::now();
                let entry = table.entry(name).or_insert(WindowCounter {
                    started: now,
                    sent: 0,
                    warned: false,
                });
                if now.duration_since(entry.started) >= RATE_WINDOW {
                    entry.started = now;
                    entry.sent = 0;
                    entry.warned = false;
                }
                entry.sent += 1;
                if entry.sent <= MAX_PER_SECOND {
                    true
                } else {
                    if !entry.warned {
                        entry.warned = true;
                        tracing::error!(
                            cmd = name,
                            limit = MAX_PER_SECOND,
                            "rate limit exceeded for sidecar command; dropping excess messages"
                        );
                    }
                    false
                }
            }
            Err(_) => true,
        };

        if allowed && let Err(err) = self.tx.send(cmd) {
            tracing::debug!(cmd = name, error = %err, "failed to enqueue sidecar command");
        }
    }
}

/// On macOS, verify that castLabs Electron's framework carries a Widevine VMP `.sig` file.
pub fn vmp_signed(sidecar: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let framework = sidecar
            .join("node_modules")
            .join("electron")
            .join("dist")
            .join("Electron.app")
            .join("Contents")
            .join("Frameworks")
            .join("Electron Framework.framework");
        framework
            .join("Resources")
            .join("Electron Framework.sig")
            .is_file()
            || framework
                .join("Versions")
                .join("A")
                .join("Resources")
                .join("Electron Framework.sig")
                .is_file()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = sidecar;
        true
    }
}

fn xdg_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home_data) = env::var("XDG_DATA_HOME")
        && !home_data.is_empty()
    {
        dirs.push(PathBuf::from(home_data));
    } else if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        dirs.push(PathBuf::from(home).join(".local/share"));
    }

    let raw_dirs = env::var("XDG_DATA_DIRS").unwrap_or_default();
    let list = if raw_dirs.is_empty() {
        "/usr/local/share:/usr/share"
    } else {
        raw_dirs.as_str()
    };
    for part in list.split(':') {
        if !part.is_empty() {
            dirs.push(PathBuf::from(part));
        }
    }
    dirs
}

fn workspace_sidecar_dir() -> Option<PathBuf> {
    option_env!("VINILO_WORKSPACE_ROOT").map(|root| PathBuf::from(root).join("sidecar"))
}

/// Locate the directory containing `main.js` across env overrides, app bundles, XDG dirs, and dev trees.
pub fn locate() -> Result<PathBuf> {
    let mut tried: Vec<PathBuf> = Vec::new();

    if let Ok(explicit) = env::var("VINILO_SIDECAR")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(explicit);
        if path.join("main.js").is_file() {
            return Ok(path);
        }
        tried.push(path);
    }

    if let Ok(appdir) = env::var("APPDIR")
        && !appdir.is_empty()
    {
        let path = PathBuf::from(appdir).join("usr/share/vinilo/sidecar");
        if path.join("main.js").is_file() {
            return Ok(path);
        }
        tried.push(path);
    }

    #[cfg(target_os = "macos")]
    if let Ok(exe) = env::current_exe()
        && let Some(bundle_sidecar) = exe
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("Resources/sidecar"))
    {
        if bundle_sidecar.join("main.js").is_file() {
            return Ok(bundle_sidecar);
        }
        tried.push(bundle_sidecar);
    }

    for base in xdg_data_dirs() {
        let candidate = base.join("vinilo/sidecar");
        if candidate.join("main.js").is_file() {
            #[cfg(debug_assertions)]
            if let Some(dev_dir) = workspace_sidecar_dir()
                && dev_dir.join("main.js").is_file()
            {
                tracing::warn!(
                    installed = %candidate.display(),
                    workspace = %dev_dir.display(),
                    "installed sidecar shadows workspace tree; set VINILO_SIDECAR to override"
                );
            }
            return Ok(candidate);
        }
        tried.push(candidate);
    }

    #[cfg(debug_assertions)]
    if let Some(dev_dir) = workspace_sidecar_dir() {
        if dev_dir.join("main.js").is_file() {
            return Ok(dev_dir);
        }
        tried.push(dev_dir);
    }

    let list = tried
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!("sidecar not found (looked in: {list}). Run `make sidecar` to install it.")
}

fn electron_binary(sidecar: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        sidecar.join("node_modules/electron/dist/Electron.app/Contents/MacOS/Electron")
    }
    #[cfg(not(target_os = "macos"))]
    {
        sidecar.join("node_modules/electron/dist/electron")
    }
}

/// Spawn the Electron sidecar and wire async stdin/stdout/stderr tasks.
pub fn spawn() -> Result<(Handle, mpsc::UnboundedReceiver<Incoming>)> {
    let dir = locate()?;
    let electron = electron_binary(&dir);
    if !electron.is_file() {
        bail!(
            "Electron not installed at {}. Run `make sidecar`.",
            electron.display()
        );
    }

    let mut cmd = TokioCommand::new(&electron);
    cmd.arg(".")
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn sidecar from {}", dir.display()))?;
    let pgid = child.id();

    let stdin = child.stdin.take().context("sidecar stdin pipe missing")?;
    let stdout = child.stdout.take().context("sidecar stdout pipe missing")?;
    let stderr = child.stderr.take().context("sidecar stderr pipe missing")?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Incoming>();

    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(rest) = line.strip_prefix("[sidecar] ") {
                tracing::info!(target: "sidecar", "{rest}");
            } else if !line.trim().is_empty() {
                tracing::debug!(target: "chromium", "{line}");
            }
        }
    });

    tokio::spawn(async move {
        let mut writer = stdin;
        while let Some(command) = cmd_rx.recv().await {
            let mut payload = match serde_json::to_string(&command) {
                Ok(text) => text,
                Err(err) => {
                    tracing::error!(error = %err, "failed to serialize sidecar command");
                    continue;
                }
            };
            payload.push('\n');
            if let Err(err) = writer.write_all(payload.as_bytes()).await {
                tracing::warn!(error = %err, "sidecar stdin write failed");
                break;
            }
            if let Err(err) = writer.flush().await {
                tracing::warn!(error = %err, "sidecar stdin flush failed");
                break;
            }
        }
    });

    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let message = match serde_json::from_str::<Event>(&line) {
                Ok(ev) => Incoming::Event(ev),
                Err(err) => {
                    tracing::warn!(error = %err, raw = %line, "unparsed sidecar line");
                    Incoming::Unparsed(line)
                }
            };
            if ev_tx.send(message).is_err() {
                break;
            }
        }

        let reason = match child.wait().await {
            Ok(status) => format!("sidecar exited: {status}"),
            Err(err) => format!("sidecar wait failed: {err}"),
        };
        let _ = ev_tx.send(Incoming::Died(reason));
    });

    let handle = Handle {
        tx: cmd_tx,
        pgid,
        limiter: Arc::new(Mutex::new(HashMap::new())),
    };
    Ok((handle, ev_rx))
}

/// Exponential restart backoff capped at 30 seconds (`1, 2, 4, 8, 16, 30`).
pub fn restart_delay(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(5)).min(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_delay_doubles_and_caps_at_thirty_seconds() {
        assert_eq!(restart_delay(0), Duration::from_secs(1));
        assert_eq!(restart_delay(1), Duration::from_secs(2));
        assert_eq!(restart_delay(4), Duration::from_secs(16));
        assert_eq!(restart_delay(5), Duration::from_secs(30));
        assert_eq!(restart_delay(99), Duration::from_secs(30));
    }
}
