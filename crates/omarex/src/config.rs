//! Persistent user configuration stored atomically at `~/.config/omarex/settings.json`.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use omarchy_theme::MaterialStyle;
use serde::{Deserialize, Serialize};

/// Sidebar / tab-strip docking position (all 4 Rex toolbar layouts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarPosition {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

/// Sidebar / toolbar reveal behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarBehavior {
    #[default]
    Always,
    OnHover,
    Hidden,
}

/// Pane chrome spacing density.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutDensity {
    /// Inset rounded pane cards (`8px` gap/padding, synced with Hyprland `decoration:rounding`).
    #[default]
    Comfortable,
    /// Edge-to-edge zero-padding panes (`0px` radius/inset).
    Compact,
}

/// Persistent pane header visibility mode (`always`, `on_hover`, `hidden`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedPaneHeaderMode {
    #[default]
    Always,
    OnHover,
    Hidden,
}

/// Window surface material mode.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowMaterial {
    /// Fully opaque surfaces (default on Omarchy for direct scanout & crisp contrast).
    #[default]
    Classic,
    /// ARGB translucent surfaces for Hyprland Kawase blur (`o.transparent_window("omarex")`).
    Translucent {
        #[serde(default = "default_translucent_alpha")]
        alpha: f32,
    },
}

fn default_translucent_alpha() -> f32 {
    0.90
}

fn default_true() -> bool {
    true
}

impl WindowMaterial {
    pub fn to_theme_material(self) -> MaterialStyle {
        match self {
            Self::Classic => MaterialStyle::Classic,
            Self::Translucent { alpha } => MaterialStyle::Translucent {
                alpha: if alpha.is_finite() {
                    alpha.clamp(0.5, 1.0)
                } else {
                    default_translucent_alpha()
                },
            },
        }
    }
}

/// Saved remote Rex server entry (in addition to local default socket & server `hosts.list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    pub id: String,
    pub label: String,
    pub endpoint: String,
    #[serde(default)]
    pub auto_connect: bool,
}

/// Explicit theme selection mode replacing the implicit `None | Some("") | Some("omarchy-live")`
/// string sentinel convention.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ThemeSelection {
    /// Follow the live Omarchy system theme (`~/.config/omarchy/current/theme/`).
    #[default]
    FollowLive,
    /// Pin a specific built-in or installed Omarchy theme by name.
    Pinned(String),
}

impl ThemeSelection {
    /// Normalizes a raw optional theme name from config JSON or UI into an explicit variant.
    pub fn from_name(raw: Option<&str>) -> Self {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::FollowLive;
        };
        if trimmed == omarchy_theme::OMARCHY_LIVE_THEME_NAME {
            Self::FollowLive
        } else {
            Self::Pinned(trimmed.to_owned())
        }
    }

    /// Returns the pinned theme name if explicitly pinned, or `None` when following live Omarchy.
    pub fn pinned_name(&self) -> Option<&str> {
        match self {
            Self::FollowLive => None,
            Self::Pinned(name) => Some(name.as_str()),
        }
    }

    /// Returns `true` when the user pinned a static theme and live watcher updates should be ignored.
    pub fn is_pinned(&self) -> bool {
        matches!(self, Self::Pinned(_))
    }

    /// Wire representation for `settings.json` (`None` for live tracking, `Some(name)` for pinned).
    pub fn to_wire_name(&self) -> Option<String> {
        self.pinned_name().map(str::to_owned)
    }

    fn sanitize(&mut self) {
        *self = Self::from_name(self.pinned_name());
    }
}

/// Coupled `(host_id, session_id)` reference to the last active session.
///
/// Storing a single `Option<SavedSessionRef>` makes half-populated `(Some(host), None)` or
/// `(None, Some(session))` states unrepresentable at compile time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionRef {
    pub host_id: String,
    pub session_id: String,
}

impl SavedSessionRef {
    /// Constructs a validated reference when both `host_id` and `session_id` are non-empty.
    pub fn new(host_id: impl Into<String>, session_id: impl Into<String>) -> Option<Self> {
        let host_id = host_id.into();
        let session_id = session_id.into();
        if host_id.trim().is_empty() || session_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            host_id,
            session_id,
        })
    }
}

