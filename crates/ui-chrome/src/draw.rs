//! Backend-agnostic GPU UI draw list, reverse-order pointer hit-testing, `FocusTarget` guard,
//! and typed `UiAction` output emitted by `ui-chrome`.

use std::ops::Range;

use omarchy_theme::{Rgba, UiTokens};
use tr3x_bridge::prompts::ClientReplyPayload;

use crate::icons::IconId;
use crate::layout::{
    FloatingHitZone, PaneDensity, PaneHeaderMode, RectF, ToolbarBehavior, ToolbarPosition,
};

/// Typography family for UI chrome primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontKind {
    #[default]
    Sans,
    Mono,
}

/// Font weight for UI text runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontWeight {
    #[default]
    Regular,
    Medium,
    SemiBold,
    Bold,
}

/// Horizontal text alignment within `UiPrimitive::Text::rect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Soft drop-shadow parameters for elevated surfaces (modals, floating panes, context menus, toasts).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowSpec {
    pub offset_x: f32,
    pub offset_y: f32,
    pub blur_radius: f32,
    pub spread: f32,
    pub color: Rgba,
}

/// Validated rectangle border pairing color with strictly positive finite width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderSpec {
    pub color: Rgba,
    pub width: f32,
}

impl BorderSpec {
    #[must_use]
    pub fn new(color: Rgba, width: f32) -> Option<Self> {
        (width.is_finite() && width > 0.0).then_some(Self { color, width })
    }
}

/// Validated non-empty text highlight pairing UTF-8 byte ranges with a highlight color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextHighlight {
    pub ranges: Vec<Range<usize>>,
    pub color: Rgba,
}

impl TextHighlight {
    #[must_use]
    pub fn new(ranges: Vec<Range<usize>>, color: Rgba) -> Option<Self> {
        (!ranges.is_empty()).then_some(Self { ranges, color })
    }
}

/// Unified hovered hit target and its exact bounding rect (prevents hit/rect split).
#[derive(Debug, Clone, PartialEq)]
pub struct HoveredTarget {
    pub target: HitTarget,
    pub rect: RectF,
}

/// Single colored/styled span inside [`UiPrimitive::RichText`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSpan {
    pub text: String,
    pub color: Rgba,
    pub bold: bool,
    pub italic: bool,
}

impl TextSpan {
    #[must_use]
    pub fn new(text: impl Into<String>, color: Rgba) -> Self {
        Self {
            text: text.into(),
            color,
            bold: false,
            italic: false,
        }
    }

    #[must_use]
    pub fn styled(text: impl Into<String>, color: Rgba, bold: bool, italic: bool) -> Self {
        Self {
            text: text.into(),
            color,
            bold,
            italic,
        }
    }
}

/// Optional text-width measurer passed into [`crate::UiTree::render_with_measurer`] so
/// proportional spans (such as Markdown links) compute exact pixel hit-rects & underlines.
pub trait UiTextMeasurer {
    fn measure_text(
        &mut self,
        text: &str,
        size_px: f32,
        bold: bool,
        italic: bool,
        mono: bool,
    ) -> f32;
}

/// Backend-agnostic UI draw primitive translated into `gpu-renderer::DrawList` by `omarex`.
#[derive(Debug, Clone, PartialEq)]
pub enum UiPrimitive {
    RoundedRect {
        rect: RectF,
        fill: Rgba,
        border_color: Option<Rgba>,
        border_width: f32,
        corner_radius: f32,
        shadow: Option<ShadowSpec>,
    },
    Text {
        rect: RectF,
        text: String,
        color: Rgba,
        font: FontKind,
        size_px: f32,
        weight: FontWeight,
        align: TextAlign,
        ellipsis: bool,
        /// Optional UTF-8 byte ranges highlighted (e.g. fuzzy match characters in palette).
        highlight_ranges: Vec<Range<usize>>,
        highlight_color: Option<Rgba>,
    },
    RichText {
        rect: RectF,
        clip_rect: Option<RectF>,
        spans: Vec<TextSpan>,
        font_size: f32,
        line_height: f32,
        mono: bool,
    },
    Icon {
        rect: RectF,
        icon: IconId,
        tint: Rgba,
    },
    ProgressBar {
        rect: RectF,
        /// Progress fraction clamped to `0.0..=1.0`.
        fraction: f32,
        fill: Rgba,
        track: Rgba,
        corner_radius: f32,
    },
    PushClip {
        rect: RectF,
    },
    PopClip,
}

impl UiPrimitive {
    /// Returns the validated [`BorderSpec`] for a `RoundedRect` primitive when bordered.
    #[must_use]
    pub fn border_spec(&self) -> Option<BorderSpec> {
        match self {
            Self::RoundedRect {
                border_color: Some(color),
                border_width,
                ..
            } => BorderSpec::new(*color, *border_width),
            _ => None,
        }
    }

    /// Returns the validated [`TextHighlight`] for a `Text` primitive when highlighted.
    #[must_use]
    pub fn text_highlight(&self) -> Option<TextHighlight> {
        match self {
            Self::Text {
                highlight_ranges,
                highlight_color: Some(color),
                ..
            } => TextHighlight::new(highlight_ranges.clone(), *color),
            _ => None,
        }
    }
}

/// Visual overlay for dragging a tab to reorder within a session's tab strip or sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct TabReorderOverlay {
    pub host_id: String,
    pub session_id: String,
    pub dragged_window_id: String,
    pub indicator_rect: Option<RectF>,
}

/// Which of the 5 Rex pane header buttons was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneHeaderButton {
    SplitRight,
    SplitDown,
    FloatOrDock,
    Zoom,
    Close,
}

/// Modal flavor currently owning keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    CommandPalette,
    SwitchSession,
    GoToAnything,
    ActivityPicker,
    FilePicker,
    ThemePicker,
    Diagnostics,
    Settings,
    Rename,
    AddHost,
    ShortcutsHelp,
    RexPrompt,
}

