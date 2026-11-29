//! Live Omarchy theme integration, zero-polling Hyprland IPC rounding watcher,
//! and native D-Bus desktop notifications for `omarex`.

pub mod colors;
pub mod hyprland;
pub mod notify;
pub mod watcher;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tokio::sync::mpsc;

pub use colors::{
    AppearanceMode, MaterialStyle, RexSetThemeArgs, Rgb, Rgba, TerminalColors, ThemePalette,
    UiTokens,
};
pub use hyprland::{
    HyprlandWatcherHandle, HyprlandWatcherPhase, hyprland_socket_dir, parse_rounding_json,
    query_current_rounding_or_zero, query_rounding, query_rounding_sync,
    spawn_hyprland_rounding_watcher, spawn_hyprland_rounding_watcher_in,
};
pub use notify::{
    DEFAULT_MAX_TRACKED_BLOCKS, DEFAULT_RATE_LIMIT, DesktopNotifier, MuteFilter,
    NotificationRequest, NotificationTarget, NotificationUrgency, PendingNotificationRegistry,
    PendingSlot, sanitize_notification_text,
};
pub use watcher::{
    DEFAULT_DEBOUNCE, DEFAULT_MAX_RETRIES, DEFAULT_RETRY_BASE, ThemeWatcherHandle, WatcherConfig,
    WatcherPhase, spawn_theme_watcher,
};

/// Errors produced by `omarchy-theme`.
#[derive(Debug, Error)]
pub enum ThemeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("theme parse error: {0}")]
    Parse(String),
    #[error("filesystem watcher error: {0}")]
    Watch(String),
    #[error("Hyprland IPC error: {0}")]
    Hyprland(String),
    #[error("D-Bus notification error: {0}")]
    Dbus(String),
}

/// Live events pushed from zero-polling Omarchy and Hyprland watchers.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "ThemeEvent is low-frequency and keeps the public ThemeEvent::PaletteChanged(ThemePalette) signature"
)]
pub enum ThemeEvent {
    /// Emitted when `~/.local/state/omarchy/current/theme/colors.toml` changes.
    PaletteChanged(ThemePalette),
    /// Emitted when Hyprland's `decoration:rounding` changes after `configreloaded`.
    RoundingChanged(f32),
}

/// Combined live theme state consumed by `gpu-renderer`, `ui-chrome`, and `omarex`.
///
/// Canonical fields are [`palette`](Self::palette), [`rounding`](Self::rounding), and
/// [`material`](Self::material); derived properties (`background()`, `foreground()`,
/// `accent()`, `corner_radius()`, `is_dark()`) are computed from the canonical fields
/// so they cannot desynchronize.
#[derive(Debug, Clone)]
pub struct Theme {
    pub rounding: f32,
    pub material: MaterialStyle,
    pub palette: ThemePalette,
}

fn sanitize_rounding(rounding: f32) -> f32 {
    if rounding.is_finite() {
        rounding.max(0.0)
    } else {
        0.0
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_parts(ThemePalette::default_dark(), 0.0, MaterialStyle::Classic)
    }
}

impl Theme {
    /// Builds a [`Theme`] from a parsed [`ThemePalette`], Hyprland rounding, and material style.
    pub fn from_parts(palette: ThemePalette, rounding: f32, material: MaterialStyle) -> Self {
        let clamped_rounding = sanitize_rounding(rounding);
        Self {
            rounding: clamped_rounding,
            material,
            palette,
        }
    }

    /// Loads the current Omarchy palette and Hyprland `decoration:rounding` with clean fallbacks.
    pub fn load_live() -> Self {
        let palette = ThemePalette::load_omarchy_or_default();
        let rounding = query_current_rounding_or_zero();
        Self::from_parts(palette, rounding, MaterialStyle::Classic)
    }

    /// Returns `true` when the active palette is dark.
    pub const fn is_dark(&self) -> bool {
        self.palette.mode.is_dark()
    }

    /// Returns the terminal background color derived from [`ThemePalette`].
    pub const fn background(&self) -> Rgb {
        self.palette.terminal.background
    }

    /// Returns the terminal foreground color derived from [`ThemePalette`].
    pub const fn foreground(&self) -> Rgb {
        self.palette.terminal.foreground
    }

    /// Returns the primary UI accent color derived from [`ThemePalette`].
    pub const fn accent(&self) -> Rgb {
        self.palette.ui.accent_primary.rgb()
    }

    /// Returns the integer pixel corner radius derived from [`Self::rounding`].
    pub fn corner_radius(&self) -> u32 {
        sanitize_rounding(self.rounding).round() as u32
    }

    /// Returns the non-negative Hyprland rounding value.
    pub fn rounding(&self) -> f32 {
        sanitize_rounding(self.rounding)
    }

    /// Returns the active [`MaterialStyle`].
    pub const fn material(&self) -> MaterialStyle {
        self.material
    }

    /// Returns the active [`ThemePalette`].
    pub const fn palette(&self) -> &ThemePalette {
        &self.palette
    }

    /// Returns a clone of this theme with an updated validated rounding value.
    pub fn with_rounding(&self, rounding: f32) -> Self {
        Self::from_parts(self.palette.clone(), rounding, self.material)
    }

    /// Updates the active palette, keeping derived state synchronized. Returns `true` if changed.
    pub fn set_palette(&mut self, palette: ThemePalette) -> bool {
        if self.palette == palette {
            return false;
        }
        self.palette = palette;
        true
    }

    /// Updates the Hyprland rounding value (clamped to finite `>= 0.0`). Returns `true` if changed.
    pub fn set_rounding(&mut self, rounding: f32) -> bool {
        let next = sanitize_rounding(rounding);
        if (self.rounding - next).abs() <= f32::EPSILON {
            return false;
        }
        self.rounding = next;
        true
    }

    /// Updates the active [`MaterialStyle`].
    pub fn set_material(&mut self, material: MaterialStyle) {
        self.material = material;
    }

    /// Returns derived UI tokens adjusted for the current [`MaterialStyle`].
    pub fn effective_ui(&self) -> UiTokens {
        self.palette.ui.with_material(self.material)
    }

    /// Applies an incoming [`ThemeEvent`] in place, returning `true` if state changed.
    pub fn apply_event(&mut self, event: ThemeEvent) -> bool {
        match event {
            ThemeEvent::PaletteChanged(palette) => self.set_palette(palette),
            ThemeEvent::RoundingChanged(rounding) => self.set_rounding(rounding),
        }
    }
}

/// Reserved built-in theme name that tracks live `~/.local/state/omarchy/current/theme/`.
pub const OMARCHY_LIVE_THEME_NAME: &str = "omarchy-live";
/// Built-in dark fallback theme name.
pub const OMARCHY_DEFAULT_DARK_NAME: &str = "omarchy-default-dark";
/// Built-in light fallback theme name.
pub const OMARCHY_DEFAULT_LIGHT_NAME: &str = "omarchy-default-light";

/// Explicit provenance of a discovered theme entry, eliminating invalid combinations of
/// `colors_path` / `is_user_override` / `is_builtin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeOrigin {
    /// Live `~/.local/state/omarchy/current/theme/` entry.
    Live { colors_path: Option<PathBuf> },
    /// Compiled-in fallback theme (`omarchy-default-dark` / `omarchy-default-light`).
    BuiltinFallback,
    /// User override under `~/.config/omarchy/themes/<name>/colors.toml`.
    UserOverride { colors_path: PathBuf },
    /// System theme under `/usr/share/omarchy/themes/<name>/colors.toml`.
    System { colors_path: PathBuf },
}

impl ThemeOrigin {
    /// Path to `colors.toml` on disk, if backed by a filesystem path.
    pub fn colors_path(&self) -> Option<&Path> {
        match self {
            Self::Live { colors_path } => colors_path.as_deref(),
            Self::BuiltinFallback => None,
            Self::UserOverride { colors_path } | Self::System { colors_path } => Some(colors_path),
        }
    }

