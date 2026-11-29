//! Zero-polling `inotify` watcher for Omarchy's live theme directory.
//!
//! `omarchy-theme-set` atomically swaps symlinks and files under
//! `~/.local/state/omarchy/current/theme/`. This watcher arms watches **before**
//! loading the initial palette, uses diff-based re-arming (adding new watches before
//! removing stale ones so there is never an unwatched gap), slides its debounce
//! window across write bursts, and performs bounded exponential retries on transient
//! reload errors (such as a symlink swapped to a target directory whose `colors.toml`
//! is materialized shortly afterwards).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::{ThemeError, ThemeEvent, ThemePalette};

/// Default debounce window coalescing bursts of file writes and symlink swaps.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(50);

/// Default base retry delay after a transient `colors.toml` load error.
pub const DEFAULT_RETRY_BASE: Duration = Duration::from_millis(50);

/// Maximum delay between bounded transient reload retries.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Default maximum consecutive transient reload retries before settling to [`WatcherPhase::Idle`].
pub const DEFAULT_MAX_RETRIES: u32 = 10;

/// Configuration for [`spawn_theme_watcher`].
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Directory corresponding to `~/.local/state/omarchy/current`.
    pub omarchy_current_dir: PathBuf,
    /// Sliding debounce duration after filesystem notifications before reloading.
    pub debounce: Duration,
    /// Base delay for bounded exponential retries on transient reload errors.
    pub retry_base: Duration,
    /// Maximum consecutive transient reload retries before returning to `Idle`.
    pub max_retries: u32,
}

impl WatcherConfig {
    pub fn new(omarchy_current_dir: PathBuf) -> Self {
        Self {
            omarchy_current_dir,
            debounce: DEFAULT_DEBOUNCE,
            retry_base: DEFAULT_RETRY_BASE,
            max_retries: DEFAULT_MAX_RETRIES,
        }
    }

    pub fn default_omarchy() -> Result<Self, ThemeError> {
        let dir = ThemePalette::default_omarchy_dir().ok_or_else(|| {
            ThemeError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not resolve user state directory for Omarchy theme",
            ))
        })?;
        Ok(Self::new(dir))
    }
}

/// Explicit state machine phase of the background theme watcher loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherPhase {
    /// Armed and waiting for filesystem events (zero polling).
    Idle,
    /// Coalescing filesystem notifications until `deadline`.
    Debouncing { deadline: tokio::time::Instant },
    /// Re-arming watches and reloading `colors.toml` from disk.
    Reloading,
    /// Waiting to retry a transient reload error with bounded exponential backoff.
    RetryWait {
        attempts: u32,
        next_at: tokio::time::Instant,
    },
}

impl WatcherPhase {
    /// Canonical TLA+ state name matching `formal/app/ThemeWatcher.tla`.
    pub const fn as_tla_name(&self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Debouncing { .. } => "Debouncing",
            Self::Reloading => "Reloading",
            Self::RetryWait { .. } => "RetryWait",
        }
    }
}

struct RunningWatcher {
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// Keeps the background `inotify` watcher alive; dropping it stops watching cleanly.
pub struct ThemeWatcherHandle(Option<RunningWatcher>);

impl ThemeWatcherHandle {
    /// Returns `true` while the background watcher task is still attached.
    pub fn is_running(&self) -> bool {
        self.0.is_some()
    }

    /// Explicitly shuts down and detaches the background watcher task.
    pub fn shutdown(&mut self) {
        if let Some(running) = self.0.take() {
            let _ = running.shutdown.send(());
            running.task.abort();
        }
    }
}

impl Drop for ThemeWatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) enum WatcherTraceEvent {
    StartupArmFirst,
    StartupLoadAfterArm {
        ok: bool,
        phase: &'static str,
        palette: ThemePalette,
    },
    DebounceStart,
    DebounceExpire,
    ReloadAndEmit {
        ok: bool,
        phase: &'static str,
        palette: ThemePalette,
    },
    RetryReload,
}

#[cfg(test)]
pub(crate) type WatcherTraceHook = std::sync::Arc<dyn Fn(WatcherTraceEvent) + Send + Sync>;

fn retry_delay(attempt: u32, base: Duration) -> Duration {
    let shift = attempt.saturating_sub(1).min(6);
    let factor = 1u32 << shift;
    base.saturating_mul(factor).min(MAX_RETRY_DELAY)
}

/// Spawns a zero-polling `inotify` watcher that emits [`ThemeEvent::PaletteChanged`]
/// whenever `colors.toml` changes (including across atomic symlink/directory swaps).
///
/// Arms filesystem watches **before** loading the initial palette so swaps occurring
/// concurrently with startup are never lost. Returns the initially loaded [`ThemePalette`]
/// (or dark fallback) along with a handle that keeps the watcher running.
pub fn spawn_theme_watcher(
    config: WatcherConfig,
    events: mpsc::Sender<ThemeEvent>,
) -> Result<(ThemePalette, ThemeWatcherHandle), ThemeError> {
    #[cfg(test)]
    {
        spawn_theme_watcher_inner(config, events, None)
    }
    #[cfg(not(test))]
    {
        spawn_theme_watcher_inner(config, events)
    }
}