/// Settings modal category tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCategory {
    Workspace,
    Appearance,
    Terminal,
    AudioAlerts,
    Server,
    ConnectIos,
}

/// Strict keyboard focus owner preventing background `session_view_changed` events from
/// stealing focus away from active modals, palettes, find bars, context menus, or the docked viewer.
///
/// Phase-2 compatibility view returned by [`FocusGuard::current`] (`crates/omarex`);
/// prefer [`FocusOwner`] + [`FocusGuard::owner`] and [`FocusGuard::last_terminal_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    Terminal(Option<String>),
    Viewer,
    ViewerSearch,
    Modal(ModalKind),
    FindBar,
    SidebarFilter,
    ContextMenu,
}

impl Default for FocusTarget {
    fn default() -> Self {
        Self::Terminal(None)
    }
}

/// Canonical keyboard focus owner (single source of truth; does NOT duplicate `last_terminal_block`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusOwner {
    #[default]
    Terminal,
    Viewer,
    ViewerSearch,
    Modal(ModalKind),
    FindBar,
    SidebarFilter,
    ContextMenu,
}

/// Snapshot of currently open chrome overlays used for strict priority-ordered focus restoration.
///
/// Restoration priority:
/// `ContextMenu > Modal(k) > FindBar > SidebarFilter > ViewerSearch > Viewer > Terminal`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlayFocusStack {
    pub context_menu_open: bool,
    pub modal: Option<ModalKind>,
    pub find_bar_open: bool,
    pub sidebar_filter_open: bool,
    pub viewer_search_open: bool,
    pub viewer_open: bool,
}

impl OverlayFocusStack {
    /// Resolves the highest-priority open overlay, falling back to `Terminal` (or `Viewer` when
    /// `prefer_viewer_base && self.viewer_open`).
    #[must_use]
    pub const fn resolve_owner(self, prefer_viewer_base: bool) -> FocusOwner {
        if self.context_menu_open {
            FocusOwner::ContextMenu
        } else if let Some(kind) = self.modal {
            FocusOwner::Modal(kind)
        } else if self.find_bar_open {
            FocusOwner::FindBar
        } else if self.sidebar_filter_open {
            FocusOwner::SidebarFilter
        } else if self.viewer_search_open && self.viewer_open {
            FocusOwner::ViewerSearch
        } else if prefer_viewer_base && self.viewer_open {
            FocusOwner::Viewer
        } else {
            FocusOwner::Terminal
        }
    }

    /// Resolves the highest-priority open overlay (or `Terminal` if none are open).
    #[must_use]
    pub const fn highest_owner(self) -> FocusOwner {
        self.resolve_owner(false)
    }
}

/// Focus guard maintaining the canonical [`FocusOwner`] and single-source-of-truth
/// `last_terminal_block`, with overlay-priority focus restoration.
#[derive(Debug, Clone, Default)]
pub struct FocusGuard {
    last_terminal_block: Option<String>,
    owner: FocusOwner,
    /// Remembers whether the user's non-overlay base pane was the docked Viewer vs Terminal,
    /// so closing a modal/context-menu returns to whichever base pane the user was actually in.
    viewer_was_base: bool,
    /// Synchronized Phase-2 compatibility view for `current() -> &FocusTarget`.
    compat_current: FocusTarget,
}

impl FocusGuard {
    #[must_use]
    pub fn new(initial_block: Option<String>) -> Self {
        let mut g = Self {
            last_terminal_block: initial_block,
            owner: FocusOwner::Terminal,
            viewer_was_base: false,
            compat_current: FocusTarget::Terminal(None),
        };
        g.sync_compat();
        g
    }

    fn sync_compat(&mut self) {
        self.compat_current = match self.owner {
            FocusOwner::Terminal => FocusTarget::Terminal(self.last_terminal_block.clone()),
            FocusOwner::Viewer => FocusTarget::Viewer,
            FocusOwner::ViewerSearch => FocusTarget::ViewerSearch,
            FocusOwner::Modal(k) => FocusTarget::Modal(k),
            FocusOwner::FindBar => FocusTarget::FindBar,
            FocusOwner::SidebarFilter => FocusTarget::SidebarFilter,
            FocusOwner::ContextMenu => FocusTarget::ContextMenu,
        };
    }

    /// Returns the canonical [`FocusOwner`].
    #[must_use]
    pub const fn owner(&self) -> FocusOwner {
        self.owner
    }

    /// Sets the canonical [`FocusOwner`] directly.
    pub fn set_owner(&mut self, owner: FocusOwner) {
        match owner {
            FocusOwner::Terminal => self.viewer_was_base = false,
            FocusOwner::Viewer | FocusOwner::ViewerSearch => self.viewer_was_base = true,
            _ => {}
        }
        self.owner = owner;
        self.sync_compat();
    }

    /// Restores focus to the highest-priority open overlay in `stack`, preventing a lower-priority
    /// close (e.g. closing a context menu or find bar) from stealing focus from a still-open modal.
    pub fn restore_for_overlays(&mut self, stack: OverlayFocusStack) {
        if !stack.viewer_open {
            self.viewer_was_base = false;
        }
        self.owner = stack.resolve_owner(self.viewer_was_base);
        self.sync_compat();
    }

    /// Phase-2 compatibility accessor returning `&FocusTarget` (kept in lockstep with [`Self::owner`]).
    #[must_use]
    pub fn current(&self) -> &FocusTarget {
        &self.compat_current
    }

    #[must_use]
    pub fn last_terminal_block(&self) -> Option<&str> {
        self.last_terminal_block.as_deref()
    }

    /// Returns `true` when keyboard input must stay captured by UI chrome rather than the PTY.
    #[must_use]
    pub const fn is_overlay_focused(&self) -> bool {
        !matches!(self.owner, FocusOwner::Terminal)
    }