    /// Returns `true` for live and compiled-in fallback themes.
    pub const fn is_builtin(&self) -> bool {
        matches!(self, Self::Live { .. } | Self::BuiltinFallback)
    }

    /// Returns `true` for user-overridden themes in `~/.config/omarchy/themes`.
    pub const fn is_user_override(&self) -> bool {
        matches!(self, Self::UserOverride { .. })
    }

    /// Human-readable origin subtitle suitable for theme-picker UI lists.
    pub const fn subtitle(&self) -> &'static str {
        match self {
            Self::Live { .. } | Self::BuiltinFallback => "Built-in",
            Self::UserOverride { .. } => "~/.config/omarchy/themes",
            Self::System { .. } => "/usr/share/omarchy/themes",
        }
    }
}

/// Metadata for a discovered Omarchy or built-in theme entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeDescriptor {
    pub name: String,
    pub mode: AppearanceMode,
    pub origin: ThemeOrigin,
}

impl ThemeDescriptor {
    /// Constructs a [`ThemeDescriptor`] from a validated [`ThemeOrigin`].
    pub fn new(name: String, mode: AppearanceMode, origin: ThemeOrigin) -> Self {
        Self { name, mode, origin }
    }

    pub fn origin(&self) -> &ThemeOrigin {
        &self.origin
    }

    pub fn colors_path(&self) -> Option<&Path> {
        self.origin.colors_path()
    }

    pub const fn is_builtin(&self) -> bool {
        self.origin.is_builtin()
    }

    pub const fn is_user_override(&self) -> bool {
        self.origin.is_user_override()
    }
}

/// Lists all available themes across `~/.config/omarchy/themes/`, `/usr/share/omarchy/themes/`,
/// live Omarchy state, and built-in presets. Directories lacking `colors.toml` are skipped.
pub fn list_available_themes() -> Vec<ThemeDescriptor> {
    let user_dir = ThemePalette::default_user_themes_dir();
    let system_dir = ThemePalette::default_system_themes_dir();
    let current_dir = ThemePalette::default_omarchy_dir();
    discover_themes_in(
        user_dir.as_deref(),
        Some(system_dir.as_path()),
        current_dir.as_deref(),
    )
}

/// Alias matching design docs for [`list_available_themes`].
pub fn discover_themes() -> Vec<ThemeDescriptor> {
    list_available_themes()
}

/// Discovers themes in explicit user, system, and current-state directories (unit-test friendly).
pub fn discover_themes_in(
    user_dir: Option<&Path>,
    system_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Vec<ThemeDescriptor> {
    let live_palette = current_dir
        .and_then(|d| ThemePalette::load_from_omarchy_dir(d).ok())
        .unwrap_or_else(ThemePalette::default_dark);

    let mut out = vec![ThemeDescriptor::new(
        OMARCHY_LIVE_THEME_NAME.to_owned(),
        live_palette.mode,
        ThemeOrigin::Live {
            colors_path: current_dir.map(|d| d.join("theme/colors.toml")),
        },
    )];

    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(OMARCHY_LIVE_THEME_NAME.to_owned());

    let mut discovered = Vec::new();
    for (dir_opt, is_user) in [(user_dir, true), (system_dir, false)] {
        let Some(dir) = dir_opt else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if !entry_path.is_dir() {
                continue;
            }
            let Some(name) = entry_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            if seen.contains(&name) {
                continue;
            }
            let colors_path = entry_path.join("colors.toml");
            if !colors_path.is_file() {
                continue;
            }
            let Ok(pal) = ThemePalette::load_from_path(&colors_path) else {
                continue;
            };
            seen.insert(name.clone());
            let origin = if is_user {
                ThemeOrigin::UserOverride { colors_path }
            } else {
                ThemeOrigin::System { colors_path }
            };
            discovered.push(ThemeDescriptor::new(name, pal.mode, origin));
        }
    }

    discovered.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    out.extend(discovered);

    if !seen.contains(OMARCHY_DEFAULT_DARK_NAME) {
        out.push(ThemeDescriptor::new(
            OMARCHY_DEFAULT_DARK_NAME.to_owned(),
            AppearanceMode::Dark,
            ThemeOrigin::BuiltinFallback,
        ));
    }
    if !seen.contains(OMARCHY_DEFAULT_LIGHT_NAME) {
        out.push(ThemeDescriptor::new(
            OMARCHY_DEFAULT_LIGHT_NAME.to_owned(),
            AppearanceMode::Light,
            ThemeOrigin::BuiltinFallback,
        ));
    }
    out
}

/// Loads a theme by name from `~/.config/omarchy/themes/`, `/usr/share/omarchy/themes/`,
/// live Omarchy state (`"omarchy-live"`), or built-in fallbacks.
pub fn load_theme_by_name(name: &str) -> Result<ThemePalette, ThemeError> {
    let user_dir = ThemePalette::default_user_themes_dir();
    let system_dir = ThemePalette::default_system_themes_dir();
    let current_dir = ThemePalette::default_omarchy_dir();
    load_theme_by_name_in(
        name,
        user_dir.as_deref(),
        Some(system_dir.as_path()),
        current_dir.as_deref(),
    )
}

/// Loads a theme by name from explicit user, system, and current-state directories.
pub fn load_theme_by_name_in(
    name: &str,
    user_dir: Option<&Path>,
    system_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<ThemePalette, ThemeError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == "."
        || trimmed == ".."
    {
        return Err(ThemeError::Parse(format!("invalid theme name `{name}`")));
    }

    match trimmed {
        OMARCHY_LIVE_THEME_NAME => {
            return Ok(current_dir
                .and_then(|d| ThemePalette::load_from_omarchy_dir(d).ok())
                .unwrap_or_else(ThemePalette::default_dark));
        }
        OMARCHY_DEFAULT_DARK_NAME => return Ok(ThemePalette::default_dark()),
        OMARCHY_DEFAULT_LIGHT_NAME => return Ok(ThemePalette::default_light()),
        _ => {}
    }

    let mut last_parse_err: Option<ThemeError> = None;
    for dir_opt in [user_dir, system_dir] {
        let Some(dir) = dir_opt else {
            continue;
        };
        let candidate = dir.join(trimmed).join("colors.toml");
        if candidate.is_file() {
            match ThemePalette::load_from_path(&candidate) {
                Ok(mut pal) => {
                    if pal.source_name.is_none() {
                        pal.source_name = Some(trimmed.to_owned());
                    }
                    return Ok(pal);
                }
                Err(err) => {
                    tracing::warn!(
                        path = %candidate.display(),
                        error = %err,
                        "skipping invalid omarchy theme colors.toml"
                    );
                    last_parse_err = Some(err);
                }
            }
        }
    }

    Err(last_parse_err.unwrap_or_else(|| {
        ThemeError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("theme `{trimmed}` not found"),
        ))
    }))
}

/// Holds both zero-polling background watcher handles alive until dropped.
pub struct ThemeRuntimeHandles {
    pub theme_watcher: Option<ThemeWatcherHandle>,
    pub hyprland_watcher: Option<HyprlandWatcherHandle>,
}