/// On-disk JSON wire schema preserving 100% backwards compatibility with existing `settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct UserSettingsWire {
    sidebar_position: SidebarPosition,
    sidebar_behavior: SidebarBehavior,
    sidebar_width_px: f32,
    density: LayoutDensity,
    pane_header_mode: SavedPaneHeaderMode,
    highlight_active_border: bool,
    fade_inactive_panes: bool,
    adaptive_rounding: bool,
    #[serde(default = "default_true")]
    program_color_header: bool,
    #[serde(default)]
    theme_name: Option<String>,
    #[serde(default = "default_true")]
    chime_enabled: bool,
    #[serde(default = "default_true")]
    desktop_notifications: bool,
    material: WindowMaterial,
    font_family: String,
    font_size_pt: f32,
    warm_session_cache_limit: usize,
    remap_ctrl_cmd_to_ctrl_alt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_key_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    quick_preview_command: Vec<String>,
    saved_hosts: Vec<SavedHost>,
    collapsed_sessions: BTreeSet<String>,
    muted_sessions: BTreeSet<String>,
    muted_blocks: BTreeSet<String>,
    last_host_id: Option<String>,
    last_session_id: Option<String>,
}

impl Default for UserSettingsWire {
    fn default() -> Self {
        UserSettings::default().into()
    }
}

/// Persistent user settings for `omarex`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "UserSettingsWire", into = "UserSettingsWire")]
pub struct UserSettings {
    /// Toolbar / sidebar dock edge (`left` default for `tr3x`).
    pub sidebar_position: SidebarPosition,
    /// Sidebar visibility mode (`always`, `on_hover`, `hidden`).
    pub sidebar_behavior: SidebarBehavior,
    /// Sidebar width in logical pixels (clamped `180..=380`).
    pub sidebar_width_px: f32,
    /// Pane spacing density (`comfortable` vs `compact`).
    pub density: LayoutDensity,
    /// Pane header visibility (`always`, `on_hover`, `hidden`).
    pub pane_header_mode: SavedPaneHeaderMode,
    /// Highlight the focused pane's card border with the active theme accent.
    pub highlight_active_border: bool,
    /// Subtly dim unfocused panes in split layouts.
    pub fade_inactive_panes: bool,
    /// Adapt corner rounding to Hyprland's live `decoration:rounding`.
    pub adaptive_rounding: bool,
    /// Tint the pane header with sampled fullscreen TUI program background colors.
    pub program_color_header: bool,
    /// Explicit live-tracking vs pinned Omarchy/built-in theme selection.
    pub theme_selection: ThemeSelection,
    /// Subtle PipeWire micro-chimes on OSC 7501 `Blocked`/`Done` transitions.
    pub chime_enabled: bool,
    /// Desktop notifications for unfocused OSC 7501 / OSC 9/777 events.
    pub desktop_notifications: bool,
    /// Surface material (`classic` vs `translucent`).
    pub material: WindowMaterial,
    /// Terminal font family (defaults to Omarchy's `JetBrainsMono Nerd Font`).
    pub font_family: String,
    /// Terminal font size in pt (clamped `7.0..=36.0`).
    pub font_size_pt: f32,
    /// Maximum number of recently visited sessions kept warm in the LRU stream cache.
    pub warm_session_cache_limit: usize,
    /// Auto-alias `tr3x.lua`'s `ctrl+cmd+*` chords to Hyprland-conflict-free `Ctrl+Alt+*`.
    pub remap_ctrl_cmd_to_ctrl_alt: bool,
    /// Key mode from `init.lua` to enter once at startup (e.g. a navigation mode), so the
    /// window starts with that mode's keys instead of typing into the terminal.
    pub initial_key_mode: Option<String>,
    /// Optional command argv (`[program, arg...]`) used to open terminal links and files
    /// in an external floating quick-preview window instead of the built-in viewer / OS default.
    pub quick_preview_command: Vec<String>,
    /// Manually saved remote hosts (`https://*.ts.net`, `ssh://...`, `host:port`).
    pub saved_hosts: Vec<SavedHost>,
    /// Session IDs collapsed in the sidebar (`"<host_id>/<session_id>"`).
    pub collapsed_sessions: BTreeSet<String>,
    /// Session IDs with desktop/bell notifications muted (`"<host_id>/<session_id>"`).
    pub muted_sessions: BTreeSet<String>,
    /// Block IDs with desktop/bell notifications muted (`"<host_id>/<block_id>"`).
    pub muted_blocks: BTreeSet<String>,
    /// Last active `(host_id, session_id)` to pass as `preferred_session_id` on startup.
    pub last_session: Option<SavedSessionRef>,
}