    /// Updates terminal focus from a background `session_view_changed` event.
    ///
    /// **Invariant:** Never steals focus away from `Modal`, `FindBar`, `SidebarFilter`,
    /// `ContextMenu`, `Viewer`, or `ViewerSearch`. Only remembers `new_active_block` so
    /// dismissing overlays returns there.
    pub fn on_session_view_changed(&mut self, new_active_block: Option<String>) {
        self.last_terminal_block = new_active_block;
        self.sync_compat();
    }

    /// Explicitly focuses a terminal block (e.g., user clicked a pane surface).
    pub fn focus_terminal(&mut self, block_id: Option<String>) {
        self.last_terminal_block = block_id;
        self.viewer_was_base = false;
        self.owner = FocusOwner::Terminal;
        self.sync_compat();
    }

    pub fn focus_modal(&mut self, kind: ModalKind) {
        self.set_owner(FocusOwner::Modal(kind));
    }

    pub fn focus_find_bar(&mut self) {
        self.set_owner(FocusOwner::FindBar);
    }

    pub fn focus_sidebar_filter(&mut self) {
        self.set_owner(FocusOwner::SidebarFilter);
    }

    pub fn focus_context_menu(&mut self) {
        self.set_owner(FocusOwner::ContextMenu);
    }

    /// Transfers keyboard focus to the docked right-hand Viewer Pane.
    pub fn focus_viewer(&mut self) {
        self.set_owner(FocusOwner::Viewer);
    }

    /// Transfers keyboard focus to the in-viewer search bar (`Ctrl+F`).
    pub fn focus_viewer_search(&mut self) {
        self.set_owner(FocusOwner::ViewerSearch);
    }

    /// Restores keyboard focus directly to the last active terminal block.
    pub fn restore_terminal(&mut self) {
        self.set_owner(FocusOwner::Terminal);
    }
}

