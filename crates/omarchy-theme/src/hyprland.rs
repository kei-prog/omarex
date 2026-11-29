//! Zero-polling Hyprland IPC client for live `decoration:rounding` tracking.
//!
//! Queries `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` on every
//! connect/reconnect and subscribes to `.socket2.sock` for `configreloaded>>` events —
//! zero subprocess forks and zero idle polling.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::{ThemeError, ThemeEvent};

const ROUNDING_QUERY: &[u8] = b"j/getoption decoration:rounding";
const IPC_TIMEOUT: Duration = Duration::from_millis(500);
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct HyprOptionInt {
    #[serde(default)]
    int: Option<i64>,
}

/// Resolves the active Hyprland IPC socket directory from environment variables.
///
/// Returns `None` when not running under a Hyprland session.
pub fn hyprland_socket_dir() -> Option<PathBuf> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    if sig.trim().is_empty() {
        return None;
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| dirs::runtime_dir().map(|p| p.to_string_lossy().into_owned()))?;
    let dir = PathBuf::from(runtime).join("hypr").join(sig);
    dir.exists().then_some(dir)
}

/// Parses a Hyprland `j/getoption decoration:rounding` JSON response into a non-negative `f32`.
pub fn parse_rounding_json(raw: &str) -> Result<f32, ThemeError> {
    let parsed: HyprOptionInt =
        serde_json::from_str(raw).map_err(|e| ThemeError::Hyprland(e.to_string()))?;
    let val = parsed
        .int
        .ok_or_else(|| ThemeError::Hyprland("missing `int` field in hyprland option".to_owned()))?;
    Ok(val.max(0) as f32)
}