impl From<UserSettingsWire> for UserSettings {
    fn from(wire: UserSettingsWire) -> Self {
        let last_session = match (wire.last_host_id, wire.last_session_id) {
            (Some(host_id), Some(session_id)) => SavedSessionRef::new(host_id, session_id),
            _ => None,
        };
        Self {
            sidebar_position: wire.sidebar_position,
            sidebar_behavior: wire.sidebar_behavior,
            sidebar_width_px: wire.sidebar_width_px,
            density: wire.density,
            pane_header_mode: wire.pane_header_mode,
            highlight_active_border: wire.highlight_active_border,
            fade_inactive_panes: wire.fade_inactive_panes,
            adaptive_rounding: wire.adaptive_rounding,
            program_color_header: wire.program_color_header,
            theme_selection: ThemeSelection::from_name(wire.theme_name.as_deref()),
            chime_enabled: wire.chime_enabled,
            desktop_notifications: wire.desktop_notifications,
            material: wire.material,
            font_family: wire.font_family,
            font_size_pt: wire.font_size_pt,
            warm_session_cache_limit: wire.warm_session_cache_limit,
            remap_ctrl_cmd_to_ctrl_alt: wire.remap_ctrl_cmd_to_ctrl_alt,
            initial_key_mode: wire.initial_key_mode.filter(|m| !m.trim().is_empty()),
            quick_preview_command: if wire
                .quick_preview_command
                .first()
                .is_some_and(|program| !program.trim().is_empty())
            {
                wire.quick_preview_command
            } else {
                Vec::new()
            },
            saved_hosts: wire.saved_hosts,
            collapsed_sessions: wire.collapsed_sessions,
            muted_sessions: wire.muted_sessions,
            muted_blocks: wire.muted_blocks,
            last_session,
        }
    }
}

impl From<UserSettings> for UserSettingsWire {
    fn from(s: UserSettings) -> Self {
        let (last_host_id, last_session_id) = match s.last_session {
            Some(saved) => (Some(saved.host_id), Some(saved.session_id)),
            None => (None, None),
        };
        Self {
            sidebar_position: s.sidebar_position,
            sidebar_behavior: s.sidebar_behavior,
            sidebar_width_px: s.sidebar_width_px,
            density: s.density,
            pane_header_mode: s.pane_header_mode,
            highlight_active_border: s.highlight_active_border,
            fade_inactive_panes: s.fade_inactive_panes,
            adaptive_rounding: s.adaptive_rounding,
            program_color_header: s.program_color_header,
            theme_name: s.theme_selection.to_wire_name(),
            chime_enabled: s.chime_enabled,
            desktop_notifications: s.desktop_notifications,
            material: s.material,
            font_family: s.font_family,
            font_size_pt: s.font_size_pt,
            warm_session_cache_limit: s.warm_session_cache_limit,
            remap_ctrl_cmd_to_ctrl_alt: s.remap_ctrl_cmd_to_ctrl_alt,
            initial_key_mode: s.initial_key_mode,
            quick_preview_command: s.quick_preview_command,
            saved_hosts: s.saved_hosts,
            collapsed_sessions: s.collapsed_sessions,
            muted_sessions: s.muted_sessions,
            muted_blocks: s.muted_blocks,
            last_host_id,
            last_session_id,
        }
    }
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            sidebar_position: SidebarPosition::Left,
            sidebar_behavior: SidebarBehavior::Always,
            sidebar_width_px: 248.0,
            density: LayoutDensity::Comfortable,
            pane_header_mode: SavedPaneHeaderMode::Always,
            highlight_active_border: true,
            fade_inactive_panes: false,
            adaptive_rounding: true,
            program_color_header: true,
            theme_selection: ThemeSelection::FollowLive,
            chime_enabled: true,
            desktop_notifications: true,
            material: WindowMaterial::Classic,
            font_family: "JetBrainsMono Nerd Font".to_owned(),
            font_size_pt: 11.0,
            warm_session_cache_limit: 4,
            remap_ctrl_cmd_to_ctrl_alt: true,
            initial_key_mode: None,
            quick_preview_command: Vec::new(),
            saved_hosts: Vec::new(),
            collapsed_sessions: BTreeSet::new(),
            muted_sessions: BTreeSet::new(),
            muted_blocks: BTreeSet::new(),
            last_session: None,
        }
    }
}