/// Interactive region recorded during chrome rendering for reverse-order pointer hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub enum HitTarget {
    SidebarToggle,
    SidebarResizeHandle,
    ToolbarHotEdge,
    ActivityToggle,
    ActivitySortToggle,
    SidebarFilterToggle,
    SidebarFilterInput,
    NewSessionButton,
    HostsButton,
    SettingsButton,
    HostHeader {
        host_id: String,
    },
    HostNewSession {
        host_id: String,
    },
    SessionChevron {
        host_id: String,
        session_id: String,
    },
    SessionRow {
        host_id: String,
        session_id: String,
    },
    SessionMuteBell {
        host_id: String,
        session_id: String,
    },
    SessionNewTab {
        host_id: String,
        session_id: String,
    },
    SessionNewT3Thread {
        host_id: String,
        session_id: String,
    },
    TabCard {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    TabClose {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    TabNew,
    SessionSwitcherPill,
    CommandPaletteButton,
    PaneSurface {
        block_id: String,
    },
    PaneHeader {
        block_id: String,
    },
    PaneButton {
        block_id: String,
        button: PaneHeaderButton,
    },
    PaneZoomBadge {
        block_id: String,
    },
    PanePortPill {
        block_id: String,
        port: u16,
    },
    PaneNewOutputPill {
        block_id: String,
    },
    PaneScrollbarTrack {
        block_id: String,
    },
    PaneScrollbarThumb {
        block_id: String,
    },
    SplitDivider {
        split_path: Vec<bool>,
    },
    FloatingHandle {
        block_id: String,
        zone: FloatingHitZone,
    },
    MinimizedCapsule {
        block_id: String,
    },
    MinimizedCapsuleClose {
        block_id: String,
    },
    EmptyStateNewTab,
    EmptyStateNewTerminal,
    ModalBackdrop,
    ModalInput,
    ModalRow {
        index: usize,
    },
    ModalCheckbox {
        index: usize,
    },
    ModalOtherRow,
    ModalConfirmButton,
    ModalCancelButton,
    SettingsToggle {
        key: String,
    },
    SettingsCategoryTab(SettingsCategory),
    DiagnosticsCopyBundle,
    FindBarInput,
    FindBarPrev,
    FindBarNext,
    FindBarCaseToggle,
    FindBarRegexToggle,
    FindBarClose,
    ToastBody {
        id: u64,
    },
    ToastDismiss {
        id: u64,
    },
    ContextMenuBackdrop,
    ContextMenuItem {
        index: usize,
    },
    // Docked right-hand Viewer Pane interactions
    ViewerDivider,
    ViewerSurface,
    ViewerTextBody,
    ViewerTab {
        tab_id: u64,
    },
    ViewerTabClose {
        tab_id: u64,
    },
    ViewerCopyPath,
    ViewerCopyPathLine,
    ViewerOpenExternal,
    ViewerMaximizeToggle,
    ViewerClose,
    ViewerWrapToggle,
    ViewerRawToggle,
    ViewerDiffToggle,
    ViewerLink {
        url: String,
    },
    ViewerSearchInput,
    ViewerSearchPrev,
    ViewerSearchNext,
    ViewerSearchCaseToggle,
    ViewerSearchClose,
    ViewerZoomOut,
    ViewerZoomReset,
    ViewerZoomIn,
    ViewerZoomFit,
    ViewerCanvas,
    ViewerVideoPlayPause,
    ViewerVideoSeekBar,
    ViewerVideoMuteToggle,
    ViewerVideoLoopToggle,
    ViewerAudioPlayPause,
    ViewerAudioSeekBar,
    ViewerAudioWaveform,
    ViewerAudioMuteToggle,
    ViewerAudioLoopToggle,
    ViewerPdfPrevPage,
    ViewerPdfNextPage,
    ViewerScrollbarTrack,
    ViewerScrollbarThumb,
}

impl HitTarget {
    /// Returns `true` when this target should display a pointing-hand cursor.
    #[must_use]
    pub fn is_pointer_clickable(&self) -> bool {
        matches!(
            self,
            Self::SidebarToggle
                | Self::ActivityToggle
                | Self::ActivitySortToggle
                | Self::SidebarFilterToggle
                | Self::NewSessionButton
                | Self::HostsButton
                | Self::SettingsButton
                | Self::HostHeader { .. }
                | Self::HostNewSession { .. }
                | Self::SessionChevron { .. }
                | Self::SessionRow { .. }
                | Self::SessionMuteBell { .. }
                | Self::SessionNewTab { .. }
                | Self::SessionNewT3Thread { .. }
                | Self::TabCard { .. }
                | Self::TabClose { .. }
                | Self::TabNew
                | Self::SessionSwitcherPill
                | Self::CommandPaletteButton
                | Self::PaneButton { .. }
                | Self::PaneZoomBadge { .. }
                | Self::PaneNewOutputPill { .. }
                | Self::MinimizedCapsule { .. }
                | Self::MinimizedCapsuleClose { .. }
                | Self::EmptyStateNewTab
                | Self::EmptyStateNewTerminal
                | Self::ModalRow { .. }
                | Self::ModalCheckbox { .. }
                | Self::ModalOtherRow
                | Self::ModalConfirmButton
                | Self::ModalCancelButton
                | Self::SettingsToggle { .. }
                | Self::SettingsCategoryTab(_)
                | Self::DiagnosticsCopyBundle
                | Self::FindBarPrev
                | Self::FindBarNext
                | Self::FindBarCaseToggle
                | Self::FindBarRegexToggle
                | Self::FindBarClose
                | Self::ToastBody { .. }
                | Self::ToastDismiss { .. }
                | Self::ContextMenuItem { .. }
                | Self::ViewerTab { .. }
                | Self::ViewerTabClose { .. }
                | Self::ViewerCopyPath
                | Self::ViewerCopyPathLine
                | Self::ViewerOpenExternal
                | Self::ViewerMaximizeToggle
                | Self::ViewerClose
                | Self::ViewerWrapToggle
                | Self::ViewerRawToggle
                | Self::ViewerDiffToggle
                | Self::ViewerLink { .. }
                | Self::ViewerSearchPrev
                | Self::ViewerSearchNext
                | Self::ViewerSearchCaseToggle
                | Self::ViewerSearchClose
                | Self::ViewerZoomOut
                | Self::ViewerZoomReset
                | Self::ViewerZoomIn
                | Self::ViewerZoomFit
                | Self::ViewerVideoPlayPause
                | Self::ViewerVideoSeekBar
                | Self::ViewerVideoMuteToggle
                | Self::ViewerVideoLoopToggle
                | Self::ViewerAudioPlayPause
                | Self::ViewerAudioSeekBar
                | Self::ViewerAudioWaveform
                | Self::ViewerAudioMuteToggle
                | Self::ViewerAudioLoopToggle
                | Self::ViewerPdfPrevPage
                | Self::ViewerPdfNextPage
        )
    }

    /// Returns a concise tooltip label for icon-only buttons and controls so nothing is cryptic.
    #[must_use]
    pub fn tooltip_text(&self) -> Option<&'static str> {
        match self {
            Self::SidebarToggle => Some("Toggle Sidebar (Ctrl+Shift+B)"),
            Self::ActivityToggle => Some("Activity Filter (Ctrl+Shift+.)"),
            Self::ActivitySortToggle => Some("Switch Activity Grouping"),
            Self::SidebarFilterToggle => Some("Filter Tabs (Ctrl+Alt+F)"),
            Self::TabNew => Some("New Terminal (Ctrl+Shift+T)"),
            Self::NewSessionButton => Some("New Session (Ctrl+Shift+N)"),
            Self::HostsButton => Some("Remote Hosts"),
            Self::SettingsButton => Some("Settings (Ctrl+Shift+,)"),
            Self::CommandPaletteButton => Some("Command Palette (Ctrl+Shift+P)"),
            Self::HostNewSession { .. } => Some("New Session on Host"),
            Self::SessionChevron { .. } => Some("Collapse / Expand Session"),
            Self::SessionNewTab { .. } => Some("New Terminal Tab"),
            Self::SessionNewT3Thread { .. } => Some("New T3 Thread (Ctrl+Alt+N)"),
            Self::SessionMuteBell { .. } => Some("Mute / Unmute Session"),
            Self::TabClose { .. } => Some("Close Tab"),
            Self::PaneButton { button, .. } => Some(match button {
                PaneHeaderButton::SplitRight => "Split Right (Ctrl+Shift+D)",
                PaneHeaderButton::SplitDown => "Split Down (Ctrl+Shift+E)",
                PaneHeaderButton::FloatOrDock => "Float / Dock Pane (Ctrl+Alt+Enter)",
                PaneHeaderButton::Zoom => "Zoom Pane (Ctrl+Shift+Z)",
                PaneHeaderButton::Close => "Close Pane (Ctrl+Shift+W)",
            }),
            Self::PaneZoomBadge { .. } => Some("Unzoom Pane (Ctrl+Shift+Z)"),
            Self::PaneNewOutputPill { .. } => Some("Jump to Latest Output"),
            Self::FindBarCaseToggle => Some("Match Case"),
            Self::FindBarRegexToggle => Some("Use Regular Expression"),
            Self::FindBarPrev => Some("Previous Match"),
            Self::FindBarNext => Some("Next Match"),
            Self::FindBarClose => Some("Close Find (Esc)"),
            Self::MinimizedCapsuleClose { .. } => Some("Close Floating Pane"),
            Self::ToastDismiss { .. } => Some("Dismiss"),
            Self::ViewerTabClose { .. } => Some("Close Viewer Tab"),
            Self::ViewerCopyPath => Some("Copy File Path"),
            Self::ViewerCopyPathLine => Some("Copy path:line (Ctrl+Shift+C)"),
            Self::ViewerOpenExternal => Some("Open in External App"),
            Self::ViewerMaximizeToggle => Some("Maximize / Restore Viewer (Z)"),
            Self::ViewerClose => Some("Close Viewer Pane (Esc)"),
            Self::ViewerWrapToggle => Some("Toggle Word Wrap"),
            Self::ViewerRawToggle => Some("Toggle Raw / Rendered Markdown"),
            Self::ViewerDiffToggle => Some("Toggle Git Diff View (D)"),
            Self::ViewerLink { .. } => Some("Open Link"),
            Self::ViewerSearchPrev => Some("Previous Match (Shift+Enter)"),
            Self::ViewerSearchNext => Some("Next Match (Enter)"),
            Self::ViewerSearchCaseToggle => Some("Match Case"),
            Self::ViewerSearchClose => Some("Close Search (Esc)"),
            Self::ViewerZoomOut => Some("Zoom Out (-)"),
            Self::ViewerZoomReset => Some("Actual Size (100%)"),
            Self::ViewerZoomIn => Some("Zoom In (+)"),
            Self::ViewerZoomFit => Some("Fit to Viewport"),
            Self::ViewerVideoPlayPause => Some("Play / Pause (Space)"),
            Self::ViewerVideoMuteToggle => Some("Mute / Unmute (M)"),
            Self::ViewerVideoLoopToggle => Some("Toggle Loop (L)"),
            Self::ViewerAudioPlayPause => Some("Play / Pause (Space)"),
            Self::ViewerAudioMuteToggle => Some("Mute / Unmute (M)"),
            Self::ViewerAudioLoopToggle => Some("Toggle Loop (L)"),
            Self::ViewerPdfPrevPage => Some("Previous Page (Left / PageUp)"),
            Self::ViewerPdfNextPage => Some("Next Page (Right / PageDown)"),
            _ => None,
        }
    }
}