/// Synchronously queries `decoration:rounding` from `<socket_dir>/.socket.sock`.
pub fn query_rounding_sync(socket_dir: &Path) -> Result<f32, ThemeError> {
    let sock_path = socket_dir.join(".socket.sock");
    let mut stream = StdUnixStream::connect(&sock_path)?;
    stream.set_read_timeout(Some(IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    stream.write_all(ROUNDING_QUERY)?;
    stream.shutdown(std::net::Shutdown::Write)?;

    let mut buf = String::new();
    stream.read_to_string(&mut buf)?;
    parse_rounding_json(&buf)
}

/// Asynchronously queries `decoration:rounding` from `<socket_dir>/.socket.sock`.
pub async fn query_rounding(socket_dir: &Path) -> Result<f32, ThemeError> {
    let sock_path = socket_dir.join(".socket.sock");
    let fut = async move {
        let mut stream = UnixStream::connect(&sock_path).await?;
        stream.write_all(ROUNDING_QUERY).await?;
        stream.shutdown().await?;
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await?;
        parse_rounding_json(&buf)
    };
    tokio::time::timeout(IPC_TIMEOUT, fut)
        .await
        .map_err(|_| ThemeError::Hyprland("timed out querying Hyprland socket".to_owned()))?
}

/// Queries the current Hyprland `decoration:rounding`, cleanly falling back to `0.0`
/// if outside Hyprland or if the socket is unavailable.
pub fn query_current_rounding_or_zero() -> f32 {
    let Some(dir) = hyprland_socket_dir() else {
        return 0.0;
    };
    query_rounding_sync(&dir).unwrap_or(0.0)
}

/// Explicit state machine phase of the Hyprland `.socket2.sock` rounding watcher.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HyprlandWatcherPhase {
    /// Not currently connected to `.socket2.sock`; will retry after `backoff`.
    Disconnected { backoff: Duration },
    /// Connected to `.socket2.sock` after synchronizing `last_rounding` via `query_rounding`.
    Connected { last_rounding: f32 },
}

/// Keeps the Hyprland `.socket2.sock` event listener alive; dropping cancels it.
pub struct HyprlandWatcherHandle(Option<tokio::task::JoinHandle<()>>);

impl HyprlandWatcherHandle {
    /// Returns `true` while the background listener task is attached.
    pub fn is_running(&self) -> bool {
        self.0.is_some()
    }

    /// Cancels and detaches the background listener task.
    pub fn shutdown(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

impl Drop for HyprlandWatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HyprlandTraceEvent {
    Connect { emitted_rounding: f32 },
    Disconnect,
    HandleReloadEvent { emitted_rounding: f32 },
}

#[cfg(test)]
pub(crate) type HyprlandTraceHook = std::sync::Arc<dyn Fn(HyprlandTraceEvent) + Send + Sync>;

/// Starts listening on Hyprland's live `.socket2.sock` if running under Hyprland.
///
/// Returns `(initial_rounding, Option<HyprlandWatcherHandle>)`. Outside Hyprland,
/// cleanly returns `(0.0, None)` without spawning any task.
pub fn spawn_hyprland_rounding_watcher(
    events: mpsc::Sender<ThemeEvent>,
) -> (f32, Option<HyprlandWatcherHandle>) {
    let Some(dir) = hyprland_socket_dir() else {
        return (0.0, None);
    };
    let initial = query_rounding_sync(&dir).unwrap_or(0.0);
    let handle = spawn_hyprland_rounding_watcher_in(dir, initial, events);
    (initial, Some(handle))
}

/// Testable entry point targeting an explicit Hyprland socket directory.
pub fn spawn_hyprland_rounding_watcher_in(
    socket_dir: PathBuf,
    initial_rounding: f32,
    events: mpsc::Sender<ThemeEvent>,
) -> HyprlandWatcherHandle {
    #[cfg(test)]
    {
        spawn_hyprland_rounding_watcher_inner(
            socket_dir,
            initial_rounding,
            events,
            INITIAL_RECONNECT_BACKOFF,
            None,
        )
    }
    #[cfg(not(test))]
    {
        spawn_hyprland_rounding_watcher_inner(
            socket_dir,
            initial_rounding,
            events,
            INITIAL_RECONNECT_BACKOFF,
        )
    }
}

#[cfg(test)]
pub(crate) fn spawn_hyprland_rounding_watcher_traced(
    socket_dir: PathBuf,
    initial_rounding: f32,
    events: mpsc::Sender<ThemeEvent>,
    initial_backoff: Duration,
    trace: HyprlandTraceHook,
) -> HyprlandWatcherHandle {
    spawn_hyprland_rounding_watcher_inner(
        socket_dir,
        initial_rounding,
        events,
        initial_backoff,
        Some(trace),
    )
}

fn spawn_hyprland_rounding_watcher_inner(
    socket_dir: PathBuf,
    initial_rounding: f32,
    events: mpsc::Sender<ThemeEvent>,
    initial_backoff: Duration,
    #[cfg(test)] trace: Option<HyprlandTraceHook>,
) -> HyprlandWatcherHandle {
    enum HyprlandLoopState {
        Disconnected {
            backoff: Duration,
        },
        Connected {
            last_rounding: f32,
            reader: BufReader<UnixStream>,
        },
    }

    let task = tokio::spawn(async move {
        let mut last_emitted = if initial_rounding.is_finite() {
            initial_rounding.max(0.0)
        } else {
            0.0
        };
        let mut state = HyprlandLoopState::Disconnected {
            backoff: initial_backoff,
        };
        let event_sock = socket_dir.join(".socket2.sock");

        loop {
            match &mut state {
                HyprlandLoopState::Disconnected { backoff } => {
                    let cur_backoff = *backoff;
                    if events.is_closed() {
                        return;
                    }
                    match UnixStream::connect(&event_sock).await {
                        Ok(stream) => {
                            // Unconditionally re-query rounding on every connect/reconnect so
                            // `configreloaded>>` events missed while disconnected are never lost.
                            if let Ok(next) = query_rounding(&socket_dir).await
                                && (next - last_emitted).abs() > f32::EPSILON
                            {
                                last_emitted = next;
                                if events
                                    .send(ThemeEvent::RoundingChanged(next))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            state = HyprlandLoopState::Connected {
                                last_rounding: last_emitted,
                                reader: BufReader::new(stream),
                            };
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(HyprlandTraceEvent::Connect {
                                    emitted_rounding: last_emitted,
                                });
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                error = %err,
                                path = %event_sock.display(),
                                "hyprland socket2 connect failed; backing off"
                            );
                            if events.is_closed() {
                                return;
                            }
                            tokio::time::sleep(cur_backoff).await;
                            state = HyprlandLoopState::Disconnected {
                                backoff: (cur_backoff * 2).min(MAX_RECONNECT_BACKOFF),
                            };
                        }
                    }
                }
                HyprlandLoopState::Connected {
                    last_rounding,
                    reader,
                } => {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) => {
                            // EOF — Hyprland closed or restarted socket2.
                            state = HyprlandLoopState::Disconnected {
                                backoff: initial_backoff,
                            };
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(HyprlandTraceEvent::Disconnect);
                            }
                            if events.is_closed() {
                                return;
                            }
                            tokio::time::sleep(initial_backoff).await;
                        }
                        Ok(_) => {
                            if is_config_reloaded_event(&line) {
                                if let Ok(next) = query_rounding(&socket_dir).await
                                    && (next - *last_rounding).abs() > f32::EPSILON
                                {
                                    *last_rounding = next;
                                    last_emitted = next;
                                    if events
                                        .send(ThemeEvent::RoundingChanged(next))
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                #[cfg(test)]
                                if let Some(hook) = &trace {
                                    hook(HyprlandTraceEvent::HandleReloadEvent {
                                        emitted_rounding: last_emitted,
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            tracing::debug!(error = %err, "hyprland socket2 read error");
                            state = HyprlandLoopState::Disconnected {
                                backoff: initial_backoff,
                            };
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(HyprlandTraceEvent::Disconnect);
                            }
                            if events.is_closed() {
                                return;
                            }
                            tokio::time::sleep(initial_backoff).await;
                        }
                    }
                }
            }
        }
    });

    HyprlandWatcherHandle(Some(task))
}

fn is_config_reloaded_event(line: &str) -> bool {
    line.starts_with("configreloaded>>")
}