#[cfg(test)]
pub(crate) fn spawn_theme_watcher_traced(
    config: WatcherConfig,
    events: mpsc::Sender<ThemeEvent>,
    trace: WatcherTraceHook,
) -> Result<(ThemePalette, ThemeWatcherHandle), ThemeError> {
    spawn_theme_watcher_inner(config, events, Some(trace))
}

fn is_mutation_event(event: &Event) -> bool {
    match event.kind {
        notify::EventKind::Create(_)
        | notify::EventKind::Modify(_)
        | notify::EventKind::Remove(_)
        | notify::EventKind::Any
        | notify::EventKind::Other => true,
        notify::EventKind::Access(notify::event::AccessKind::Close(
            notify::event::AccessMode::Write,
        )) => true,
        notify::EventKind::Access(_) => false,
    }
}

fn spawn_theme_watcher_inner(
    config: WatcherConfig,
    events: mpsc::Sender<ThemeEvent>,
    #[cfg(test)] trace: Option<WatcherTraceHook>,
) -> Result<(ThemePalette, ThemeWatcherHandle), ThemeError> {
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<()>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
        Ok(ev) => {
            if is_mutation_event(&ev) {
                let _ = raw_tx.send(());
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "omarchy theme inotify watch error");
        }
    })
    .map_err(|e| ThemeError::Watch(e.to_string()))?;

    // 1. Arm watches BEFORE initial disk read so atomic swaps during startup are observed.
    let mut watched_paths = HashSet::new();
    rearm_watches(
        &mut watcher,
        &config.omarchy_current_dir,
        &mut watched_paths,
    );
    #[cfg(test)]
    if let Some(hook) = &trace {
        hook(WatcherTraceEvent::StartupArmFirst);
    }

    // 2. Load initial palette after watches are armed.
    let (initial, mut phase) =
        match ThemePalette::load_from_omarchy_dir(&config.omarchy_current_dir) {
            Ok(pal) => (pal, WatcherPhase::Idle),
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    dir = %config.omarchy_current_dir.display(),
                    "initial colors.toml unavailable; scheduling bounded retry"
                );
                let next_phase = if config.max_retries > 0 {
                    let delay = retry_delay(1, config.retry_base);
                    WatcherPhase::RetryWait {
                        attempts: 1,
                        next_at: tokio::time::Instant::now() + delay,
                    }
                } else {
                    WatcherPhase::Idle
                };
                (ThemePalette::default_dark(), next_phase)
            }
        };
    #[cfg(test)]
    if let Some(hook) = &trace {
        hook(WatcherTraceEvent::StartupLoadAfterArm {
            ok: matches!(phase, WatcherPhase::Idle),
            phase: phase.as_tla_name(),
            palette: initial.clone(),
        });
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    let initial_for_task = initial.clone();
    let task = tokio::spawn(async move {
        let mut last_palette = initial_for_task;
        let debounce = config.debounce;
        let max_debounce_span = debounce.saturating_mul(10).max(debounce);
        let mut retry_attempts: u32 = match phase {
            WatcherPhase::RetryWait { attempts, .. } => attempts,
            _ => 0,
        };
        let mut burst_cap: Option<tokio::time::Instant> = None;

        loop {
            match phase {
                WatcherPhase::Idle => {
                    retry_attempts = 0;
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        maybe_ev = raw_rx.recv() => {
                            if maybe_ev.is_none() {
                                break;
                            }
                            let now = tokio::time::Instant::now();
                            burst_cap = Some(now + max_debounce_span);
                            phase = WatcherPhase::Debouncing {
                                deadline: now + debounce,
                            };
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(WatcherTraceEvent::DebounceStart);
                            }
                        }
                    }
                }
                WatcherPhase::Debouncing { deadline } => {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        _ = tokio::time::sleep_until(deadline) => {
                            burst_cap = None;
                            phase = WatcherPhase::Reloading;
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(WatcherTraceEvent::DebounceExpire);
                            }
                        }
                        more = raw_rx.recv() => {
                            if more.is_none() {
                                break;
                            }
                            // Sliding debounce bounded by `burst_cap` so continuous bursts
                            // cannot starve reloads indefinitely.
                            let now = tokio::time::Instant::now();
                            let cap = burst_cap.unwrap_or(now + max_debounce_span);
                            let next_deadline = (now + debounce).min(cap);
                            phase = WatcherPhase::Debouncing {
                                deadline: next_deadline,
                            };
                        }
                    }
                }
                WatcherPhase::Reloading => {
                    // Diff-based re-arm adds new targets before removing stale ones.
                    rearm_watches(
                        &mut watcher,
                        &config.omarchy_current_dir,
                        &mut watched_paths,
                    );

                    match ThemePalette::load_from_omarchy_dir(&config.omarchy_current_dir) {
                        Ok(next) => {
                            retry_attempts = 0;
                            let changed = next != last_palette;
                            if changed {
                                last_palette = next.clone();
                            }
                            phase = WatcherPhase::Idle;
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(WatcherTraceEvent::ReloadAndEmit {
                                    ok: true,
                                    phase: phase.as_tla_name(),
                                    palette: last_palette.clone(),
                                });
                            }
                            if changed
                                && events.send(ThemeEvent::PaletteChanged(next)).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                error = %err,
                                dir = %config.omarchy_current_dir.display(),
                                attempt = retry_attempts.saturating_add(1),
                                "transient colors.toml reload error"
                            );
                            let next_attempt = retry_attempts.saturating_add(1);
                            if next_attempt <= config.max_retries {
                                retry_attempts = next_attempt;
                                let delay = retry_delay(next_attempt, config.retry_base);
                                phase = WatcherPhase::RetryWait {
                                    attempts: next_attempt,
                                    next_at: tokio::time::Instant::now() + delay,
                                };
                            } else {
                                retry_attempts = 0;
                                phase = WatcherPhase::Idle;
                            }
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(WatcherTraceEvent::ReloadAndEmit {
                                    ok: false,
                                    phase: phase.as_tla_name(),
                                    palette: last_palette.clone(),
                                });
                            }
                        }
                    }
                }
                WatcherPhase::RetryWait { next_at, .. } => {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        _ = tokio::time::sleep_until(next_at) => {
                            phase = WatcherPhase::Reloading;
                            #[cfg(test)]
                            if let Some(hook) = &trace {
                                hook(WatcherTraceEvent::RetryReload);
                            }
                        }
                        maybe_ev = raw_rx.recv() => {
                            if maybe_ev.is_none() {
                                break;
                            }
                            // A fresh filesystem event supersedes the backoff wait.
                            retry_attempts = 0;
                            let now = tokio::time::Instant::now();
                            burst_cap = Some(now + max_debounce_span);
                            phase = WatcherPhase::Debouncing {
                                deadline: now + debounce,
                            };
                        }
                    }
                }
            }
        }
    });

    Ok((
        initial,
        ThemeWatcherHandle(Some(RunningWatcher {
            shutdown: shutdown_tx,
            task,
        })),
    ))
}