/// Borrowed pointer hover/pressed state threaded through chrome renderers for tactile feedback.
#[derive(Debug, Clone, Copy, Default)]
pub struct UiInteraction<'a> {
    pub hovered: Option<&'a HitTarget>,
    pub pressed: Option<&'a HitTarget>,
}

impl<'a> UiInteraction<'a> {
    #[must_use]
    pub fn is_hovered(&self, target: &HitTarget) -> bool {
        self.hovered == Some(target)
    }

    #[must_use]
    pub fn is_pressed(&self, target: &HitTarget) -> bool {
        self.pressed == Some(target)
    }

    /// Computes consistent `(fill, border)` chrome styling for standard icon/pill buttons.
    #[must_use]
    pub fn button_surface(
        &self,
        target: &HitTarget,
        active: bool,
        tokens: &UiTokens,
    ) -> Option<(Rgba, Option<Rgba>)> {
        if self.is_pressed(target) {
            Some((tokens.surface_row_selected, Some(tokens.border_subtle)))
        } else if active {
            Some((tokens.surface_row_active, Some(tokens.border_subtle)))
        } else if self.is_hovered(target) {
            Some((tokens.surface_row_hover, Some(tokens.border_hairline)))
        } else {
            None
        }
    }

    /// Computes `(fill, border, icon_tint)` for destructive/close icon buttons (`×`).
    #[must_use]
    pub fn danger_button_style(
        &self,
        target: &HitTarget,
        idle_tint: Rgba,
        tokens: &UiTokens,
    ) -> (Option<(Rgba, Option<Rgba>)>, Rgba) {
        if self.is_pressed(target) {
            (
                Some((
                    tokens.status_error.with_alpha_f32(0.28),
                    Some(tokens.status_error.with_alpha_f32(0.55)),
                )),
                tokens.status_error,
            )
        } else if self.is_hovered(target) {
            (
                Some((
                    tokens.status_error.with_alpha_f32(0.16),
                    Some(tokens.status_error.with_alpha_f32(0.35)),
                )),
                tokens.status_error,
            )
        } else {
            (None, idle_tint)
        }
    }
}

/// Z-order layers ensuring modals and context menus always hit-test above panes and chrome.
pub mod z_layer {
    pub const BASE: u16 = 0;
    pub const PANE_CHROME: u16 = 10;
    pub const SIDEBAR: u16 = 20;
    pub const FLOATING_PANE: u16 = 30;
    pub const CAPSULE: u16 = 35;
    pub const OVERLAY_TOOLBAR: u16 = 40;
    pub const FIND_BAR: u16 = 50;
    pub const WHICH_KEY: u16 = 55;
    pub const TOAST: u16 = 60;
    pub const HOVER_TOOLTIP: u16 = 65;
    pub const MODAL_BACKDROP: u16 = 70;
    pub const MODAL: u16 = 75;
    pub const CONTEXT_MENU_BACKDROP: u16 = 80;
    pub const CONTEXT_MENU: u16 = 85;
}

/// Positioned hit target entry in [`UiDrawList`].
#[derive(Debug, Clone, PartialEq)]
pub struct HitEntry {
    pub rect: RectF,
    pub target: HitTarget,
    pub z_order: u16,
}

/// Complete single-frame output from `ui-chrome`: primitives to paint + hit regions for input.
#[derive(Debug, Clone, Default)]
pub struct UiDrawList {
    pub primitives: Vec<UiPrimitive>,
    pub hits: Vec<HitEntry>,
}