/// Convenience startup helper launching both the Omarchy `inotify` theme watcher and
/// Hyprland `.socket2.sock` rounding listener onto a single [`ThemeEvent`] channel.
pub fn start_live_watchers(
    material: MaterialStyle,
) -> (Theme, mpsc::Receiver<ThemeEvent>, ThemeRuntimeHandles) {
    let (tx, rx) = mpsc::channel(32);

    let (palette, theme_watcher) = match WatcherConfig::default_omarchy()
        .and_then(|cfg| spawn_theme_watcher(cfg, tx.clone()))
    {
        Ok((pal, handle)) => (pal, Some(handle)),
        Err(err) => {
            tracing::warn!(error = %err, "omarchy theme watcher unavailable; using default theme");
            (ThemePalette::load_omarchy_or_default(), None)
        }
    };

    let (rounding, hyprland_watcher) = spawn_hyprland_rounding_watcher(tx);
    let theme = Theme::from_parts(palette, rounding, material);

    (
        theme,
        rx,
        ThemeRuntimeHandles {
            theme_watcher,
            hyprland_watcher,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        // Keep socket paths short enough for Linux's 108-byte sockaddr_un SUN_LEN limit.
        let base = if std::path::Path::new("/tmp").is_dir() {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("omx-{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn parses_dark_omarchy_v4_colors_and_builds_rex_theme() {
        let toml = r##"
# Generated by Aether for Omarchy v4.
mode = "dark"
accent = "#e28203"
selection = "#2a2a2a"
selection_foreground = "#121212"
muted = "#9e9e9e"
background = "#121212"
dark_background = "#0e0e0e"
darker_background = "#090909"
lighter_background = "#2a2a2a"
foreground = "#ffffff"
dark_foreground = "#bfbfbf"
light_foreground = "#ffffff"
bright_foreground = "#ffffff"
red = "#ef3827"
yellow = "#bca674"
orange = "#f15647"
green = "#b79d62"
cyan = "#b39456"
blue = "#e28203"
magenta = "#db860b"
bright_red = "#ff5940"
bright_yellow = "#d0ba89"
bright_green = "#cbb176"
bright_cyan = "#c8a96a"
bright_blue = "#ff980f"
bright_magenta = "#fd9d12"
"##;
        let pal = ThemePalette::from_toml_str(toml).expect("parse dark colors.toml");
        assert_eq!(pal.mode, AppearanceMode::Dark);
        assert_eq!(pal.mode_2031_reply(), b"\x1b[?997;1n");
        assert_eq!(pal.terminal.background, Rgb::new(0x12, 0x12, 0x12));
        assert_eq!(pal.terminal.foreground, Rgb::new(0xff, 0xff, 0xff));
        assert_eq!(pal.ui.surface_frame.rgb(), Rgb::new(0x0e, 0x0e, 0x0e));
        assert_eq!(pal.ui.accent_primary.rgb(), Rgb::new(0xe2, 0x82, 0x03));

        // Low-contrast #121212 on #2a2a2a is automatically promoted to readable foreground.
        assert!(
            pal.terminal
                .selection_fg
                .wcag_contrast(pal.terminal.selection_bg)
                >= 3.0
        );

        // Verify Rex set_theme payload + ANSI 16 palette + Mode 2031 scheme.
        let args = pal.to_rex_set_theme_args();
        assert_eq!(args.background, "#121212");
        assert_eq!(args.foreground, "#ffffff");
        assert_eq!(args.scheme, "dark");
        assert_eq!(args.palette.len(), 16);
        assert_eq!(args.palette[0], "0=#121212");
        assert_eq!(args.palette[1], "1=#ef3827");
        assert_eq!(args.palette[4], "4=#e28203");
        assert_eq!(args.palette[15], "15=#ffffff");

        let json = pal.to_rex_set_theme_json();
        assert_eq!(json["scheme"], "dark");
        assert_eq!(json["background"], "#121212");

        // Translucent mode lowers frame/pane alpha without mutating original tokens.
        let translucent = pal.ui.with_material(MaterialStyle::translucent_default());
        assert!(translucent.surface_pane.a < 255);
        assert!(translucent.surface_frame.a <= translucent.surface_pane.a);
    }

    #[test]
    fn parses_light_theme_and_auto_detects_light_mode() {
        let toml = r##"
background = "#f8f9fb"
foreground = "#1c1f26"
accent = "#1e66f5"
red = "#d20f39"
green = "#40a02b"
"##;
        let pal = ThemePalette::from_toml_str(toml).expect("parse light colors.toml");
        assert_eq!(pal.mode, AppearanceMode::Light);
        assert_eq!(pal.mode_2031_reply(), b"\x1b[?997;2n");
        assert_eq!(pal.to_rex_set_theme_args().scheme, "light");
        // Light mode hover & borders use dark-ink alphas (r=0, g=0, b=0).
        assert_eq!(pal.ui.surface_row_hover.rgb(), Rgb::new(0, 0, 0));
        assert_eq!(pal.ui.border_hairline.rgb(), Rgb::new(0, 0, 0));
    }

    #[test]
    fn unreadable_low_contrast_ansi_blue_and_status_working_are_lifted() {
        let toml = r##"
mode = "dark"
accent = "#7675d2"
selection = "#2a2a2a"
selection_foreground = "#121212"
muted = "#9e9e9e"
background = "#121212"
dark_background = "#0e0e0e"
darker_background = "#090909"
lighter_background = "#2a2a2a"
foreground = "#ffffff"
red = "#d2594b"
yellow = "#efcf76"
orange = "#d97266"
green = "#f5d970"
cyan = "#e4c06b"
blue = "#0d003d"
magenta = "#b963be"
bright_red = "#ff7966"
bright_yellow = "#f7d988"
bright_green = "#fce283"
bright_cyan = "#f0d188"
bright_blue = "#120046"
bright_magenta = "#e680f3"
"##;
        let pal = ThemePalette::from_toml_str(toml).expect("parse theme");
        let bg = pal.terminal.background;
        // Near-invisible #0d003d / #120046 on #121212 must be lifted to readable indigo-blue.
        assert!(
            pal.terminal.ansi[4].wcag_contrast(bg) >= 3.8,
            "ansi[4] blue should be readable on #121212, got {:?} (contrast {:.2})",
            pal.terminal.ansi[4],
            pal.terminal.ansi[4].wcag_contrast(bg)
        );
        assert!(
            pal.terminal.ansi[12].wcag_contrast(bg) >= 4.5,
            "ansi[12] bright_blue should be readable on #121212, got {:?} (contrast {:.2})",
            pal.terminal.ansi[12],
            pal.terminal.ansi[12].wcag_contrast(bg)
        );
        // Preserve dominant blue hue.
        assert!(pal.terminal.ansi[4].b > pal.terminal.ansi[4].r);
        assert!(pal.terminal.ansi[4].b > pal.terminal.ansi[4].g);
        // Sidebar working dot must also remain legible on dark_background (#0e0e0e).
        assert!(
            pal.ui
                .status_working
                .rgb()
                .wcag_contrast(pal.ui.surface_sidebar.rgb())
                >= 3.8
        );
        // Already-readable colors must not be altered.
        assert_eq!(pal.terminal.ansi[1], Rgb::new(0xd2, 0x59, 0x4b));
        assert_eq!(pal.terminal.ansi[2], Rgb::new(0xf5, 0xd9, 0x70));
        assert_eq!(pal.terminal.ansi[0], Rgb::new(0x12, 0x12, 0x12));
    }

    #[test]
    fn wcag_contrast_and_osc11_formatting() {
        let black = Rgb::new(0, 0, 0);
        let white = Rgb::new(255, 255, 255);
        assert!((black.wcag_contrast(white) - 21.0).abs() < 0.01);
        assert_eq!(black.readable_foreground(), white);
        assert_eq!(white.readable_foreground(), black);

        let bg = Rgb::new(0x12, 0x34, 0xab);
        assert_eq!(bg.to_osc11_reply(), "\x1b]11;rgb:1212/3434/abab\x1b\\");
    }

    #[test]
    fn parses_live_local_omarchy_colors_toml_if_present() {
        if let Some(dir) = ThemePalette::default_omarchy_dir()
            && dir.join("theme/colors.toml").is_file()
        {
            let pal = ThemePalette::load_from_omarchy_dir(&dir)
                .expect("live Omarchy colors.toml should parse cleanly");
            let args = pal.to_rex_set_theme_args();
            assert_eq!(args.palette.len(), 16);
            assert!(args.scheme == "dark" || args.scheme == "light");
        }
    }

    #[test]
    fn smoke_queries_live_hyprland_rounding_if_running() {
        let rounding = query_current_rounding_or_zero();
        assert!(rounding >= 0.0);
        if let Some(dir) = hyprland_socket_dir() {
            let direct = query_rounding_sync(&dir).expect("live Hyprland socket query");
            assert!((direct - rounding).abs() <= f32::EPSILON);
        }
    }

    #[tokio::test]
    async fn watcher_survives_atomic_symlink_swap() {
        let root = make_temp_dir("symlink");
        let theme_a = root.join("theme-a");
        let theme_b = root.join("theme-b");
        let current = root.join("current");
        std::fs::create_dir_all(&theme_a).expect("mkdir theme-a");
        std::fs::create_dir_all(&theme_b).expect("mkdir theme-b");
        std::fs::create_dir_all(&current).expect("mkdir current");

        std::fs::write(
            theme_a.join("colors.toml"),
            "mode = \"dark\"\nbackground = \"#111111\"\nforeground = \"#eeeeee\"\naccent = \"#ff0000\"\n",
        )
        .expect("write theme-a");
        std::fs::write(
            theme_b.join("colors.toml"),
            "mode = \"light\"\nbackground = \"#fafafa\"\nforeground = \"#111111\"\naccent = \"#0055ff\"\n",
        )
        .expect("write theme-b");

        let theme_link = current.join("theme");
        symlink(&theme_a, &theme_link).expect("initial symlink");

        let (tx, mut rx) = mpsc::channel(8);
        let mut cfg = WatcherConfig::new(current.clone());
        cfg.debounce = Duration::from_millis(30);
        let (initial, _handle) = spawn_theme_watcher(cfg, tx).expect("spawn watcher");
        assert_eq!(initial.terminal.background, Rgb::new(0x11, 0x11, 0x11));
        assert_eq!(initial.mode, AppearanceMode::Dark);

        // Perform an atomic symlink swap (symlink temp -> rename over `current/theme`).
        let tmp_link = current.join("theme.next");
        symlink(&theme_b, &tmp_link).expect("create temp symlink");
        std::fs::rename(&tmp_link, &theme_link).expect("atomic rename symlink");

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("watcher should emit within 3s")
            .expect("channel open");
        match ev {
            ThemeEvent::PaletteChanged(pal) => {
                assert_eq!(pal.mode, AppearanceMode::Light);
                assert_eq!(pal.terminal.background, Rgb::new(0xfa, 0xfa, 0xfa));
                assert_eq!(pal.ui.accent_primary.rgb(), Rgb::new(0x00, 0x55, 0xff));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Verify watches re-armed on the newly linked directory by mutating theme-b/colors.toml.
        std::fs::write(
            theme_b.join("colors.toml"),
            "mode = \"dark\"\nbackground = \"#222233\"\nforeground = \"#ffffff\"\naccent = \"#33cc99\"\n",
        )
        .expect("overwrite theme-b colors");

        let ev2 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("re-armed watcher should emit on second edit")
            .expect("channel open");
        match ev2 {
            ThemeEvent::PaletteChanged(pal) => {
                assert_eq!(pal.terminal.background, Rgb::new(0x22, 0x22, 0x33));
                assert_eq!(pal.ui.accent_primary.rgb(), Rgb::new(0x33, 0xcc, 0x99));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hyprland_mock_ipc_reloads_rounding_on_configreloaded() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let dir = make_temp_dir("hypr-mock");
        let cmd_sock = dir.join(".socket.sock");
        let ev_sock = dir.join(".socket2.sock");

        let cmd_listener = UnixListener::bind(&cmd_sock).expect("bind mock .socket.sock");
        let ev_listener = UnixListener::bind(&ev_sock).expect("bind mock .socket2.sock");

        // Mock command server responds with rounding=10.
        let cmd_task = tokio::spawn(async move {
            if let Ok((mut s, _)) = cmd_listener.accept().await {
                let mut req = [0u8; 64];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut req).await;
                let _ = s
                    .write_all(br#"{"option": "decoration:rounding", "int": 10, "set": true}"#)
                    .await;
            }
        });

        let (tx, mut rx) = mpsc::channel(4);
        let _handle = spawn_hyprland_rounding_watcher_in(dir.clone(), 0.0, tx);

        // Accept socket2 connection and push configreloaded>> event.
        let (mut ev_stream, _) = tokio::time::timeout(Duration::from_secs(2), ev_listener.accept())
            .await
            .expect("watcher should connect to socket2")
            .expect("accept socket2");
        ev_stream
            .write_all(b"workspace>>2\nconfigreloaded>>\n")
            .await
            .expect("send configreloaded");

        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("rounding update expected")
            .expect("channel open");
        assert_eq!(event, ThemeEvent::RoundingChanged(10.0));

        let _ = cmd_task.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notification_mute_rate_limit_and_sanitization() {
        let mut filter = MuteFilter::new(Duration::from_secs(3));
        let target = NotificationTarget {
            host: "local".to_owned(),
            session_id: "sess-1".to_owned(),
            block_id: "blk-1".to_owned(),
        };
        let t0 = Instant::now();
        assert!(filter.allow_and_record(&target, t0));
        // Cooldown suppresses duplicate within 3s.
        assert!(!filter.allow_and_record(&target, t0 + Duration::from_secs(1)));
        // Allowed again after 3s.
        assert!(filter.allow_and_record(&target, t0 + Duration::from_secs(4)));

        // Session mute blocks all its panes.
        assert!(filter.toggle_session("sess-1"));
        assert!(!filter.allow_and_record(&target, t0 + Duration::from_secs(10)));
        assert!(!filter.toggle_session("sess-1"));

        // Block mute blocks only that pane.
        filter.mute_block("blk-1");
        assert!(!filter.allow_and_record(&target, t0 + Duration::from_secs(15)));
        filter.unmute_block("blk-1");
        assert!(filter.allow_and_record(&target, t0 + Duration::from_secs(15)));

        // Sanitization strips BiDi overrides and control chars.
        let dirty = "Needs\x07 you\u{202E}spoof\nnow\t!";
        assert_eq!(sanitize_notification_text(dirty), "Needs youspoof now !");
    }

    #[test]
    fn discover_themes_skips_missing_colors_toml_and_prefers_user_override() {
        let root = make_temp_dir("themes");
        let user_dir = root.join("user");
        let sys_dir = root.join("sys");
        let cur_dir = root.join("current");
        std::fs::create_dir_all(user_dir.join("catppuccin")).unwrap();
        std::fs::create_dir_all(sys_dir.join("catppuccin")).unwrap();
        std::fs::create_dir_all(sys_dir.join("osaka-jade")).unwrap();
        std::fs::create_dir_all(sys_dir.join("alpine-light")).unwrap();
        std::fs::create_dir_all(cur_dir.join("theme")).unwrap();

        // User override uses light mode, system uses dark -> user must win.
        std::fs::write(
            user_dir.join("catppuccin/colors.toml"),
            "background = \"#f5f5f5\"\nforeground = \"#111111\"\n",
        )
        .unwrap();
        std::fs::write(
            sys_dir.join("catppuccin/colors.toml"),
            "background = \"#111111\"\nforeground = \"#eeeeee\"\n",
        )
        .unwrap();
        std::fs::write(
            sys_dir.join("alpine-light/colors.toml"),
            "background = \"#ffffff\"\nforeground = \"#000000\"\n",
        )
        .unwrap();
        std::fs::write(
            cur_dir.join("theme/colors.toml"),
            "background = \"#121212\"\nforeground = \"#dddddd\"\n",
        )
        .unwrap();
        // Note: sys_dir/osaka-jade intentionally has NO colors.toml!

        let list = discover_themes_in(Some(&user_dir), Some(&sys_dir), Some(&cur_dir));
        let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"omarchy-live"));
        assert!(names.contains(&"catppuccin"));
        assert!(names.contains(&"alpine-light"));
        assert!(!names.contains(&"osaka-jade"));

        let cat = list.iter().find(|t| t.name == "catppuccin").unwrap();
        assert!(cat.is_user_override());
        assert!(matches!(cat.origin(), ThemeOrigin::UserOverride { .. }));
        assert_eq!(cat.mode, AppearanceMode::Light);
        let live = list
            .iter()
            .find(|t| t.name == OMARCHY_LIVE_THEME_NAME)
            .unwrap();
        assert!(matches!(live.origin(), ThemeOrigin::Live { .. }));
        assert!(live.is_builtin());
        let alpine = list.iter().find(|t| t.name == "alpine-light").unwrap();
        assert!(matches!(alpine.origin(), ThemeOrigin::System { .. }));
        let fallback = list
            .iter()
            .find(|t| t.name == OMARCHY_DEFAULT_DARK_NAME)
            .unwrap();
        assert_eq!(fallback.origin(), &ThemeOrigin::BuiltinFallback);

        let loaded = load_theme_by_name_in(
            "catppuccin",
            Some(&user_dir),
            Some(&sys_dir),
            Some(&cur_dir),
        )
        .unwrap();
        assert_eq!(loaded.mode, AppearanceMode::Light);

        assert!(
            load_theme_by_name_in(
                "osaka-jade",
                Some(&user_dir),
                Some(&sys_dir),
                Some(&cur_dir),
            )
            .is_err()
        );
        assert!(
            load_theme_by_name_in("../escape", Some(&user_dir), Some(&sys_dir), Some(&cur_dir),)
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_theme_by_name_falls_back_to_system_when_user_override_corrupt() {
        let root = make_temp_dir("corrupt-fallback");
        let user_dir = root.join("user");
        let sys_dir = root.join("sys");
        std::fs::create_dir_all(user_dir.join("nord")).unwrap();
        std::fs::create_dir_all(sys_dir.join("nord")).unwrap();
        std::fs::create_dir_all(user_dir.join("only-broken")).unwrap();

        std::fs::write(user_dir.join("nord/colors.toml"), "NOT VALID TOML = [[[").unwrap();
        std::fs::write(
            sys_dir.join("nord/colors.toml"),
            "background = \"#2e3440\"\nforeground = \"#d8dee9\"\n",
        )
        .unwrap();
        std::fs::write(
            user_dir.join("only-broken/colors.toml"),
            "NOT VALID TOML = [[[",
        )
        .unwrap();

        let pal = load_theme_by_name_in("nord", Some(&user_dir), Some(&sys_dir), None)
            .expect("should fall back to valid system nord theme");
        assert_eq!(pal.source_name.as_deref(), Some("nord"));
        assert_eq!(pal.mode, AppearanceMode::Dark);

        assert!(
            load_theme_by_name_in("only-broken", Some(&user_dir), Some(&sys_dir), None).is_err(),
            "must still return Err when no valid candidate exists anywhere"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn theme_encapsulation_keeps_derived_accessors_in_sync() {
        let mut theme = Theme::default();
        assert!(theme.is_dark());
        assert_eq!(theme.background(), theme.palette().terminal.background);
        assert_eq!(theme.foreground(), theme.palette().terminal.foreground);
        assert_eq!(theme.accent(), theme.palette().ui.accent_primary.rgb());
        assert_eq!(theme.corner_radius(), 0);

        assert!(theme.set_rounding(11.6));
        assert_eq!(theme.rounding(), 11.6);
        assert_eq!(theme.corner_radius(), 12);
        // Non-finite and negative rounding sanitize cleanly to 0.0.
        assert!(theme.set_rounding(f32::NAN));
        assert_eq!(theme.rounding(), 0.0);
        assert_eq!(theme.corner_radius(), 0);
        assert!(!theme.set_rounding(-5.0));

        let rounded = theme.with_rounding(8.0);
        assert_eq!(rounded.corner_radius(), 8);

        let light = ThemePalette::default_light();
        assert!(theme.apply_event(ThemeEvent::PaletteChanged(light.clone())));
        assert!(!theme.is_dark());
        assert_eq!(theme.background(), light.terminal.background);
        assert_eq!(theme.foreground(), light.terminal.foreground);
        assert_eq!(theme.accent(), light.ui.accent_primary.rgb());
        // Duplicate palette event is a no-op.
        assert!(!theme.apply_event(ThemeEvent::PaletteChanged(light)));
    }

    #[test]
    fn mute_filter_bounded_lru_evicts_at_capacity() {
        let mut filter = MuteFilter::with_capacity(Duration::from_secs(60), 3);
        let t0 = Instant::now();
        let mk = |id: &str| NotificationTarget {
            host: "local".to_owned(),
            session_id: "s".to_owned(),
            block_id: id.to_owned(),
        };

        assert!(filter.allow_and_record(&mk("b1"), t0));
        assert!(filter.allow_and_record(&mk("b2"), t0 + Duration::from_secs(1)));
        assert!(filter.allow_and_record(&mk("b3"), t0 + Duration::from_secs(2)));
        assert_eq!(filter.tracked_blocks_len(), 3);

        // b4 evicts oldest LRU entry (b1), keeping size strictly bounded at 3.
        assert!(filter.allow_and_record(&mk("b4"), t0 + Duration::from_secs(3)));
        assert_eq!(filter.tracked_blocks_len(), 3);
        // b2 and b3 are still within cooldown, whereas evicted b1 is allowed again.
        assert!(!filter.allow_and_record(&mk("b2"), t0 + Duration::from_secs(4)));
        assert!(!filter.allow_and_record(&mk("b3"), t0 + Duration::from_secs(4)));
        assert!(filter.allow_and_record(&mk("b1"), t0 + Duration::from_secs(4)));
        assert_eq!(filter.tracked_blocks_len(), 3);
    }

    #[test]
    fn pending_notification_registry_handles_early_action_and_early_closed() {
        let mut reg = PendingNotificationRegistry::new();
        let target = |id: &str| NotificationTarget {
            host: "local".to_owned(),
            session_id: "s1".to_owned(),
            block_id: id.to_owned(),
        };

        // Unrelated app signals while idle do not grow the registry.
        assert!(reg.on_action_invoked(99).is_none());
        reg.on_notification_closed(100);
        assert!(reg.is_empty());

        // Fast click + immediate close before Notify returns: click is delivered, 0 zombies.
        reg.begin_send();
        assert!(reg.on_action_invoked(1).is_none());
        assert_eq!(reg.slot(1), Some(&PendingSlot::EarlyAction));
        reg.on_notification_closed(1);
        assert_eq!(reg.slot(1), Some(&PendingSlot::EarlyAction));
        let delivered = reg.register_sent(1, target("b1"));
        assert_eq!(delivered, Some(target("b1")));
        assert!(reg.is_empty());

        // Fast close before Notify returns: no click, 0 zombies.
        reg.begin_send();
        reg.on_notification_closed(2);
        assert_eq!(reg.slot(2), Some(&PendingSlot::EarlyClosed));
        assert!(reg.register_sent(2, target("b2")).is_none());
        assert!(reg.is_empty());

        // Aborted send sweeps any buffered early tombstones when no sends remain in flight.
        reg.begin_send();
        reg.on_notification_closed(77);
        assert_eq!(reg.len(), 1);
        reg.abort_send();
        assert!(reg.is_empty());
    }

    #[tokio::test]
    async fn watcher_recovers_from_dangling_symlink_target_via_bounded_retry() {
        let root = make_temp_dir("dangling-retry");
        // Separate trees mirror real Omarchy (~/.config/omarchy/themes vs ~/.local/state/omarchy/current).
        let themes_root = root.join("config/omarchy/themes");
        let theme_a = themes_root.join("theme-a");
        let theme_b = themes_root.join("theme-b");
        let current = root.join("state/omarchy/current");
        std::fs::create_dir_all(&theme_a).expect("mkdir theme-a");
        std::fs::create_dir_all(&current).expect("mkdir current");

        std::fs::write(
            theme_a.join("colors.toml"),
            "mode = \"dark\"\nbackground = \"#111111\"\nforeground = \"#eeeeee\"\n",
        )
        .expect("write theme-a");

        let theme_link = current.join("theme");
        symlink(&theme_a, &theme_link).expect("initial symlink");

        let (tx, mut rx) = mpsc::channel(8);
        let mut cfg = WatcherConfig::new(current.clone());
        cfg.debounce = Duration::from_millis(20);
        cfg.retry_base = Duration::from_millis(30);
        cfg.max_retries = 12;

        let (initial, _handle) = spawn_theme_watcher(cfg, tx).expect("spawn watcher");
        assert_eq!(initial.terminal.background, Rgb::new(0x11, 0x11, 0x11));

        // Atomically swap symlink to NOT-YET-EXISTING `theme-b` outside `current/`.
        let tmp_link = current.join("theme.next");
        symlink(&theme_b, &tmp_link).expect("dangling symlink");
        std::fs::rename(&tmp_link, &theme_link).expect("swap to dangling target");

        // Wait past debounce so the first reload sees the transient error and enters RetryWait.
        tokio::time::sleep(Duration::from_millis(55)).await;

        // Materialize `theme-b/colors.toml` outside `current/` (no inotify event on `current/`).
        std::fs::create_dir_all(&theme_b).expect("mkdir theme-b");
        std::fs::write(
            theme_b.join("colors.toml"),
            "mode = \"light\"\nbackground = \"#fafafa\"\nforeground = \"#111111\"\n",
        )
        .expect("write theme-b");

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("bounded retry should recover materialized dangling target")
            .expect("channel open");
        match ev {
            ThemeEvent::PaletteChanged(pal) => {
                assert_eq!(pal.terminal.background, Rgb::new(0xfa, 0xfa, 0xfa));
                assert_eq!(pal.mode, AppearanceMode::Light);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hyprland_reconnect_requeries_rounding_without_configreloaded() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let dir = make_temp_dir("hypr-reconnect");
        let cmd_sock = dir.join(".socket.sock");
        let ev_sock = dir.join(".socket2.sock");

        let cmd_listener = UnixListener::bind(&cmd_sock).expect("bind .socket.sock");
        let ev_listener = UnixListener::bind(&ev_sock).expect("bind .socket2.sock");
        let current_rounding = std::sync::Arc::new(AtomicI64::new(4));
        let rounding_srv = std::sync::Arc::clone(&current_rounding);

        let cmd_task = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut s, _)) = cmd_listener.accept().await {
                    let mut req = [0u8; 64];
                    let _ = tokio::io::AsyncReadExt::read(&mut s, &mut req).await;
                    let val = rounding_srv.load(Ordering::SeqCst);
                    let resp = format!(
                        r#"{{"option": "decoration:rounding", "int": {val}, "set": true}}"#
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });

        let (tx, mut rx) = mpsc::channel(8);
        let _handle = crate::hyprland::spawn_hyprland_rounding_watcher_traced(
            dir.clone(),
            4.0,
            tx,
            Duration::from_millis(30),
            std::sync::Arc::new(|_| {}),
        );

        // First connection sees rounding=4 (unchanged). Drop it immediately to simulate disconnect.
        let (ev_stream1, _) = tokio::time::timeout(Duration::from_secs(2), ev_listener.accept())
            .await
            .expect("first connect")
            .expect("accept first");
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(ev_stream1);

        // Config reloads while disconnected (rounding 4 -> 12).
        current_rounding.store(12, Ordering::SeqCst);

        // Accept reconnect and do NOT send `configreloaded>>` — reconnect itself must requery!
        let (_ev_stream2, _) = tokio::time::timeout(Duration::from_secs(2), ev_listener.accept())
            .await
            .expect("reconnect")
            .expect("accept reconnect");

        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("reconnect must re-query rounding")
            .expect("channel open");
        assert_eq!(ev, ThemeEvent::RoundingChanged(12.0));

        cmd_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn invoke_everystate_conform(
        spec_rel: &str,
        lines: &[serde_json::Value],
    ) -> (std::process::Output, String) {
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");
        let spec_path = workspace_root.join(spec_rel);
        assert!(
            spec_path.is_file(),
            "missing TLA+ spec at {}",
            spec_path.display()
        );

        let dir = make_temp_dir("conform");
        let trace_path = dir.join("trace.jsonl");
        let mut body = String::new();
        for line in lines {
            body.push_str(&line.to_string());
            body.push('\n');
        }
        std::fs::write(&trace_path, &body).expect("write jsonl trace");

        let output = std::process::Command::new("npx")
            .args(["-y", "everystate", "conform", "-trace"])
            .arg(&trace_path)
            .arg(&spec_path)
            .output()
            .expect("invoke npx -y everystate conform");
        let _ = std::fs::remove_dir_all(&dir);
        (output, body)
    }

    fn run_everystate_conform(spec_rel: &str, lines: &[serde_json::Value]) {
        let (output, body) = invoke_everystate_conform(spec_rel, lines);
        assert!(
            output.status.success(),
            "everystate conform failed (exit {:?}) for {spec_rel}\nstdout:\n{}\nstderr:\n{}\ntrace:\n{body}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    fn assert_everystate_conform_rejected(spec_rel: &str, lines: &[serde_json::Value]) {
        let (output, body) = invoke_everystate_conform(spec_rel, lines);
        assert!(
            !output.status.success(),
            "everystate conform unexpectedly ACCEPTED invalid trace for {spec_rel}\nstdout:\n{}\ntrace:\n{body}",
            String::from_utf8_lossy(&output.stdout),
        );
    }

    #[tokio::test]
    async fn everystate_conform_theme_watcher_and_hyprland() {
        use crate::hyprland::{HyprlandTraceEvent, spawn_hyprland_rounding_watcher_traced};
        use crate::watcher::{WatcherTraceEvent, spawn_theme_watcher_traced};
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let root = make_temp_dir("conform-tw");
        // Separate trees mirror real Omarchy (~/.config/omarchy/themes vs ~/.local/state/omarchy/current)
        // so materializing `theme-v2` produces zero inotify events on `current` or its parent.
        let themes_root = root.join("config/omarchy/themes");
        let theme_v1 = themes_root.join("theme-v1");
        let theme_v2 = themes_root.join("theme-v2");
        let current = root.join("state/omarchy/current");
        std::fs::create_dir_all(&theme_v1).expect("mkdir v1");
        std::fs::create_dir_all(&current).expect("mkdir current");

        let v2_bg = Rgb::new(0x22, 0x22, 0x22);
        std::fs::write(
            theme_v1.join("colors.toml"),
            "mode = \"dark\"\nbackground = \"#111111\"\nforeground = \"#eeeeee\"\n",
        )
        .expect("write v1");
        symlink(&theme_v1, current.join("theme")).expect("link v1");

        let palette_ver = move |pal: &ThemePalette| -> u64 {
            if pal.terminal.background == v2_bg {
                2
            } else {
                1
            }
        };

        let trace: Arc<Mutex<Vec<serde_json::Value>>> =
            Arc::new(Mutex::new(vec![serde_json::json!({
                "state": {
                    "diskState": "Valid",
                    "diskVer": 1,
                    "pendingVer": 0,
                    "watchesArmed": false,
                    "rawNotified": false,
                    "watcherPhase": "Init",
                    "lastPalette": 0,
                    "emittedPalette": 0,
                    "hyprRounding": 1,
                    "hyprConnected": false,
                    "hyprReloadQueued": false,
                    "emittedRounding": 1
                }
            })]));

        let retry_entered = Arc::new(tokio::sync::Notify::new());
        let trace_w = Arc::clone(&trace);
        let retry_notify = Arc::clone(&retry_entered);

        let (tx, mut rx) = mpsc::channel(16);
        let mut cfg = WatcherConfig::new(current.clone());
        cfg.debounce = Duration::from_millis(25);
        cfg.retry_base = Duration::from_millis(120);
        cfg.max_retries = 10;

        let (_initial, mut w_handle) = spawn_theme_watcher_traced(
            cfg,
            tx.clone(),
            Arc::new(move |ev| {
                let mut log = trace_w.lock().expect("trace lock");
                match ev {
                    WatcherTraceEvent::StartupArmFirst => {
                        log.push(serde_json::json!({
                            "action": "StartupArmFirst",
                            "state": {
                                "watchesArmed": true,
                                "watcherPhase": "ArmedInit"
                            }
                        }));
                    }
                    WatcherTraceEvent::StartupLoadAfterArm {
                        ok, phase, palette, ..
                    } => {
                        let ver = palette_ver(&palette);
                        assert!(ok);
                        log.push(serde_json::json!({
                            "action": "StartupLoadAfterArm",
                            "state": {
                                "watcherPhase": phase,
                                "lastPalette": ver,
                                "emittedPalette": ver
                            }
                        }));
                    }
                    WatcherTraceEvent::DebounceStart => {
                        log.push(serde_json::json!({
                            "action": "DebounceStart",
                            "state": {
                                "rawNotified": false,
                                "watcherPhase": "Debouncing"
                            }
                        }));
                    }
                    WatcherTraceEvent::DebounceExpire => {
                        log.push(serde_json::json!({
                            "action": "DebounceExpire",
                            "state": {
                                "watcherPhase": "Reloading"
                            }
                        }));
                    }
                    WatcherTraceEvent::ReloadAndEmit {
                        ok, phase, palette, ..
                    } => {
                        let ver = palette_ver(&palette);
                        log.push(serde_json::json!({
                            "action": "ReloadAndEmit",
                            "state": {
                                "watcherPhase": phase,
                                "lastPalette": ver,
                                "emittedPalette": ver
                            }
                        }));
                        if !ok {
                            retry_notify.notify_one();
                        }
                    }
                    WatcherTraceEvent::RetryReload => {
                        log.push(serde_json::json!({
                            "action": "RetryReload",
                            "state": {
                                "watcherPhase": "Reloading"
                            }
                        }));
                    }
                }
            }),
        )
        .expect("spawn traced watcher");

        // Swap symlink to dangling target `theme-v2` and log external filesystem step.
        {
            let mut log = trace.lock().expect("trace lock");
            log.push(serde_json::json!({
                "action": "FsSwapToDanglingTarget",
                "state": {
                    "diskState": "DanglingTarget",
                    "pendingVer": 2,
                    "rawNotified": true
                }
            }));
        }
        let tmp_link = current.join("theme.next");
        symlink(&theme_v2, &tmp_link).expect("link dangling v2");
        std::fs::rename(&tmp_link, current.join("theme")).expect("swap to dangling v2");

        // Wait for the real watcher to hit transient reload error and enter RetryWait.
        tokio::time::timeout(Duration::from_secs(2), retry_entered.notified())
            .await
            .expect("watcher should enter RetryWait");

        // Materialize v2 outside `current/` and record FsMaterializeTarget before next retry.
        std::fs::create_dir_all(&theme_v2).expect("mkdir v2");
        std::fs::write(
            theme_v2.join("colors.toml"),
            "mode = \"dark\"\nbackground = \"#222222\"\nforeground = \"#eeeeee\"\n",
        )
        .expect("write v2");
        {
            let mut log = trace.lock().expect("trace lock");
            log.push(serde_json::json!({
                "action": "FsMaterializeTarget",
                "state": {
                    "diskState": "Valid",
                    "diskVer": 2,
                    "pendingVer": 0
                }
            }));
        }

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("watcher recovers v2")
            .expect("channel open");
        assert!(matches!(ev, ThemeEvent::PaletteChanged(p) if p.terminal.background == v2_bg));
        w_handle.shutdown();

        // Exercise real Hyprland IPC connect -> disconnect -> reload while disconnected -> reconnect.
        let hypr_dir = make_temp_dir("conform-hypr");
        let cmd_listener = UnixListener::bind(hypr_dir.join(".socket.sock")).expect("bind cmd");
        let ev_listener = UnixListener::bind(hypr_dir.join(".socket2.sock")).expect("bind ev");
        let hypr_val = Arc::new(AtomicI64::new(1));
        let hypr_val_srv = Arc::clone(&hypr_val);
        let cmd_task = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut s, _)) = cmd_listener.accept().await {
                    let mut req = [0u8; 64];
                    let _ = tokio::io::AsyncReadExt::read(&mut s, &mut req).await;
                    let v = hypr_val_srv.load(Ordering::SeqCst);
                    let resp =
                        format!(r#"{{"option": "decoration:rounding", "int": {v}, "set": true}}"#);
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        });

        let connected_n = Arc::new(tokio::sync::Notify::new());
        let disconnected_n = Arc::new(tokio::sync::Notify::new());
        let trace_h = Arc::clone(&trace);
        let conn_n = Arc::clone(&connected_n);
        let disc_n = Arc::clone(&disconnected_n);

        let mut h_handle = spawn_hyprland_rounding_watcher_traced(
            hypr_dir.clone(),
            1.0,
            tx,
            Duration::from_millis(100),
            Arc::new(move |ev| {
                let mut log = trace_h.lock().expect("trace lock");
                match ev {
                    HyprlandTraceEvent::Connect { emitted_rounding } => {
                        log.push(serde_json::json!({
                            "action": "HyprConnect",
                            "state": {
                                "hyprConnected": true,
                                "emittedRounding": emitted_rounding.round() as i64
                            }
                        }));
                        conn_n.notify_one();
                    }
                    HyprlandTraceEvent::Disconnect => {
                        log.push(serde_json::json!({
                            "action": "HyprDisconnect",
                            "state": {
                                "hyprConnected": false,
                                "hyprReloadQueued": false
                            }
                        }));
                        disc_n.notify_one();
                    }
                    HyprlandTraceEvent::HandleReloadEvent { emitted_rounding } => {
                        log.push(serde_json::json!({
                            "action": "HyprHandleReloadEvent",
                            "state": {
                                "hyprConnected": true,
                                "hyprReloadQueued": false,
                                "emittedRounding": emitted_rounding.round() as i64
                            }
                        }));
                    }
                }
            }),
        );

        let (ev_stream1, _) = tokio::time::timeout(Duration::from_secs(2), ev_listener.accept())
            .await
            .expect("first hypr connect")
            .expect("accept1");
        tokio::time::timeout(Duration::from_secs(2), connected_n.notified())
            .await
            .expect("HyprConnect logged");

        // Disconnect and wait until HyprDisconnect is recorded before mutating rounding.
        drop(ev_stream1);
        tokio::time::timeout(Duration::from_secs(2), disconnected_n.notified())
            .await
            .expect("HyprDisconnect logged");

        hypr_val.store(2, Ordering::SeqCst);
        {
            let mut log = trace.lock().expect("trace lock");
            log.push(serde_json::json!({
                "action": "HyprConfigReload",
                "state": {
                    "hyprRounding": 2,
                    "hyprReloadQueued": false
                }
            }));
        }

        let (_ev_stream2, _) = tokio::time::timeout(Duration::from_secs(2), ev_listener.accept())
            .await
            .expect("second hypr connect")
            .expect("accept2");
        let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("reconnect rounding event")
            .expect("channel open");
        assert_eq!(ev2, ThemeEvent::RoundingChanged(2.0));
        tokio::time::timeout(Duration::from_secs(2), connected_n.notified())
            .await
            .expect("second HyprConnect logged");

        h_handle.shutdown();
        cmd_task.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&hypr_dir);

        let recorded = trace.lock().expect("trace lock").clone();
        run_everystate_conform("formal/app/ThemeWatcher.tla", &recorded);

        // Negative conformance checks: verify TLA+ rejects the old buggy transitions!
        let bad_load_before_arm = vec![
            serde_json::json!({ "state": { "watcherPhase": "Init", "watchesArmed": false } }),
            serde_json::json!({
                "action": "StartupLoadFirst",
                "state": { "watcherPhase": "LoadedInit", "watchesArmed": false }
            }),
        ];
        assert_everystate_conform_rejected("formal/app/ThemeWatcher.tla", &bad_load_before_arm);

        let bad_stale_reconnect = vec![
            serde_json::json!({
                "state": { "hyprConnected": false, "hyprRounding": 1, "emittedRounding": 1 }
            }),
            serde_json::json!({
                "action": "HyprConfigReload",
                "state": { "hyprConnected": false, "hyprRounding": 2, "emittedRounding": 1 }
            }),
            serde_json::json!({
                "action": "HyprConnect",
                "state": { "hyprConnected": true, "hyprRounding": 2, "emittedRounding": 1 }
            }),
        ];
        assert_everystate_conform_rejected("formal/app/ThemeWatcher.tla", &bad_stale_reconnect);
    }

    #[test]
    fn everystate_conform_desktop_notifier() {
        let target = |id: u32| NotificationTarget {
            host: "local".to_owned(),
            session_id: "s1".to_owned(),
            block_id: format!("b{id}"),
        };

        let early_str = |reg: &PendingNotificationRegistry, id: u32| -> &'static str {
            match reg.slot(id) {
                Some(PendingSlot::EarlyAction) => "EarlyAction",
                Some(PendingSlot::EarlyClosed) => "EarlyClosed",
                _ => "None",
            }
        };

        // Trace 1: both early-signal races (early ActionInvoked on id=1, early NotificationClosed on id=2).
        let mut reg = PendingNotificationRegistry::new();
        let mut delivered: Vec<u32> = Vec::new();
        let snapshot = |reg: &PendingNotificationRegistry, delivered: &[u32]| {
            serde_json::json!({
                "pendingMap": reg.open_ids(),
                "earlySignals": {
                    "1": early_str(reg, 1),
                    "2": early_str(reg, 2)
                },
                "clickDelivered": delivered,
                "clickDropped": false,
                "zombieLeaked": false
            })
        };

        let mut trace1 = vec![serde_json::json!({
            "state": {
                "nextId": 1,
                "pendingMap": [],
                "earlySignals": { "1": "None", "2": "None" },
                "clickDelivered": [],
                "clickDropped": false,
                "zombieLeaked": false
            }
        })];

        reg.begin_send();
        trace1.push(serde_json::json!({
            "action": "SendCallDbus",
            "state": snapshot(&reg, &delivered)
        }));

        if reg.on_action_invoked(1).is_some() {
            delivered.push(1);
        }
        trace1.push(serde_json::json!({
            "action": "ListenerAction",
            "params": [1],
            "state": snapshot(&reg, &delivered)
        }));

        if reg.register_sent(1, target(1)).is_some() {
            delivered.push(1);
        }
        trace1.push(serde_json::json!({
            "action": "SendInsertPending",
            "params": [1],
            "state": snapshot(&reg, &delivered)
        }));

        reg.begin_send();
        trace1.push(serde_json::json!({
            "action": "SendCallDbus",
            "state": snapshot(&reg, &delivered)
        }));

        reg.on_notification_closed(2);
        trace1.push(serde_json::json!({
            "action": "ListenerClosed",
            "params": [2],
            "state": snapshot(&reg, &delivered)
        }));

        if reg.register_sent(2, target(2)).is_some() {
            delivered.push(2);
        }
        trace1.push(serde_json::json!({
            "action": "SendInsertPending",
            "params": [2],
            "state": snapshot(&reg, &delivered)
        }));

        assert_eq!(delivered, vec![1]);
        assert!(reg.is_empty());
        run_everystate_conform("formal/app/DesktopNotifier.tla", &trace1);

        // Trace 2: concurrent in-flight sends with mixed normal + early completion.
        let mut reg2 = PendingNotificationRegistry::new();
        let mut delivered2: Vec<u32> = Vec::new();
        let mut trace2 = vec![serde_json::json!({
            "state": {
                "nextId": 1,
                "pendingMap": [],
                "earlySignals": { "1": "None", "2": "None" },
                "clickDelivered": [],
                "clickDropped": false,
                "zombieLeaked": false
            }
        })];

        reg2.begin_send();
        trace2.push(
            serde_json::json!({ "action": "SendCallDbus", "state": snapshot(&reg2, &delivered2) }),
        );
        reg2.begin_send();
        trace2.push(
            serde_json::json!({ "action": "SendCallDbus", "state": snapshot(&reg2, &delivered2) }),
        );

        if reg2.register_sent(1, target(1)).is_some() {
            delivered2.push(1);
        }
        trace2.push(serde_json::json!({ "action": "SendInsertPending", "params": [1], "state": snapshot(&reg2, &delivered2) }));

        if reg2.on_action_invoked(2).is_some() {
            delivered2.push(2);
        }
        trace2.push(serde_json::json!({ "action": "ListenerAction", "params": [2], "state": snapshot(&reg2, &delivered2) }));

        reg2.on_notification_closed(1);
        trace2.push(serde_json::json!({ "action": "ListenerClosed", "params": [1], "state": snapshot(&reg2, &delivered2) }));

        if reg2.register_sent(2, target(2)).is_some() {
            delivered2.push(2);
        }
        trace2.push(serde_json::json!({ "action": "SendInsertPending", "params": [2], "state": snapshot(&reg2, &delivered2) }));

        assert_eq!(delivered2, vec![2]);
        assert!(reg2.is_empty());
        run_everystate_conform("formal/app/DesktopNotifier.tla", &trace2);

        // Negative conformance checks: verify TLA+ rejects dropped clicks and zombie leaks!
        let bad_dropped_click = vec![
            serde_json::json!({
                "state": {
                    "nextId": 1,
                    "pendingMap": [],
                    "earlySignals": { "1": "None", "2": "None" },
                    "clickDelivered": [],
                    "clickDropped": false,
                    "zombieLeaked": false
                }
            }),
            serde_json::json!({ "action": "SendCallDbus", "state": { "nextId": 2 } }),
            serde_json::json!({
                "action": "ListenerAction",
                "params": [1],
                "state": {
                    "earlySignals": { "1": "None", "2": "None" },
                    "clickDropped": true
                }
            }),
        ];
        assert_everystate_conform_rejected("formal/app/DesktopNotifier.tla", &bad_dropped_click);

        let bad_zombie_leak = vec![
            serde_json::json!({
                "state": {
                    "nextId": 1,
                    "pendingMap": [],
                    "earlySignals": { "1": "None", "2": "None" },
                    "clickDelivered": [],
                    "clickDropped": false,
                    "zombieLeaked": false
                }
            }),
            serde_json::json!({ "action": "SendCallDbus", "state": { "nextId": 2 } }),
            serde_json::json!({
                "action": "ListenerClosed",
                "params": [1],
                "state": { "earlySignals": { "1": "EarlyClosed", "2": "None" } }
            }),
            serde_json::json!({
                "action": "SendInsertPending",
                "params": [1],
                "state": { "pendingMap": [1], "zombieLeaked": true }
            }),
        ];
        assert_everystate_conform_rejected("formal/app/DesktopNotifier.tla", &bad_zombie_leak);
    }
}