fn candidate_watch_paths(current_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(8);

    // Nearest existing ancestor ensures launching before Omarchy writes its state still works.
    let mut ancestor = current_dir.to_path_buf();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            break;
        };
        if parent == ancestor {
            break;
        }
        ancestor = parent.to_path_buf();
    }
    if ancestor.exists() {
        paths.push(ancestor.clone());
    }
    if let Some(parent) = ancestor.parent()
        && parent.exists()
    {
        paths.push(parent.to_path_buf());
    }

    if current_dir.exists() {
        paths.push(current_dir.to_path_buf());
    }

    // Watch the canonical resolved target of `theme` and `theme/colors.toml` so
    // diff-based rearming sees a distinct path whenever the symlink target changes,
    // without ever unwatching `current_dir`.
    let theme_dir = current_dir.join("theme");
    if let Ok(canon_dir) = std::fs::canonicalize(&theme_dir) {
        if canon_dir.exists() {
            paths.push(canon_dir.clone());
        }
        let canon_colors = canon_dir.join("colors.toml");
        if canon_colors.exists() {
            paths.push(canon_colors);
        }
    } else if theme_dir.exists() {
        paths.push(theme_dir.clone());
        let colors_file = theme_dir.join("colors.toml");
        if colors_file.exists() {
            paths.push(colors_file);
        }
    }

    paths
}

/// Diff-based watch refresh: adds all newly desired watches BEFORE removing stale ones
/// so symlink swaps never create an unwatched blind window.
fn rearm_watches(
    watcher: &mut RecommendedWatcher,
    current_dir: &Path,
    tracked: &mut HashSet<PathBuf>,
) {
    let desired: HashSet<PathBuf> = candidate_watch_paths(current_dir).into_iter().collect();

    for path in &desired {
        if !tracked.contains(path) && watcher.watch(path, RecursiveMode::NonRecursive).is_ok() {
            tracked.insert(path.clone());
        }
    }

    let stale: Vec<PathBuf> = tracked
        .iter()
        .filter(|p| !desired.contains(*p))
        .cloned()
        .collect();
    for old in stale {
        let _ = watcher.unwatch(&old);
        tracked.remove(&old);
    }
}