impl UiDrawList {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.primitives.clear();
        self.hits.clear();
    }

    pub fn push_rect(
        &mut self,
        rect: RectF,
        fill: Rgba,
        border_color: Option<Rgba>,
        border_width: f32,
        corner_radius: f32,
        shadow: Option<ShadowSpec>,
    ) {
        let border = border_color.and_then(|c| BorderSpec::new(c, border_width));
        self.push_rect_bordered(rect, fill, border, corner_radius, shadow);
    }

    /// Pushes a rounded rectangle with a validated [`BorderSpec`] (structurally preventing
    /// border color/width mismatches).
    pub fn push_rect_bordered(
        &mut self,
        rect: RectF,
        fill: Rgba,
        border: Option<BorderSpec>,
        corner_radius: f32,
        shadow: Option<ShadowSpec>,
    ) {
        if rect.is_empty() || !rect.is_finite() {
            return;
        }
        let (border_color, border_width) = match border {
            Some(b) if b.width.is_finite() && b.width > 0.0 => (Some(b.color), b.width),
            _ => (None, 0.0),
        };
        let corner_radius = if corner_radius.is_finite() {
            corner_radius.max(0.0)
        } else {
            0.0
        };
        self.primitives.push(UiPrimitive::RoundedRect {
            rect,
            fill,
            border_color,
            border_width,
            corner_radius,
            shadow,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_text(
        &mut self,
        rect: RectF,
        text: impl Into<String>,
        color: Rgba,
        font: FontKind,
        size_px: f32,
        weight: FontWeight,
        align: TextAlign,
        ellipsis: bool,
    ) {
        self.push_text_highlighted(
            rect, text, color, font, size_px, weight, align, ellipsis, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_highlighted_text(
        &mut self,
        rect: RectF,
        text: impl Into<String>,
        color: Rgba,
        font: FontKind,
        size_px: f32,
        weight: FontWeight,
        align: TextAlign,
        ellipsis: bool,
        highlight_ranges: Vec<Range<usize>>,
        highlight_color: Rgba,
    ) {
        let highlight = TextHighlight::new(highlight_ranges, highlight_color);
        self.push_text_highlighted(
            rect, text, color, font, size_px, weight, align, ellipsis, highlight,
        );
    }

    /// Pushes text with an optional validated [`TextHighlight`] (structurally preventing
    /// empty ranges paired with a highlight color).
    #[allow(clippy::too_many_arguments)]
    pub fn push_text_highlighted(
        &mut self,
        rect: RectF,
        text: impl Into<String>,
        color: Rgba,
        font: FontKind,
        size_px: f32,
        weight: FontWeight,
        align: TextAlign,
        ellipsis: bool,
        highlight: Option<TextHighlight>,
    ) {
        let text = text.into();
        if text.is_empty() || rect.is_empty() || !rect.is_finite() {
            return;
        }
        let size_px = if size_px.is_finite() {
            size_px.max(1.0)
        } else {
            12.0
        };
        let (highlight_ranges, highlight_color) = match highlight {
            Some(hl) if !hl.ranges.is_empty() => (hl.ranges, Some(hl.color)),
            _ => (Vec::new(), None),
        };
        self.primitives.push(UiPrimitive::Text {
            rect,
            text,
            color,
            font,
            size_px,
            weight,
            align,
            ellipsis,
            highlight_ranges,
            highlight_color,
        });
    }

    pub fn push_icon(&mut self, rect: RectF, icon: IconId, tint: Rgba) {
        if rect.is_empty() || !rect.is_finite() {
            return;
        }
        self.primitives.push(UiPrimitive::Icon { rect, icon, tint });
    }

    pub fn push_rich_text(
        &mut self,
        rect: RectF,
        clip_rect: Option<RectF>,
        spans: Vec<TextSpan>,
        font_size: f32,
        line_height: f32,
        mono: bool,
    ) {
        if rect.is_empty() || !rect.is_finite() || spans.iter().all(|s| s.text.is_empty()) {
            return;
        }
        let clip_rect = clip_rect.filter(|r| r.is_finite());
        let font_size = if font_size.is_finite() {
            font_size.max(1.0)
        } else {
            12.0
        };
        let line_height = if line_height.is_finite() {
            line_height.max(1.0)
        } else {
            16.0
        };
        self.primitives.push(UiPrimitive::RichText {
            rect,
            clip_rect,
            spans,
            font_size,
            line_height,
            mono,
        });
    }

    pub fn push_progress(
        &mut self,
        rect: RectF,
        fraction: f32,
        fill: Rgba,
        track: Rgba,
        corner_radius: f32,
    ) {
        if rect.is_empty() || !rect.is_finite() {
            return;
        }
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let corner_radius = if corner_radius.is_finite() {
            corner_radius.max(0.0)
        } else {
            0.0
        };
        self.primitives.push(UiPrimitive::ProgressBar {
            rect,
            fraction,
            fill,
            track,
            corner_radius,
        });
    }

    pub fn push_clip(&mut self, rect: RectF) {
        let safe_rect = if rect.is_finite() {
            RectF::new(rect.x, rect.y, rect.w.max(0.0), rect.h.max(0.0))
        } else {
            RectF::default()
        };
        self.primitives
            .push(UiPrimitive::PushClip { rect: safe_rect });
    }

    pub fn pop_clip(&mut self) {
        self.primitives.push(UiPrimitive::PopClip);
    }

    /// Executes `f` inside a guaranteed-balanced `PushClip`/`PopClip` scope.
    pub fn with_clip<R>(&mut self, rect: RectF, f: impl FnOnce(&mut Self) -> R) -> R {
        self.push_clip(rect);
        let out = f(self);
        self.pop_clip();
        out
    }

    pub fn push_hit(&mut self, rect: RectF, target: HitTarget, z_order: u16) {
        if rect.is_empty() || !rect.is_finite() {
            return;
        }
        self.hits.push(HitEntry {
            rect,
            target,
            z_order,
        });
    }

    /// Offsets geometry and scales alpha on all primitives emitted since `start_idx` (used for
    /// smooth slide/fade transitions of modals, sidebar, and the right-hand viewer).
    pub fn apply_transition(&mut self, start_idx: usize, dx: f32, dy: f32, alpha_mul: f32) {
        let a = alpha_mul.clamp(0.0, 1.0);
        let mul = |c: &mut Rgba| {
            c.a = (f32::from(c.a) * a).round().clamp(0.0, 255.0) as u8;
        };
        let shift = |r: &mut RectF| {
            r.x += dx;
            r.y += dy;
        };
        for prim in self.primitives.iter_mut().skip(start_idx) {
            match prim {
                UiPrimitive::RoundedRect {
                    rect,
                    fill,
                    border_color,
                    shadow,
                    ..
                } => {
                    shift(rect);
                    mul(fill);
                    if let Some(bc) = border_color {
                        mul(bc);
                    }
                    if let Some(sh) = shadow {
                        mul(&mut sh.color);
                    }
                }
                UiPrimitive::Text {
                    rect,
                    color,
                    highlight_color,
                    ..
                } => {
                    shift(rect);
                    mul(color);
                    if let Some(hc) = highlight_color {
                        mul(hc);
                    }
                }
                UiPrimitive::RichText {
                    rect,
                    clip_rect,
                    spans,
                    ..
                } => {
                    shift(rect);
                    if let Some(cr) = clip_rect {
                        shift(cr);
                    }
                    for span in spans {
                        mul(&mut span.color);
                    }
                }
                UiPrimitive::Icon { rect, tint, .. } => {
                    shift(rect);
                    mul(tint);
                }
                UiPrimitive::ProgressBar {
                    rect, fill, track, ..
                } => {
                    shift(rect);
                    mul(fill);
                    mul(track);
                }
                UiPrimitive::PushClip { rect } => {
                    shift(rect);
                }
                UiPrimitive::PopClip => {}
            }
        }
    }

    /// Reverse-order pointer hit test returning the highest `(z_order, insertion_order)` entry
    /// whose rectangle contains `(px, py)`.
    #[must_use]
    pub fn hit_test_entry(&self, px: f32, py: f32) -> Option<&HitEntry> {
        let mut best: Option<(u16, usize, &HitEntry)> = None;
        for (idx, entry) in self.hits.iter().enumerate() {
            if !entry.rect.contains(px, py) {
                continue;
            }
            let replace = match best {
                None => true,
                Some((best_z, best_idx, _)) => {
                    entry.z_order > best_z || (entry.z_order == best_z && idx > best_idx)
                }
            };
            if replace {
                best = Some((entry.z_order, idx, entry));
            }
        }
        best.map(|(_, _, entry)| entry)
    }

    /// Reverse-order pointer hit test returning the highest `(z_order, insertion_order)` target
    /// whose rectangle contains `(px, py)`.
    #[must_use]
    pub fn hit_test(&self, px: f32, py: f32) -> Option<&HitTarget> {
        self.hit_test_entry(px, py).map(|entry| &entry.target)
    }

    /// Verifies that every primitive & hit rect has finite non-negative geometry and balanced clips.
    pub fn validate_invariants(&self) -> Result<(), String> {
        let mut clip_depth: i32 = 0;
        for (idx, prim) in self.primitives.iter().enumerate() {
            match prim {
                UiPrimitive::RoundedRect {
                    rect,
                    border_color,
                    border_width,
                    corner_radius,
                    ..
                } => {
                    validate_rect(rect, idx)?;
                    if !border_width.is_finite() || *border_width < 0.0 {
                        return Err(format!(
                            "primitive {idx}: invalid border_width {border_width}"
                        ));
                    }
                    if border_color.is_some() != (*border_width > 0.0) {
                        return Err(format!(
                            "primitive {idx}: mismatched border_color ({border_color:?}) and border_width ({border_width})"
                        ));
                    }
                    if !corner_radius.is_finite() || *corner_radius < 0.0 {
                        return Err(format!(
                            "primitive {idx}: invalid corner_radius {corner_radius}"
                        ));
                    }
                }
                UiPrimitive::Text {
                    rect,
                    size_px,
                    highlight_ranges,
                    highlight_color,
                    ..
                } => {
                    validate_rect(rect, idx)?;
                    if !size_px.is_finite() || *size_px <= 0.0 {
                        return Err(format!("primitive {idx}: invalid size_px {size_px}"));
                    }
                    if (!highlight_ranges.is_empty()) != highlight_color.is_some() {
                        return Err(format!(
                            "primitive {idx}: mismatched highlight_ranges (len={}) and highlight_color ({highlight_color:?})",
                            highlight_ranges.len()
                        ));
                    }
                }
                UiPrimitive::RichText {
                    rect,
                    clip_rect,
                    font_size,
                    line_height,
                    ..
                } => {
                    validate_rect(rect, idx)?;
                    if let Some(cr) = clip_rect {
                        validate_rect(cr, idx)?;
                    }
                    if !font_size.is_finite() || *font_size <= 0.0 {
                        return Err(format!("primitive {idx}: invalid font_size {font_size}"));
                    }
                    if !line_height.is_finite() || *line_height <= 0.0 {
                        return Err(format!(
                            "primitive {idx}: invalid line_height {line_height}"
                        ));
                    }
                }
                UiPrimitive::Icon { rect, .. } => validate_rect(rect, idx)?,
                UiPrimitive::ProgressBar { rect, fraction, .. } => {
                    validate_rect(rect, idx)?;
                    if !fraction.is_finite() || !(0.0..=1.0).contains(fraction) {
                        return Err(format!("primitive {idx}: invalid progress {fraction}"));
                    }
                }
                UiPrimitive::PushClip { rect } => {
                    validate_rect(rect, idx)?;
                    clip_depth += 1;
                }
                UiPrimitive::PopClip => {
                    clip_depth -= 1;
                    if clip_depth < 0 {
                        return Err(format!("primitive {idx}: unmatched PopClip"));
                    }
                }
            }
        }
        if clip_depth != 0 {
            return Err(format!("unbalanced PushClip/PopClip (depth={clip_depth})"));
        }
        for (idx, hit) in self.hits.iter().enumerate() {
            validate_rect(&hit.rect, idx)?;
        }
        Ok(())
    }
}

fn validate_rect(rect: &RectF, idx: usize) -> Result<(), String> {
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.w.is_finite()
        || !rect.h.is_finite()
        || rect.w < 0.0
        || rect.h < 0.0
    {
        return Err(format!("entry {idx}: invalid rect {rect:?}"));
    }
    Ok(())
}

/// Caps a desired UI corner radius to Hyprland's live `theme.rounding` when sharp corners (`0`)
/// are preferred or when `theme.rounding > 0` provides a smaller cap.
#[must_use]
pub fn cap_radius(desired: f32, theme_rounding: f32) -> f32 {
    if theme_rounding <= 0.0 {
        0.0
    } else {
        desired.min(theme_rounding).max(0.0)
    }
}

/// Settings mutation emitted by the Settings modal.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingChange {
    ToolbarPosition(ToolbarPosition),
    ToolbarBehavior(ToolbarBehavior),
    PaneDensity(PaneDensity),
    PaneHeaderMode(PaneHeaderMode),
    ToggleTranslucentMaterial,
    ToggleActivePaneBorder,
    ToggleFadeInactivePanes,
    ToggleAdaptiveRounding,
    ToggleProgramColorHeader,
    ToggleChimeEnabled,
    ToggleDesktopNotifications,
    FontSizePt(f32),
    OpenThemePicker,
    IosCopyUrl,
    IosToggleTailscale,
    IosToggleAllowTailnetMembers,
    IosOpenLoginUrl,
    IosRefreshStatus,
    ServerStart,
    ServerStop,
    ServerRestart,
    ServerReloadConfig,
    ServerRefreshStatus,
    ServerReconnect,
}

/// Typed high-level UI action returned to `omarex` on pointer/keyboard interaction.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    None,
    ToggleSidebar,
    ToggleActivityMode,
    ToggleActivitySort,
    ToggleHostCollapse {
        host_id: String,
    },
    ToggleSessionCollapse {
        host_id: String,
        session_id: String,
    },
    SelectSession {
        host_id: String,
        session_id: String,
    },
    ToggleSessionMute {
        host_id: String,
        session_id: String,
    },
    NewSession {
        host_id: Option<String>,
    },
    /// Opens a real interactive Rex/Ghostty shell terminal (creating or targeting a normal
    /// terminal session instead of hijacking into a `T3 Code` thread).
    NewTerminal,
    /// Starts a new T3 Code thread on a specific `(host_id, session_id)` rather than
    /// falling back to whichever host/session happens to be active.
    NewT3Thread {
        host_id: String,
        session_id: String,
    },
    /// Opens the Edit/Rename Host modal targeting a specific host.
    StartRenameHost {
        host_id: String,
    },
    /// Disconnects a saved remote host without removing it from saved hosts.
    DisconnectHost {
        host_id: String,
    },
    /// Forces a connect/reconnect on a saved remote host.
    ReconnectHost {
        host_id: String,
    },
    /// Disconnects and removes a saved remote host.
    RemoveHost {
        host_id: String,
    },
    SelectTab {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    CloseTab {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    NewTab {
        host_id: Option<String>,
        session_id: Option<String>,
    },
    FocusPane {
        block_id: String,
    },
    PaneButton {
        block_id: String,
        button: PaneHeaderButton,
    },
    UnzoomPane {
        block_id: String,
    },
    RestoreMinimizedFloating {
        block_id: String,
    },
    CloseMinimizedFloating {
        block_id: String,
    },
    BeginSidebarResize,
    BeginSplitDividerDrag {
        split_path: Vec<bool>,
    },
    BeginFloatingDrag {
        block_id: String,
        zone: FloatingHitZone,
    },
    OpenModal(ModalKind),
    CloseModal,
    RunCommand {
        action_id: String,
    },
    ReplyRexPrompt(ClientReplyPayload),
    SubmitRename {
        target_id: String,
        new_label: String,
    },
    SubmitAddHost {
        endpoint: String,
    },
    UpdateSetting(SettingChange),
    FindQueryChanged(String),
    FindNext,
    FindPrev,
    FindToggleCase,
    FindToggleRegex,
    CloseFindBar,
    ActivateToast {
        id: u64,
    },
    DismissToast {
        id: u64,
    },
    CopySelection {
        block_id: Option<String>,
    },
    PasteClipboard {
        block_id: Option<String>,
    },
    CloseOtherTabs {
        session_id: String,
        keep_window_id: String,
    },
    MarkTabUnread {
        window_id: String,
    },
    MoveTabToNewWindow {
        window_id: String,
    },
    CloseSession {
        session_id: String,
    },
    CollapseOtherSessions {
        keep_session_id: String,
    },
    ScrollPaneToFraction {
        block_id: String,
        fraction: f32,
    },
    ScrollPaneToBottom {
        block_id: String,
    },
    OpenPortAction {
        block_id: String,
        port: u16,
    },
    FilePickerDescend {
        path: String,
    },
    FilePickerParent,
    FilePickerAccept {
        path: String,
    },
    ThemePickerPreview {
        name: String,
    },
    ThemePickerCommit {
        name: String,
    },
    ThemePickerCancel,
    CopyDiagnosticsBundle,
    Viewer(ViewerAction),
}

/// High-level actions emitted by the docked right-hand Viewer Pane.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewerAction {
    Focus,
    BeginDividerDrag,
    SelectTab {
        tab_id: u64,
    },
    CloseTab {
        tab_id: u64,
    },
    CopyPath {
        path: String,
    },
    CopyPathLine {
        path: String,
        line: usize,
    },
    OpenExternal {
        path: String,
        remote_host: Option<String>,
    },
    ToggleMaximize,
    ClosePane,
    ToggleWrap,
    ToggleRawMarkdown,
    ToggleDiff,
    OpenLink {
        url: String,
        base_path: String,
    },
    SearchOpen,
    SearchPrev,
    SearchNext,
    SearchToggleCase,
    SearchClose,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ZoomFit,
    BeginPan,
    ToggleVideoPlayPause {
        tab_id: u64,
    },
    SeekVideo {
        tab_id: u64,
        fraction: f32,
    },
    ToggleVideoMute {
        tab_id: u64,
    },
    ToggleVideoLoop {
        tab_id: u64,
    },
    ToggleAudioPlayPause {
        tab_id: u64,
    },
    SeekAudio {
        tab_id: u64,
        fraction: f32,
    },
    ToggleAudioMute {
        tab_id: u64,
    },
    ToggleAudioLoop {
        tab_id: u64,
    },
    PdfPrevPage {
        tab_id: u64,
    },
    PdfNextPage {
        tab_id: u64,
    },
    ScrollToFraction {
        tab_id: u64,
        fraction: f32,
    },
}