impl UserSettings {
    /// Default config file path: `~/.config/omarex/settings.json`.
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from(".config"))
            .join("omarex")
            .join("settings.json")
    }

    /// Clamps numeric settings to safe runtime bounds.
    pub fn sanitize(&mut self) {
        self.sidebar_width_px = if self.sidebar_width_px.is_finite() {
            self.sidebar_width_px.clamp(180.0, 380.0)
        } else {
            248.0
        };
        self.font_size_pt = if self.font_size_pt.is_finite() {
            self.font_size_pt.clamp(7.0, 36.0)
        } else {
            11.0
        };
        self.warm_session_cache_limit = self.warm_session_cache_limit.clamp(1, 16);
        if let WindowMaterial::Translucent { alpha } = &mut self.material {
            *alpha = if alpha.is_finite() {
                alpha.clamp(0.5, 1.0)
            } else {
                default_translucent_alpha()
            };
        }
        if self.font_family.trim().is_empty() {
            self.font_family = "JetBrainsMono Nerd Font".to_owned();
        }
        self.theme_selection.sanitize();
        if let Some(saved) = &self.last_session
            && (saved.host_id.trim().is_empty() || saved.session_id.trim().is_empty())
        {
            self.last_session = None;
        }
    }

    /// Loads settings from `path`, falling back cleanly to defaults if the file does not exist.
    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let mut settings: Self = serde_json::from_str(&raw)
                    .with_context(|| format!("failed to parse {}", path.display()))?;
                settings.sanitize();
                Ok(settings)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Loads from `~/.config/omarex/settings.json`, logging and returning defaults on parse failure.
    pub fn load_or_default() -> Self {
        let path = Self::default_path();
        match Self::load_from(&path) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "using default settings");
                Self::default()
            }
        }
    }

    /// Atomically persists settings via temp-file + `sync_all()` + `rename()` so crashes or
    /// concurrent reads never observe a truncated JSON file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let mut sanitized = self.clone();
        sanitized.sanitize();

        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("settings path has no parent: {}", path.display()))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;

        static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("settings.json");
        let tmp_path = parent.join(format!(
            ".{file_name}.{}.{nanos}.{seq}.tmp",
            std::process::id()
        ));

        let payload = serde_json::to_vec_pretty(&sanitized)?;
        {
            let mut f = std::fs::File::create(&tmp_path)
                .with_context(|| format!("failed to create {}", tmp_path.display()))?;
            f.write_all(&payload)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
        }

        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed to atomically replace {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            });
        }
        Ok(())
    }

    /// Persist sidebar collapse state for `(host_id, session_id)`.
    pub fn set_session_collapsed(&mut self, host_id: &str, session_id: &str, collapsed: bool) {
        let key = format!("{host_id}/{session_id}");
        if collapsed {
            self.collapsed_sessions.insert(key);
        } else {
            self.collapsed_sessions.remove(&key);
        }
    }

    /// Toggle notification mute for `(host_id, session_id)`. Returns `true` if now muted.
    pub fn toggle_mute_session(&mut self, host_id: &str, session_id: &str) -> bool {
        let key = format!("{host_id}/{session_id}");
        if !self.muted_sessions.remove(&key) {
            self.muted_sessions.insert(key);
            true
        } else {
            false
        }
    }

    /// Sets notification mute state explicitly for `(host_id, session_id)`.
    pub fn set_session_muted(&mut self, host_id: &str, session_id: &str, muted: bool) {
        let key = format!("{host_id}/{session_id}");
        if muted {
            self.muted_sessions.insert(key);
        } else {
            self.muted_sessions.remove(&key);
        }
    }

    /// Returns whether the entire session `(host_id, session_id)` is muted.
    pub fn is_session_muted(&self, host_id: &str, session_id: &str) -> bool {
        self.muted_sessions
            .contains(&format!("{host_id}/{session_id}"))
    }

    /// Toggle notification mute for `(host_id, block_id)`. Returns `true` if now muted.
    pub fn toggle_mute_block(&mut self, host_id: &str, block_id: &str) -> bool {
        let key = format!("{host_id}/{block_id}");
        if !self.muted_blocks.remove(&key) {
            self.muted_blocks.insert(key);
            true
        } else {
            false
        }
    }

    /// Sets notification mute state explicitly for `(host_id, block_id)`.
    pub fn set_block_muted(&mut self, host_id: &str, block_id: &str, muted: bool) {
        let key = format!("{host_id}/{block_id}");
        if muted {
            self.muted_blocks.insert(key);
        } else {
            self.muted_blocks.remove(&key);
        }
    }

    pub fn is_muted(&self, host_id: &str, session_id: &str, block_id: &str) -> bool {
        self.is_session_muted(host_id, session_id)
            || self.muted_blocks.contains(&format!("{host_id}/{block_id}"))
    }

    pub fn increase_font(&mut self) -> f32 {
        let base = if self.font_size_pt.is_finite() {
            self.font_size_pt
        } else {
            11.0
        };
        self.font_size_pt = (base + 1.0).clamp(7.0, 36.0);
        self.font_size_pt
    }

    pub fn decrease_font(&mut self) -> f32 {
        let base = if self.font_size_pt.is_finite() {
            self.font_size_pt
        } else {
            11.0
        };
        self.font_size_pt = (base - 1.0).clamp(7.0, 36.0);
        self.font_size_pt
    }

    pub fn reset_font(&mut self) -> f32 {
        self.font_size_pt = 11.0;
        self.font_size_pt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_settings_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("omarex-cfg-{tag}-{}-{nanos}", std::process::id()))
            .join("settings.json")
    }

    #[test]
    fn atomic_save_and_load_round_trip_and_sanitizes() {
        let path = temp_settings_path("roundtrip");
        let missing = UserSettings::load_from(&path).expect("missing file yields defaults");
        assert_eq!(missing, UserSettings::default());
        assert!(missing.chime_enabled);
        assert!(missing.desktop_notifications);
        assert_eq!(missing.theme_selection, ThemeSelection::FollowLive);

        // Legacy JSON missing new M4 fields must deserialize with safe defaults.
        let legacy: UserSettings =
            serde_json::from_str(r#"{"font_size_pt": 13.0}"#).expect("legacy json");
        assert!(legacy.chime_enabled);
        assert!(legacy.desktop_notifications);
        assert_eq!(legacy.theme_selection, ThemeSelection::FollowLive);
        assert_eq!(missing.pane_header_mode, SavedPaneHeaderMode::Always);

        // Half-populated last_host_id/last_session_id or sentinel theme names normalize safely.
        let normalized: UserSettings = serde_json::from_str(
            r#"{"theme_name": "omarchy-live", "last_host_id": "local", "last_session_id": null}"#,
        )
        .expect("normalize partial legacy json");
        assert_eq!(normalized.theme_selection, ThemeSelection::FollowLive);
        assert_eq!(normalized.last_session, None);

        let coupled: UserSettings = serde_json::from_str(
            r#"{"theme_name": "tokyo-night", "last_host_id": "local", "last_session_id": "s1"}"#,
        )
        .expect("deserialize coupled saved session");
        assert_eq!(
            coupled.theme_selection,
            ThemeSelection::Pinned("tokyo-night".to_owned())
        );
        assert_eq!(
            coupled.last_session,
            Some(SavedSessionRef {
                host_id: "local".to_owned(),
                session_id: "s1".to_owned(),
            })
        );

        let mut cfg = UserSettings {
            sidebar_position: SidebarPosition::Right,
            sidebar_behavior: SidebarBehavior::OnHover,
            sidebar_width_px: 999.0, // clamped to 380.0
            density: LayoutDensity::Compact,
            pane_header_mode: SavedPaneHeaderMode::OnHover,
            highlight_active_border: false,
            fade_inactive_panes: true,
            adaptive_rounding: false,
            material: WindowMaterial::Translucent { alpha: 0.92 },
            font_size_pt: 13.5,
            saved_hosts: vec![SavedHost {
                id: "host:1".into(),
                label: "studio".into(),
                endpoint: "studio.tail1234.ts.net".into(),
                auto_connect: true,
            }],
            ..UserSettings::default()
        };
        cfg.set_session_collapsed("local", "session:t3", true);
        assert!(cfg.toggle_mute_session("local", "session:1"));
        assert!(cfg.is_muted("local", "session:1", "block:any"));
        assert!(cfg.toggle_mute_block("local", "block:2"));
        assert!(cfg.is_muted("local", "session:other", "block:2"));

        cfg.save_to(&path).expect("atomic save succeeds");

        // Ensure no stray .tmp files were left behind.
        let parent = path.parent().unwrap();
        let entries: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["settings.json"]);

        let loaded = UserSettings::load_from(&path).expect("load saved settings");
        assert_eq!(loaded.sidebar_position, SidebarPosition::Right);
        assert_eq!(loaded.sidebar_behavior, SidebarBehavior::OnHover);
        assert!((loaded.sidebar_width_px - 380.0).abs() <= f32::EPSILON);
        assert_eq!(loaded.density, LayoutDensity::Compact);
        assert_eq!(loaded.pane_header_mode, SavedPaneHeaderMode::OnHover);
        assert!(!loaded.highlight_active_border);
        assert!(loaded.fade_inactive_panes);
        assert!(!loaded.adaptive_rounding);
        assert!(loaded.collapsed_sessions.contains("local/session:t3"));
        assert_eq!(loaded.material, WindowMaterial::Translucent { alpha: 0.92 });
        assert_eq!(loaded.saved_hosts.len(), 1);
        assert!(loaded.is_muted("local", "session:1", "block:99"));

        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn sanitize_resets_non_finite_float_fields_to_safe_defaults() {
        let mut cfg = UserSettings {
            sidebar_width_px: f32::NAN,
            font_size_pt: f32::INFINITY,
            material: WindowMaterial::Translucent {
                alpha: f32::NEG_INFINITY,
            },
            ..UserSettings::default()
        };
        cfg.sanitize();
        assert!(cfg.sidebar_width_px.is_finite());
        assert!((cfg.sidebar_width_px - 248.0).abs() < f32::EPSILON);
        assert!(cfg.font_size_pt.is_finite());
        assert!((cfg.font_size_pt - 11.0).abs() < f32::EPSILON);
        assert_eq!(
            cfg.material,
            WindowMaterial::Translucent {
                alpha: default_translucent_alpha()
            }
        );

        let mut inf_cfg = UserSettings {
            sidebar_width_px: f32::NEG_INFINITY,
            font_size_pt: f32::NAN,
            material: WindowMaterial::Translucent { alpha: f32::NAN },
            ..UserSettings::default()
        };
        assert_eq!(
            inf_cfg.material.to_theme_material(),
            MaterialStyle::Translucent {
                alpha: default_translucent_alpha()
            }
        );
        inf_cfg.sanitize();
        assert!((inf_cfg.sidebar_width_px - 248.0).abs() < f32::EPSILON);
        assert!((inf_cfg.font_size_pt - 11.0).abs() < f32::EPSILON);
        assert!((inf_cfg.increase_font() - 12.0).abs() < f32::EPSILON);
        inf_cfg.font_size_pt = f32::NAN;
        assert!((inf_cfg.decrease_font() - 10.0).abs() < f32::EPSILON);
    }
}
