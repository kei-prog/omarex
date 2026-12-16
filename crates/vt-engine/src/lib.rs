//! Safe, zero-overhead Rust wrapper around Ghostty's `libghostty-vt` 1.0 C ABI (`GHOSTTY_VT_1.0`).
//!
//! Designed for `omarex`'s two-phase lock-minimal GPU rendering architecture:
//! - [`Terminal`] wraps `GhosttyTerminal` behind a short `parking_lot::Mutex` with process-global
//!   PNG decoding (`GHOSTTY_SYS_OPT_DECODE_PNG`), `WRITE_PTY = NULL` (no duplicate query replies),
//!   authenticated `rex1;<nonce>;<json>` APC extraction, OSC 7501/7577/8/9/777/52/5522 callbacks,
//!   DEC 2026 synchronized-output render hold (1000ms safety timeout), and Mode 2031 theme tracking.
//! - [`RenderState`] performs microsecond-locked [`RenderState::start_update`] followed by
//!   completely lock-free [`PendingRenderUpdate::finish`] and zero-allocation dirty-row / `RowId`
//!   cell iteration.
//! - [`snapshot::SnapshotDecoder`] streams `GHOSTSNP` v1 chunks with `COMPRESS_HISTORY = true`.

pub mod ffi;
pub mod images;
pub mod input;
pub mod selection;
pub mod snapshot;

use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use thiserror::Error;

pub use images::{
    KittyImageLayer, KittyImagePixels, KittyImageRef, KittyPixelFormat, KittyPlacement,
    KittyPlacementKind, PixelRect, read_kitty_image_for_placement, read_kitty_image_verified,
    tick_kitty_animations,
};
pub use input::{
    KeyAction, KeyEncoder, KeyEventInput, KittyKeyboardFlags, Modifiers, MouseAction, MouseButton,
    MouseEncoder, MouseEncoderState, MouseEvent, MouseEventInput, MouseEventKind, MouseFormat,
    MouseGeometry, MouseTrackingMode, OptionAsAlt, PhysicalKey, WheelDir,
    encode_color_scheme_report, encode_focus, encode_paste, is_paste_safe,
    should_bypass_mouse_reporting,
};
pub use selection::{
    CharCellOrigin, GesturePhase, Osc8HyperlinkSpan, RowCellSpan, ScreenPoint, SearchPhase,
    SearchScroll, SearchStatus, SelectionAutoscroll, SelectionBehavior, SelectionGeometry,
    SelectionGesture, SelectionMode, TerminalSearch, UnwrappedLine, ViewportLinkSnapshot,
    ViewportMatch, WordMotion, clear_selection, hyperlink_at, kitty_placement_at, logical_line_at,
    logical_line_with_tui_unwrap_at, screen_first_non_blank_col, screen_line_end_col,
    screen_row_bounds, screen_word_motion, select_all, select_line, select_range, select_word,
    selection_text, viewport_link_snapshot, viewport_row_span_is_blank, viewport_text_lines,
};
pub use snapshot::{BackgroundStep, SnapshotDecoder, SnapshotFeedStatus};

/// Default Kitty graphics per-screen image storage limit (128 MiB).
pub const DEFAULT_KITTY_IMAGE_STORAGE_LIMIT: u64 = 128 * 1024 * 1024;
/// Default unknown APC/OSC capture limit (64 KiB) for `rex1;<nonce>;<json>` and OSC 7577.
pub const DEFAULT_UNKNOWN_MAX_BYTES: usize = 64 * 1024;
/// Safety timeout for DEC 2026 synchronized output (`RENDER_HOLD`), matching Ghostty/Rex.
pub const RENDER_HOLD_SAFETY_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Debug, Error)]
pub enum VtError {
    #[error("libghostty-vt call failed with result code {0}")]
    Ffi(i32),
    #[error("invalid UTF-8 returned by libghostty-vt: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("invalid GHOSTSNP snapshot: {0}")]
    InvalidSnapshot(&'static str),
    #[error("invalid render state phase: {0}")]
    InvalidRenderPhase(&'static str),
    #[error("referenced terminal has already been dropped")]
    TerminalDropped,
}

/// Compile-time metadata reported by the linked `libghostty-vt.so`.
#[derive(Debug, Clone)]
pub struct BuildInfo {
    pub version: String,
    pub simd: bool,
    pub kitty_graphics: bool,
}

/// Queries compile-time metadata from the linked `libghostty-vt.so`.
pub fn build_info() -> Result<BuildInfo, VtError> {
    let mut version_raw = ffi::GhosttyString {
        ptr: ptr::null(),
        len: 0,
    };
    let mut simd = false;
    let mut kitty_graphics = false;

    // SAFETY: Each out-pointer matches `/usr/include/ghostty/vt/build_info.h`.
    unsafe {
        let rc = ffi::ghostty_build_info(
            ffi::GHOSTTY_BUILD_INFO_VERSION_STRING,
            (&raw mut version_raw).cast(),
        );
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        let rc = ffi::ghostty_build_info(ffi::GHOSTTY_BUILD_INFO_SIMD, (&raw mut simd).cast());
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        let rc = ffi::ghostty_build_info(
            ffi::GHOSTTY_BUILD_INFO_KITTY_GRAPHICS,
            (&raw mut kitty_graphics).cast(),
        );
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
    }

    let version = if version_raw.len == 0 || version_raw.ptr.is_null() {
        String::new()
    } else {
        // SAFETY: Process-static byte slice returned by `ghostty_build_info`.
        let bytes = unsafe { std::slice::from_raw_parts(version_raw.ptr, version_raw.len) };
        std::str::from_utf8(bytes)?.to_owned()
    };

    Ok(BuildInfo {
        version,
        simd,
        kitty_graphics,
    })
}

/// Returns the static ABI type manifest JSON exported by `libghostty-vt`.
pub fn type_manifest_json() -> Result<&'static str, VtError> {
    // SAFETY: Returns a static NUL-terminated C string valid for process lifetime.
    let ptr = unsafe { ffi::ghostty_type_json() };
    if ptr.is_null() {
        return Err(VtError::Ffi(ffi::GHOSTTY_NO_VALUE));
    }
    // SAFETY: Non-null static NUL-terminated string.
    Ok(unsafe { CStr::from_ptr(ptr) }.to_str()?)
}

// ---------------------------------------------------------------------------
// Process-global sys callbacks (PNG decode + tracing log)
// ---------------------------------------------------------------------------

static SYS_INIT: OnceLock<()> = OnceLock::new();

/// Installs process-global `libghostty-vt` system callbacks (idempotent, thread-safe):
/// - `GHOSTTY_SYS_OPT_DECODE_PNG` using the `image` crate (required for Kitty `f=100` PNGs!)
/// - `GHOSTTY_SYS_OPT_LOG` forwarding internal diagnostics to `tracing`.
pub fn init_sys() {
    SYS_INIT.get_or_init(|| {
        // SAFETY: `decode_png_cb` and `sys_log_cb` are `'static` extern "C" function pointers
        // matching `GhosttySysDecodePngFn` and `GhosttySysLogFn` (`sys.h`). Passing the function
        // address directly matches C's `ghostty_sys_set(OPT, &fn)`.
        unsafe {
            let rc_png = ffi::ghostty_sys_set(
                ffi::GHOSTTY_SYS_OPT_DECODE_PNG,
                decode_png_cb as *const c_void,
            );
            if rc_png != ffi::GHOSTTY_SUCCESS {
                tracing::error!(rc = rc_png, "failed to register libghostty-vt PNG decoder");
            }
            let _ = ffi::ghostty_sys_set(ffi::GHOSTTY_SYS_OPT_LOG, sys_log_cb as *const c_void);
        }
    });
}

unsafe extern "C" fn decode_png_cb(
    _userdata: *mut c_void,
    allocator: *const ffi::GhosttyAllocator,
    data: *const u8,
    data_len: usize,
    out: *mut ffi::GhosttySysImage,
) -> bool {
    if data.is_null() || data_len == 0 || out.is_null() {
        return false;
    }
    let result = std::panic::catch_unwind(|| {
        // SAFETY: `data` is valid for `data_len` bytes during this synchronous callback (`sys.h:156`).
        let image_bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
        // Auto-sniff PNG, JPEG, WebP, GIF, BMP so non-PNG Kitty `f=100` payloads also decode cleanly.
        let img = image::load_from_memory(image_bytes).ok()?;
        let rgba = img.into_rgba8();
        let (width, height) = rgba.dimensions();
        let raw = rgba.as_raw();
        let len = raw.len();
        if width == 0 || height == 0 || len == 0 {
            return None;
        }
        // SAFETY: `ghostty_alloc` allocates using `allocator` (which libghostty frees with the
        // same allocator when taking ownership on `true` return, `sys.h:128-131`).
        let dst = unsafe { ffi::ghostty_alloc(allocator, len) };
        if dst.is_null() {
            return None;
        }
        // SAFETY: `dst` has `len` writable bytes and does not overlap `raw`.
        unsafe {
            ptr::copy_nonoverlapping(raw.as_ptr(), dst, len);
            (*out).width = width;
            (*out).height = height;
            (*out).data = dst;
            (*out).data_len = len;
        }
        Some(())
    });
    matches!(result, Ok(Some(())))
}

unsafe extern "C" fn sys_log_cb(
    _userdata: *mut c_void,
    level: ffi::GhosttySysLogLevel,
    scope: *const u8,
    scope_len: usize,
    message: *const u8,
    message_len: usize,
) {
    let _ = std::panic::catch_unwind(|| {
        let scope_str = if scope.is_null() || scope_len == 0 {
            "libghostty"
        } else {
            // SAFETY: Borrowed byte slice valid for duration of callback.
            std::str::from_utf8(unsafe { std::slice::from_raw_parts(scope, scope_len) })
                .unwrap_or("libghostty")
        };
        let msg_str = if message.is_null() || message_len == 0 {
            ""
        } else {
            // SAFETY: Borrowed byte slice valid for duration of callback.
            std::str::from_utf8(unsafe { std::slice::from_raw_parts(message, message_len) })
                .unwrap_or("<non-utf8>")
        };
        match level {
            ffi::GHOSTTY_SYS_LOG_LEVEL_ERROR => tracing::error!(scope = scope_str, "{msg_str}"),
            ffi::GHOSTTY_SYS_LOG_LEVEL_WARNING => tracing::warn!(scope = scope_str, "{msg_str}"),
            ffi::GHOSTTY_SYS_LOG_LEVEL_INFO => tracing::info!(scope = scope_str, "{msg_str}"),
            _ => tracing::debug!(scope = scope_str, "{msg_str}"),
        }
    });
}

// ---------------------------------------------------------------------------
// Core value types (RGB, Theme, Scrollbar, Cursor, Events)
// ---------------------------------------------------------------------------

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub(crate) const fn from_ffi(c: ffi::GhosttyColorRgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }

    pub(crate) const fn to_ffi(self) -> ffi::GhosttyColorRgb {
        ffi::GhosttyColorRgb {
            r: self.r,
            g: self.g,
            b: self.b,
        }
    }

    /// Parses `#RRGGBB`, `RRGGBB`, `rgb:r/g/b`, or X11 names via `ghostty_color_parse`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut out = ffi::GhosttyColorRgb::default();
        // SAFETY: `s` is a valid UTF-8 slice.
        let rc =
            unsafe { ffi::ghostty_color_parse(s.as_ptr().cast::<c_char>(), s.len(), &raw mut out) };
        (rc == ffi::GHOSTTY_SUCCESS).then_some(Self::from_ffi(out))
    }
}

/// Terminal light/dark color scheme for Mode 2031 (`CSI ? 996 n` / `CSI ? 997 n`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum ColorScheme {
    Light,
    #[default]
    Dark,
}

impl ColorScheme {
    pub(crate) const fn to_ffi(self) -> ffi::GhosttyColorScheme {
        match self {
            Self::Light => ffi::GHOSTTY_COLOR_SCHEME_LIGHT,
            Self::Dark => ffi::GHOSTTY_COLOR_SCHEME_DARK,
        }
    }
}

/// Theme colors applied to a [`Terminal`] (from Omarchy live theme or Rex `rex1;` `theme` APC).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalTheme {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    /// Optional sparse overrides `(palette_index, rgb)` over Ghostty's default 256-color palette.
    pub palette_overrides: Vec<(u8, Rgb)>,
    pub scheme: Option<ColorScheme>,
}

/// Active screen buffer of a [`Terminal`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub enum ActiveScreen {
    #[default]
    Primary,
    Alternate,
}

impl ActiveScreen {
    pub(crate) const fn from_ffi(raw: ffi::GhosttyTerminalScreen) -> Self {
        match raw {
            ffi::GHOSTTY_TERMINAL_SCREEN_ALTERNATE => Self::Alternate,
            _ => Self::Primary,
        }
    }

    #[cfg(test)]
    pub(crate) const fn as_tla_name(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::Alternate => "Alt",
        }
    }
}

/// Fail-closed authentication policy for in-band `rex1;<nonce>;<json>` APC control messages.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum RexApcAuth {
    /// Reject all `rex1;` APCs (fail-closed default when no server nonce is established).
    #[default]
    Disabled,
    /// Accept only `rex1;<nonce>;<json>` APCs whose nonce matches the configured `u64`.
    RequireNonce(u64),
}

impl RexApcAuth {
    pub const fn from_channel_nonce(nonce: Option<u64>) -> Self {
        match nonce {
            Some(n) => Self::RequireNonce(n),
            None => Self::Disabled,
        }
    }
}

/// Explicit DEC 2026 synchronized-output render-hold state machine.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum RenderHold {
    /// No synchronized output frame is holding renders.
    #[default]
    Inactive,
    /// Synchronized output hold started at `since`; auto-releases after [`RENDER_HOLD_SAFETY_TIMEOUT`].
    Active { since: Instant },
    /// Hold was force-released by timeout, scroll, or explicit clear while DEC 2026 stayed latched.
    ForceReleased,
}

/// Configuration for creating or restoring a [`Terminal`].
#[derive(Debug, Clone)]
pub struct TerminalConfig {
    pub kitty_image_storage_limit: u64,
    /// Allow Kitty graphics file-medium (`t=f`) loading from the local filesystem.
    ///
    /// Defaults to `false` (safe for remote/untrusted blocks); enable only for trusted local host
    /// blocks.
    pub kitty_image_medium_file: bool,
    pub unknown_max_bytes: usize,
    pub compress_history: bool,
    pub scrollback_max_bytes: Option<usize>,
    pub initial_scheme: ColorScheme,
    /// Optional Rex `/api/data` `WELCOME.channel_nonce` used to authenticate `rex1;<nonce>;<json>` APCs.
    /// When `None`, `rex1;` APCs are rejected (fail-closed [`RexApcAuth::Disabled`]).
    pub channel_nonce: Option<u64>,
}

impl TerminalConfig {
    /// Returns the fail-closed [`RexApcAuth`] policy derived from `channel_nonce`.
    pub const fn rex_apc_auth(&self) -> RexApcAuth {
        RexApcAuth::from_channel_nonce(self.channel_nonce)
    }

    /// Returns a copy of this configuration with an explicit [`RexApcAuth`] policy.
    pub const fn with_rex_apc_auth(mut self, auth: RexApcAuth) -> Self {
        self.channel_nonce = match auth {
            RexApcAuth::Disabled => None,
            RexApcAuth::RequireNonce(n) => Some(n),
        };
        self
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            kitty_image_storage_limit: DEFAULT_KITTY_IMAGE_STORAGE_LIMIT,
            kitty_image_medium_file: false,
            unknown_max_bytes: DEFAULT_UNKNOWN_MAX_BYTES,
            compress_history: true,
            scrollback_max_bytes: None,
            initial_scheme: ColorScheme::Dark,
            channel_nonce: None,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScrollViewport {
    Top,
    Bottom,
    Delta(isize),
    Row(usize),
    DeltaPrompt(isize),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct Scrollbar {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CompressionResult {
    Unsupported,
    Pending,
    Complete,
}

/// Application-requested mouse pointer shape (OSC 22).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct MouseShape(pub i32);

/// Authenticated in-band Rex control APC (`ESC _ rex1;<nonce>;<json> ESC \`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RexControlApc {
    Resize {
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        owner: Option<String>,
    },
    Theme {
        foreground: Option<String>,
        background: Option<String>,
        cursor: Option<String>,
        palette: Vec<String>,
        scheme: Option<String>,
    },
    ChildExited {
        exit_code: i32,
    },
    Unknown {
        kind: String,
        raw_json: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RexControlApcWire {
    Resize {
        cols: u16,
        rows: u16,
        #[serde(default)]
        cell_width_px: u32,
        #[serde(default)]
        cell_height_px: u32,
        #[serde(default)]
        owner: Option<String>,
    },
    Theme {
        #[serde(default)]
        foreground: Option<String>,
        #[serde(default)]
        background: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        palette: Vec<String>,
        #[serde(default)]
        scheme: Option<String>,
    },
    ChildExited {
        exit_code: i32,
    },
}

impl RexControlApc {
    /// Converts a `RexControlApc::Theme` into a [`TerminalTheme`] ready for [`Terminal::set_theme`].
    pub fn to_terminal_theme(&self) -> Option<TerminalTheme> {
        let Self::Theme {
            foreground,
            background,
            cursor,
            palette,
            scheme,
        } = self
        else {
            return None;
        };
        let mut overrides = Vec::with_capacity(palette.len());
        for entry in palette {
            let mut idx: u8 = 0;
            let mut rgb = ffi::GhosttyColorRgb::default();
            // SAFETY: `entry` is a valid UTF-8 byte slice.
            let rc = unsafe {
                ffi::ghostty_color_parse_palette_entry(
                    entry.as_ptr().cast::<c_char>(),
                    entry.len(),
                    &raw mut idx,
                    &raw mut rgb,
                )
            };
            if rc == ffi::GHOSTTY_SUCCESS {
                overrides.push((idx, Rgb::from_ffi(rgb)));
            }
        }
        let parsed_scheme = match scheme.as_deref() {
            Some("light") => Some(ColorScheme::Light),
            Some("dark") => Some(ColorScheme::Dark),
            _ => None,
        };
        Some(TerminalTheme {
            foreground: foreground.as_deref().and_then(Rgb::parse),
            background: background.as_deref().and_then(Rgb::parse),
            cursor: cursor.as_deref().and_then(Rgb::parse),
            palette_overrides: overrides,
            scheme: parsed_scheme,
        })
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ProgramStatusKind {
    None,
    Permission,
    Question,
    Auth,
}

/// Validated OSC 7501 program status payload eliminating illegal `(state, kind, progress)` tuples.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ValidatedProgramStatus {
    Idle,
    Working { progress: Option<u8> },
    Done,
    Blocked { kind: ProgramStatusKind },
    Error,
    Clear,
}

/// Parsed OSC 7501 program status callback report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusReport {
    pub state: ProgramStatusState,
    pub kind: ProgramStatusKind,
    pub progress: Option<u8>,
    pub id: String,
    pub app: String,
    pub title: String,
    pub message: String,
}

impl ProgramStatusReport {
    /// Returns a validated typed view where `progress` (`0..=100`) only exists for `Working`
    /// and `kind` only exists for `Blocked`.
    pub fn validated(&self) -> ValidatedProgramStatus {
        match self.state {
            ProgramStatusState::Idle => ValidatedProgramStatus::Idle,
            ProgramStatusState::Working => ValidatedProgramStatus::Working {
                progress: self.progress.map(|p| p.min(100)),
            },
            ProgramStatusState::Done => ValidatedProgramStatus::Done,
            ProgramStatusState::Blocked => ValidatedProgramStatus::Blocked { kind: self.kind },
            ProgramStatusState::Error => ValidatedProgramStatus::Error,
            ProgramStatusState::Clear => ValidatedProgramStatus::Clear,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

/// Validated OSC 9;4 progress payload eliminating illegal `(state, progress)` combinations.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ValidatedProgress {
    Remove,
    Set(u8),
    Error(Option<u8>),
    Indeterminate,
    Pause(Option<u8>),
}

impl ValidatedProgress {
    pub fn from_raw(state: ProgressState, progress: Option<u8>) -> Self {
        let clamped = progress.map(|p| p.min(100));
        match state {
            ProgressState::Remove => Self::Remove,
            ProgressState::Set => Self::Set(clamped.unwrap_or(0)),
            ProgressState::Error => Self::Error(clamped),
            ProgressState::Indeterminate => Self::Indeterminate,
            ProgressState::Pause => Self::Pause(clamped),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ClipboardLocation {
    Standard,
    Selection,
    Primary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub mime: String,
    pub data: Vec<u8>,
}

/// Asynchronous terminal events captured by C callbacks during `Terminal::write()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    RexApc(RexControlApc),
    ProgramStatus(ProgramStatusReport),
    DesktopNotification {
        title: String,
        body: String,
    },
    ProgressReport {
        state: ProgressState,
        progress: Option<u8>,
    },
    ClipboardWrite {
        location: ClipboardLocation,
        entries: Vec<ClipboardEntry>,
    },
    TitleChanged(String),
    PwdChanged(String),
    Bell,
    RenderHoldChanged(bool),
    /// Unknown OSC (such as OSC 7577 program resume or custom extensions).
    UnknownOsc {
        content: String,
        truncated: bool,
    },
}

// ---------------------------------------------------------------------------
// Terminal internal state & C callbacks
// ---------------------------------------------------------------------------

struct TerminalCallbackState {
    rex_apc_auth: RexApcAuth,
    color_scheme: ColorScheme,
    render_hold: RenderHold,
    events: Vec<TerminalEvent>,
}

/// Strictly proper 0-based inclusive sub-screen scroll region (`top < bottom < term_rows`,
/// excluding the full viewport `0..term_rows - 1`).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct SubScrollRegion {
    top: u16,
    bottom: u16,
}

impl SubScrollRegion {
    fn new(top: u16, bottom: u16, term_rows: u16) -> Option<Self> {
        if term_rows < 2 || top >= bottom || bottom >= term_rows {
            return None;
        }
        if top == 0 && bottom + 1 >= term_rows {
            return None;
        }
        Some(Self { top, bottom })
    }

    const fn as_tuple(self) -> (u16, u16) {
        (self.top, self.bottom)
    }
}

/// Mutually exclusive CSI prefix/intermediate modifier class for DECSTBM/DECSTR/alt-screen.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum CsiModifier {
    None,
    /// Leading `?` DEC private mode prefix (`CSI ? ... h/l`).
    Private,
    /// Single `!` intermediate (`CSI ! p` DECSTR).
    Bang,
    /// Any other prefix/intermediate combination (e.g. `>`, `<`, `=`, `$`, `? !`) that cannot
    /// match DECSTBM, DECSTR, or DEC private alt-screen switches.
    Other,
}

/// Compact CSI parameter accumulator carried exclusively inside [`DecstbmParseState::Csi`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct CsiAccum {
    p0: u16,
    p1: u16,
    cur: u16,
    param_idx: u8,
    has_digit: bool,
    saw_alt_mode: bool,
    modifier: CsiModifier,
}

impl CsiAccum {
    const fn new() -> Self {
        Self {
            p0: 0,
            p1: 0,
            cur: 0,
            param_idx: 0,
            has_digit: false,
            saw_alt_mode: false,
            modifier: CsiModifier::None,
        }
    }

    #[inline(always)]
    fn push_digit(&mut self, digit: u8) {
        self.cur = self.cur.saturating_mul(10).saturating_add(u16::from(digit));
        self.has_digit = true;
    }

    #[inline(always)]
    fn finish_param(&mut self) {
        let val = if self.has_digit { self.cur } else { 0 };
        if self.param_idx == 0 {
            self.p0 = val;
        } else if self.param_idx == 1 {
            self.p1 = val;
        }
        if self.modifier == CsiModifier::Private && matches!(val, 47 | 1047 | 1049) {
            self.saw_alt_mode = true;
        }
        self.param_idx = self.param_idx.saturating_add(1);
        self.cur = 0;
        self.has_digit = false;
    }

    #[inline(always)]
    fn finalize(&mut self) {
        if self.has_digit {
            self.finish_param();
        }
    }
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
enum DecstbmParseState {
    #[default]
    Ground,
    Esc,
    Csi(CsiAccum),
    /// Inside an OSC string (`ESC ] ...`): terminated by BEL (`0x07`) or ST (`ESC \`).
    Osc {
        saw_esc: bool,
    },
    /// Inside DCS/APC/PM/SOS (`ESC P`/`_`/`^`/`X`): terminated ONLY by ST (`ESC \`), NOT BEL.
    StString {
        saw_esc: bool,
    },
}

/// Zero-allocation incremental parser tracking primary-screen DECSTBM (`CSI Pt ; Pb r`)
/// vertical scroll regions across live VT byte chunks so the renderer can clip fixed Kitty
/// placements inside scrolling TUI regions without alt-screen DECSTBM sequences clobbering
/// primary-screen state.
#[derive(Debug, Default)]
struct ScrollRegionTracker {
    /// Active 0-based inclusive `(top, bottom)` scroll region on the primary screen, if strictly
    /// smaller than the full viewport.
    region: Option<SubScrollRegion>,
    /// Tracks whether the byte stream is currently on the alternate screen (`CSI ? 47/1047/1049 h/l`)
    /// so DECSTBM/DECSTR inside alt-screen apps (`nvim`/`less`) never clobber primary margins.
    in_alt_screen: bool,
    state: DecstbmParseState,
}

impl ScrollRegionTracker {
    fn from_raw_state(region: Option<(u16, u16)>, term_rows: u16, active: ActiveScreen) -> Self {
        Self {
            region: region.and_then(|(t, b)| SubScrollRegion::new(t, b, term_rows)),
            in_alt_screen: active == ActiveScreen::Alternate,
            state: DecstbmParseState::Ground,
        }
    }

    fn region_tuple(&self) -> Option<(u16, u16)> {
        self.region.map(SubScrollRegion::as_tuple)
    }

    fn sync_from_terminal(&mut self, raw: ffi::GhosttyTerminal) {
        let active = query_active_screen_locked(raw);
        self.in_alt_screen = active == ActiveScreen::Alternate;
        if active == ActiveScreen::Primary {
            let rows = query_rows_locked(raw);
            self.region = query_initial_scroll_region(raw)
                .and_then(|(t, b)| SubScrollRegion::new(t, b, rows));
        }
    }

    fn feed(&mut self, bytes: &[u8], term_rows: u16) {
        let len = bytes.len();
        let mut i = 0;
        while i < len {
            match &mut self.state {
                DecstbmParseState::Ground => {
                    let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
                        return;
                    };
                    i += rel + 1;
                    self.state = DecstbmParseState::Esc;
                }
                DecstbmParseState::Esc => {
                    let b = bytes[i];
                    i += 1;
                    match b {
                        b'[' => {
                            // Fast-skip complete CSI sequences whose final byte cannot affect
                            // DECSTBM (`r`), DECSTR (`!p`), or alt-screen (`?47/1047/1049 h/l`),
                            // such as dense SGR (`m`) / cursor (`H`/`K`) streams.
                            let mut j = i;
                            while j < len && bytes[j].wrapping_sub(0x20) < 0x20 {
                                j += 1;
                            }
                            if j < len {
                                let final_b = bytes[j];
                                if final_b.wrapping_sub(0x40) < 0x3f
                                    && !matches!(final_b, b'r' | b'p' | b'h' | b'l')
                                {
                                    i = j + 1;
                                    self.state = DecstbmParseState::Ground;
                                    continue;
                                }
                            }
                            self.state = DecstbmParseState::Csi(CsiAccum::new());
                        }
                        b']' => {
                            self.state = DecstbmParseState::Osc { saw_esc: false };
                        }
                        b'P' | b'_' | b'^' | b'X' => {
                            self.state = DecstbmParseState::StString { saw_esc: false };
                        }
                        b'c' => {
                            // RIS (Full Reset) resets both screen and primary scroll region.
                            self.in_alt_screen = false;
                            self.region = None;
                            self.state = DecstbmParseState::Ground;
                        }
                        0x1b => {
                            self.state = DecstbmParseState::Esc;
                        }
                        _ => {
                            self.state = DecstbmParseState::Ground;
                        }
                    }
                }
                DecstbmParseState::Osc { saw_esc } => {
                    if *saw_esc {
                        let b = bytes[i];
                        i += 1;
                        match b {
                            b'\\' | 0x07 => self.state = DecstbmParseState::Ground,
                            0x1b => *saw_esc = true,
                            _ => *saw_esc = false,
                        }
                    } else {
                        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b || b == 0x07)
                        else {
                            return;
                        };
                        let found = bytes[i + rel];
                        i += rel + 1;
                        if found == 0x07 {
                            self.state = DecstbmParseState::Ground;
                        } else {
                            *saw_esc = true;
                        }
                    }
                }
                DecstbmParseState::StString { saw_esc } => {
                    if *saw_esc {
                        let b = bytes[i];
                        i += 1;
                        match b {
                            b'\\' => self.state = DecstbmParseState::Ground,
                            0x1b => *saw_esc = true,
                            _ => *saw_esc = false,
                        }
                    } else {
                        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
                            return;
                        };
                        i += rel + 1;
                        *saw_esc = true;
                    }
                }
                DecstbmParseState::Csi(acc) => {
                    let mut next_state: Option<DecstbmParseState> = None;
                    let mut action: Option<(u8, CsiAccum)> = None;
                    while i < len {
                        let b = bytes[i];
                        i += 1;
                        match b {
                            b'0'..=b'9' => {
                                acc.push_digit(b - b'0');
                            }
                            b';' => {
                                acc.finish_param();
                            }
                            b'?' => {
                                acc.modifier = if acc.modifier == CsiModifier::None
                                    && acc.param_idx == 0
                                    && !acc.has_digit
                                {
                                    CsiModifier::Private
                                } else {
                                    CsiModifier::Other
                                };
                            }
                            b'>' | b'<' | b'=' | b':' => {
                                acc.modifier = CsiModifier::Other;
                            }
                            b'!' => {
                                acc.modifier = if acc.modifier == CsiModifier::None {
                                    CsiModifier::Bang
                                } else {
                                    CsiModifier::Other
                                };
                            }
                            0x20..=0x2f => {
                                // Any other intermediate byte (e.g. `$` in DECCARA `CSI ... $ r`)
                                // disqualifies DECSTBM / DECSTR.
                                acc.modifier = CsiModifier::Other;
                            }
                            0x40..=0x7e => {
                                if matches!(b, b'r' | b'p' | b'h' | b'l') {
                                    acc.finalize();
                                    action = Some((b, *acc));
                                }
                                next_state = Some(DecstbmParseState::Ground);
                                break;
                            }
                            0x1b => {
                                next_state = Some(DecstbmParseState::Esc);
                                break;
                            }
                            _ => {
                                next_state = Some(DecstbmParseState::Ground);
                                break;
                            }
                        }
                    }
                    if let Some((final_b, done)) = action {
                        match (final_b, done.modifier) {
                            (b'r', CsiModifier::None) if !self.in_alt_screen => {
                                self.apply_decstbm(done.p0, done.p1, term_rows);
                            }
                            (b'p', CsiModifier::Bang) if !self.in_alt_screen => {
                                // DECSTR (`CSI ! p`) resets scroll margins on primary screen.
                                self.region = None;
                            }
                            (b'h', CsiModifier::Private) if done.saw_alt_mode => {
                                self.in_alt_screen = true;
                            }
                            (b'l', CsiModifier::Private) if done.saw_alt_mode => {
                                self.in_alt_screen = false;
                            }
                            _ => {}
                        }
                    }
                    if let Some(st) = next_state {
                        self.state = st;
                    }
                }
            }
        }
    }

    fn apply_decstbm(&mut self, p0: u16, p1: u16, term_rows: u16) {
        if term_rows < 2 {
            self.region = None;
            return;
        }
        let raw_top = if p0 > 0 { p0 } else { 1 };
        let raw_bottom = if p1 > 0 { p1.min(term_rows) } else { term_rows };
        // Per VT100/Ghostty: invalid DECSTBM (`top >= bottom`) is ignored and preserves the
        // existing scrolling region rather than clearing it.
        if raw_top >= raw_bottom {
            return;
        }
        let top0 = raw_top - 1;
        let bottom0 = raw_bottom - 1;
        self.region = SubScrollRegion::new(top0, bottom0, term_rows);
    }
}

fn query_active_screen_locked(raw: ffi::GhosttyTerminal) -> ActiveScreen {
    let mut screen: ffi::GhosttyTerminalScreen = ffi::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
    // SAFETY: Caller holds `TerminalInner` mutex.
    let rc = unsafe {
        ffi::ghostty_terminal_get(
            raw,
            ffi::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
            (&raw mut screen).cast(),
        )
    };
    if rc == ffi::GHOSTTY_SUCCESS {
        ActiveScreen::from_ffi(screen)
    } else {
        ActiveScreen::Primary
    }
}

fn query_rows_locked(raw: ffi::GhosttyTerminal) -> u16 {
    let mut rows: u16 = 0;
    // SAFETY: Caller holds `TerminalInner` mutex.
    let rc = unsafe {
        ffi::ghostty_terminal_get(raw, ffi::GHOSTTY_TERMINAL_DATA_ROWS, (&raw mut rows).cast())
    };
    if rc == ffi::GHOSTTY_SUCCESS { rows } else { 0 }
}

/// Queries the terminal's active DECSTBM scrolling region once via `libghostty-vt`'s VT formatter
/// (restricted to a 1-cell selection so formatting only emits the tiny trailing `\x1b[t;br`).
fn query_initial_scroll_region(raw: ffi::GhosttyTerminal) -> Option<(u16, u16)> {
    let mut rows: u16 = 0;
    // SAFETY: Caller owns/locks `raw`.
    let rc_r = unsafe {
        ffi::ghostty_terminal_get(raw, ffi::GHOSTTY_TERMINAL_DATA_ROWS, (&raw mut rows).cast())
    };
    if rc_r != ffi::GHOSTTY_SUCCESS || rows < 2 {
        return None;
    }

    // Restrict formatting to a single cell so even terminals with 100k scrollback lines run in ~µs.
    let mut cell_ref = ffi::GhosttyGridRef::default();
    let have_ref = unsafe {
        ffi::ghostty_terminal_grid_ref(raw, ffi::GhosttyPoint::active(0, 0), &raw mut cell_ref)
    } == ffi::GHOSTTY_SUCCESS;
    let one_cell_sel = ffi::GhosttySelection {
        start: cell_ref,
        end: cell_ref,
        rectangle: false,
    };

    let mut formatter: ffi::GhosttyFormatter = ptr::null_mut();
    // SAFETY: `raw` is live and locked.
    let rc = unsafe { ffi::ghostty_formatter_terminal_new(ptr::null(), &raw mut formatter, raw) };
    if rc != ffi::GHOSTTY_SUCCESS || formatter.is_null() {
        return None;
    }

    let emit = ffi::GHOSTTY_FORMATTER_FORMAT_VT;
    let trim = true;
    let extras = ffi::GHOSTTY_FORMATTER_EXTRA_SCROLLING_REGION;
    // SAFETY: Option pointers match documented types in `formatter.h`.
    let opts_ok = unsafe {
        let ok_emit = ffi::ghostty_formatter_set(
            formatter,
            ffi::GHOSTTY_FORMATTER_OPT_EMIT,
            (&raw const emit).cast(),
        ) == ffi::GHOSTTY_SUCCESS;
        let ok_trim = ffi::ghostty_formatter_set(
            formatter,
            ffi::GHOSTTY_FORMATTER_OPT_TRIM,
            (&raw const trim).cast(),
        ) == ffi::GHOSTTY_SUCCESS;
        let ok_extras = ffi::ghostty_formatter_set(
            formatter,
            ffi::GHOSTTY_FORMATTER_OPT_EXTRAS,
            (&raw const extras).cast(),
        ) == ffi::GHOSTTY_SUCCESS;
        let ok_sel = if have_ref {
            ffi::ghostty_formatter_set(
                formatter,
                ffi::GHOSTTY_FORMATTER_OPT_SELECTION,
                (&raw const one_cell_sel).cast(),
            ) == ffi::GHOSTTY_SUCCESS
        } else {
            true
        };
        ok_emit && ok_trim && ok_extras && ok_sel
    };
    if !opts_ok {
        unsafe { ffi::ghostty_formatter_free(formatter) };
        return None;
    }

    let mut buf = [0u8; 512];
    let mut written: usize = 0;
    let rc_fmt = unsafe {
        ffi::ghostty_formatter_format_buf(formatter, buf.as_mut_ptr(), buf.len(), &raw mut written)
    };
    let slice: Vec<u8> = if rc_fmt == ffi::GHOSTTY_SUCCESS {
        buf[..written].to_vec()
    } else if rc_fmt == ffi::GHOSTTY_OUT_OF_SPACE && written > 0 && written <= 64 * 1024 {
        let mut heap = vec![0u8; written];
        let mut actual = 0;
        let rc2 = unsafe {
            ffi::ghostty_formatter_format_buf(
                formatter,
                heap.as_mut_ptr(),
                heap.len(),
                &raw mut actual,
            )
        };
        if rc2 == ffi::GHOSTTY_SUCCESS {
            heap.truncate(actual);
            heap
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    unsafe { ffi::ghostty_formatter_free(formatter) };

    let mut tracker = ScrollRegionTracker::default();
    tracker.feed(&slice, rows);
    tracker.region_tuple()
}

pub(crate) struct TerminalInner {
    pub(crate) raw: ffi::GhosttyTerminal,
    /// Raw heap pointer passed via `GHOSTTY_TERMINAL_OPT_USERDATA`.
    /// Stored as `*mut` rather than `Box` so taking `&mut TerminalInner` during
    /// `ghostty_terminal_vt_write` never retags/invalidates the `userdata` pointer under
    /// Stacked/Tree Borrows when C callbacks mutate `TerminalCallbackState`.
    /// Freed strictly AFTER `ghostty_terminal_free` in `Drop`.
    cb_state: *mut TerminalCallbackState,
    scroll_region: ScrollRegionTracker,
    #[cfg(test)]
    on_drop_begin: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    on_drop_finish: Option<Box<dyn FnOnce() + Send>>,
}

impl TerminalInner {
    /// Borrows `TerminalCallbackState` while no C callback is executing on `self.raw`.
    fn cb_state(&self) -> &TerminalCallbackState {
        // SAFETY: `self.cb_state` is exclusively owned by `self` and valid until `Drop`.
        unsafe { &*self.cb_state }
    }

    /// Mutably borrows `TerminalCallbackState` while no C callback is executing on `self.raw`.
    fn cb_state_mut(&mut self) -> &mut TerminalCallbackState {
        // SAFETY: Exclusive `&mut self` borrow with no active C callback.
        unsafe { &mut *self.cb_state }
    }
}

// SAFETY: `TerminalInner` exclusively owns `raw` (`GhosttyTerminal`) and `cb_state` and is only
// ever accessed through `parking_lot::Mutex<TerminalInner>`, serializing all C calls.
unsafe impl Send for TerminalInner {}

impl Drop for TerminalInner {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(cb) = self.on_drop_begin.take() {
            cb();
        }
        // SAFETY: Free `GhosttyTerminal` strictly BEFORE freeing `cb_state` so `userdata` is
        // valid throughout C teardown.
        unsafe {
            ffi::ghostty_terminal_free(self.raw);
            drop(Box::from_raw(self.cb_state));
        }
        #[cfg(test)]
        if let Some(cb) = self.on_drop_finish.take() {
            cb();
        }
    }
}

unsafe fn ghostty_str_to_string(s: ffi::GhosttyString) -> String {
    if s.ptr.is_null() || s.len == 0 {
        return String::new();
    }
    // SAFETY: Caller guarantees borrowed `GhosttyString` is valid for this callback duration.
    let bytes = unsafe { std::slice::from_raw_parts(s.ptr, s.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

unsafe extern "C" fn cb_unknown_sequence(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    seq: *const ffi::GhosttyTerminalUnknownSequence,
) {
    if userdata.is_null() || seq.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `userdata` points to pinned `TerminalCallbackState`; `seq` is valid for callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let seq = unsafe { &*seq };
        match seq.tag {
            ffi::GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE_APC => {
                // SAFETY: `tag == APC` selects the `apc` union arm.
                let apc = unsafe { seq.value.apc };
                if apc.truncated || apc.content.ptr.is_null() || apc.content.len == 0 {
                    return;
                }
                let bytes = unsafe { std::slice::from_raw_parts(apc.content.ptr, apc.content.len) };
                let Ok(text) = std::str::from_utf8(bytes) else {
                    return;
                };
                if let Some(rest) = text.strip_prefix("rex1;") {
                    let Some((nonce_str, json_str)) = rest.split_once(';') else {
                        return;
                    };
                    let Ok(nonce) = nonce_str.parse::<u64>() else {
                        return;
                    };
                    match state.rex_apc_auth {
                        RexApcAuth::Disabled => {
                            tracing::warn!(
                                "ignoring unauthenticated rex1 APC while RexApcAuth::Disabled"
                            );
                            return;
                        }
                        RexApcAuth::RequireNonce(expected) if nonce != expected => {
                            tracing::warn!(
                                received = nonce,
                                "ignoring spoofed rex1 APC with mismatched channel_nonce"
                            );
                            return;
                        }
                        RexApcAuth::RequireNonce(_) => {}
                    }
                    let parsed = match serde_json::from_str::<RexControlApcWire>(json_str) {
                        Ok(RexControlApcWire::Resize {
                            cols,
                            rows,
                            cell_width_px,
                            cell_height_px,
                            owner,
                        }) => RexControlApc::Resize {
                            cols,
                            rows,
                            cell_width_px,
                            cell_height_px,
                            owner,
                        },
                        Ok(RexControlApcWire::Theme {
                            foreground,
                            background,
                            cursor,
                            palette,
                            scheme,
                        }) => RexControlApc::Theme {
                            foreground,
                            background,
                            cursor,
                            palette,
                            scheme,
                        },
                        Ok(RexControlApcWire::ChildExited { exit_code }) => {
                            RexControlApc::ChildExited { exit_code }
                        }
                        Err(_) => {
                            let kind = serde_json::from_str::<serde_json::Value>(json_str)
                                .ok()
                                .and_then(|v| v.get("type")?.as_str().map(str::to_owned))
                                .unwrap_or_else(|| "unknown".to_owned());
                            RexControlApc::Unknown {
                                kind,
                                raw_json: json_str.to_owned(),
                            }
                        }
                    };
                    state.events.push(TerminalEvent::RexApc(parsed));
                }
            }
            ffi::GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE_OSC => {
                // SAFETY: `tag == OSC` selects the `osc` union arm.
                let osc = unsafe { seq.value.osc };
                let content = unsafe { ghostty_str_to_string(osc.content) };
                state.events.push(TerminalEvent::UnknownOsc {
                    content,
                    truncated: osc.truncated,
                });
            }
            _ => {}
        }
    });
}

unsafe extern "C" fn cb_program_status(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const ffi::GhosttyTerminalProgramStatus,
) {
    if userdata.is_null() || report.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid `TerminalCallbackState` and `GhosttyTerminalProgramStatus` for callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let r = unsafe { &*report };
        let st = match r.state {
            ffi::GHOSTTY_PROGRAM_STATUS_STATE_IDLE => ProgramStatusState::Idle,
            ffi::GHOSTTY_PROGRAM_STATUS_STATE_WORKING => ProgramStatusState::Working,
            ffi::GHOSTTY_PROGRAM_STATUS_STATE_DONE => ProgramStatusState::Done,
            ffi::GHOSTTY_PROGRAM_STATUS_STATE_BLOCKED => ProgramStatusState::Blocked,
            ffi::GHOSTTY_PROGRAM_STATUS_STATE_ERROR => ProgramStatusState::Error,
            _ => ProgramStatusState::Clear,
        };
        let kind = if st == ProgramStatusState::Blocked {
            match r.kind {
                ffi::GHOSTTY_PROGRAM_STATUS_KIND_PERMISSION => ProgramStatusKind::Permission,
                ffi::GHOSTTY_PROGRAM_STATUS_KIND_QUESTION => ProgramStatusKind::Question,
                ffi::GHOSTTY_PROGRAM_STATUS_KIND_AUTH => ProgramStatusKind::Auth,
                _ => ProgramStatusKind::None,
            }
        } else {
            ProgramStatusKind::None
        };
        let progress = if st == ProgramStatusState::Working && r.progress >= 0 {
            Some((r.progress as u8).min(100))
        } else {
            None
        };
        state
            .events
            .push(TerminalEvent::ProgramStatus(ProgramStatusReport {
                state: st,
                kind,
                progress,
                id: unsafe { ghostty_str_to_string(r.id) },
                app: unsafe { ghostty_str_to_string(r.app) },
                title: unsafe { ghostty_str_to_string(r.title) },
                message: unsafe { ghostty_str_to_string(r.message) },
            }));
    });
}

unsafe extern "C" fn cb_desktop_notification(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    notif: *const ffi::GhosttyTerminalDesktopNotification,
) {
    if userdata.is_null() || notif.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid pointers during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let n = unsafe { &*notif };
        state.events.push(TerminalEvent::DesktopNotification {
            title: unsafe { ghostty_str_to_string(n.title) },
            body: unsafe { ghostty_str_to_string(n.body) },
        });
    });
}

unsafe extern "C" fn cb_progress_report(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const ffi::GhosttyTerminalProgressReport,
) {
    if userdata.is_null() || report.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid pointers during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let r = unsafe { &*report };
        let ps = match r.state {
            ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => ProgressState::Remove,
            ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_SET => ProgressState::Set,
            ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => ProgressState::Error,
            ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => ProgressState::Indeterminate,
            _ => ProgressState::Pause,
        };
        let progress = match ps {
            ProgressState::Remove | ProgressState::Indeterminate => None,
            ProgressState::Set => Some(if r.progress >= 0 {
                (r.progress as u8).min(100)
            } else {
                0
            }),
            ProgressState::Error | ProgressState::Pause => {
                (r.progress >= 0).then_some((r.progress as u8).min(100))
            }
        };
        state.events.push(TerminalEvent::ProgressReport {
            state: ps,
            progress,
        });
    });
}

unsafe extern "C" fn cb_clipboard_write(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    write: *const ffi::GhosttyClipboardWrite,
) {
    if userdata.is_null() || write.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `write` and its `contents` slice are borrowed for this synchronous callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let w = unsafe { &*write };
        let location = match w.location {
            ffi::GHOSTTY_CLIPBOARD_LOCATION_SELECTION => ClipboardLocation::Selection,
            ffi::GHOSTTY_CLIPBOARD_LOCATION_PRIMARY => ClipboardLocation::Primary,
            _ => ClipboardLocation::Standard,
        };
        let mut entries = Vec::with_capacity(w.contents_len);
        if !w.contents.is_null() && w.contents_len > 0 {
            let slice = unsafe { std::slice::from_raw_parts(w.contents, w.contents_len) };
            for item in slice {
                let mime = unsafe { ghostty_str_to_string(item.mime) };
                let data = if item.data.ptr.is_null() || item.data.len == 0 {
                    Vec::new()
                } else {
                    unsafe { std::slice::from_raw_parts(item.data.ptr, item.data.len) }.to_vec()
                };
                entries.push(ClipboardEntry { mime, data });
            }
        }
        state
            .events
            .push(TerminalEvent::ClipboardWrite { location, entries });

        // Must answer synchronously within the callback (`terminal.h:1050-1054`).
        if let Some(reply_fn) = w.reply {
            let reply = ffi::GhosttyClipboardWriteReply {
                size: std::mem::size_of::<ffi::GhosttyClipboardWriteReply>(),
                result: ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS,
                remember: false,
            };
            unsafe { reply_fn(write, &raw const reply) };
        }
    });
}

unsafe extern "C" fn cb_title_changed(term: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid `userdata` and `term` during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let mut s = ffi::GhosttyString {
            ptr: ptr::null(),
            len: 0,
        };
        let rc = unsafe {
            ffi::ghostty_terminal_get(term, ffi::GHOSTTY_TERMINAL_DATA_TITLE, (&raw mut s).cast())
        };
        if rc == ffi::GHOSTTY_SUCCESS {
            let title = unsafe { ghostty_str_to_string(s) };
            state.events.push(TerminalEvent::TitleChanged(title));
        }
    });
}

unsafe extern "C" fn cb_pwd_changed(term: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid `userdata` and `term` during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        let mut s = ffi::GhosttyString {
            ptr: ptr::null(),
            len: 0,
        };
        let rc = unsafe {
            ffi::ghostty_terminal_get(term, ffi::GHOSTTY_TERMINAL_DATA_PWD, (&raw mut s).cast())
        };
        if rc == ffi::GHOSTTY_SUCCESS {
            let pwd = unsafe { ghostty_str_to_string(s) };
            state.events.push(TerminalEvent::PwdChanged(pwd));
        }
    });
}

unsafe extern "C" fn cb_bell(_term: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid `userdata` during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        state.events.push(TerminalEvent::Bell);
    });
}

unsafe extern "C" fn cb_render_hold(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    held: bool,
) {
    if userdata.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Valid `userdata` during callback.
        let state = unsafe { &mut *userdata.cast::<TerminalCallbackState>() };
        if held {
            match state.render_hold {
                RenderHold::Inactive => {
                    state.render_hold = RenderHold::Active {
                        since: Instant::now(),
                    };
                    state.events.push(TerminalEvent::RenderHoldChanged(true));
                }
                // Never reset `since` on repeated `CSI ? 2026 h` so the 1000ms safety cap
                // cannot be extended indefinitely; stay released if already force-released.
                RenderHold::Active { .. } | RenderHold::ForceReleased => {}
            }
        } else {
            match state.render_hold {
                RenderHold::Active { .. } => {
                    state.render_hold = RenderHold::Inactive;
                    state.events.push(TerminalEvent::RenderHoldChanged(false));
                }
                RenderHold::ForceReleased => {
                    state.render_hold = RenderHold::Inactive;
                }
                RenderHold::Inactive => {}
            }
        }
    });
}

unsafe extern "C" fn cb_color_scheme(
    _term: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    out_scheme: *mut ffi::GhosttyColorScheme,
) -> bool {
    if userdata.is_null() || out_scheme.is_null() {
        return false;
    }
    // SAFETY: `userdata` is valid and `out_scheme` is non-null.
    let state = unsafe { &*userdata.cast::<TerminalCallbackState>() };
    unsafe { *out_scheme = state.color_scheme.to_ffi() };
    true
}

// ---------------------------------------------------------------------------
// Safe `Terminal` handle
// ---------------------------------------------------------------------------

/// Safe, thread-safe (`Send + Sync`) wrapper around `GhosttyTerminal`.
///
/// Cloning a `Terminal` cheaply clones its internal `Arc<Mutex<_>>` handle so IO/VT threads
/// and the GPU render thread can share it safely with microsecond lock durations.
#[derive(Clone)]
pub struct Terminal {
    pub(crate) inner: Arc<Mutex<TerminalInner>>,
}

// SAFETY: Every access to `GhosttyTerminal` is strictly serialized by `parking_lot::Mutex`.
unsafe impl Send for Terminal {}
unsafe impl Sync for Terminal {}

impl Terminal {
    /// Creates a new `cols x rows` terminal with PNG decoding, Kitty storage limit,
    /// `WRITE_PTY = NULL`, `rex1` APC extraction, OSC callbacks, and DEC 2026 render hold.
    pub fn new(cols: u16, rows: u16, config: TerminalConfig) -> Result<Self, VtError> {
        init_sys();
        let mut raw: ffi::GhosttyTerminal = ptr::null_mut();
        // SAFETY: NULL allocator selects default allocator.
        let rc = unsafe { ffi::ghostty_terminal_new(ptr::null(), &raw mut raw, cols, rows) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        match Self::configure_raw(raw, config) {
            Ok(term) => Ok(term),
            Err(err) => {
                // SAFETY: `configure_raw` does not free `raw` on error so callers with
                // ordering constraints (like `SnapshotDecoder`) can free their handle first.
                unsafe { ffi::ghostty_terminal_free(raw) };
                Err(err)
            }
        }
    }

    /// Configures an existing `raw` `GhosttyTerminal` WITHOUT freeing `raw` on error, so callers
    /// such as `SnapshotDecoder` can guarantee `ghostty_snapshot_decoder_free` runs BEFORE
    /// `ghostty_terminal_free(raw)` (`snapshot.h:616-620`).
    pub(crate) fn configure_raw(
        raw: ffi::GhosttyTerminal,
        config: TerminalConfig,
    ) -> Result<Self, VtError> {
        init_sys();
        let cb_state = Box::into_raw(Box::new(TerminalCallbackState {
            rex_apc_auth: config.rex_apc_auth(),
            color_scheme: config.initial_scheme,
            render_hold: RenderHold::Inactive,
            events: Vec::new(),
        }));
        let userdata_ptr = cb_state.cast::<c_void>();

        let cleanup_cb = |raw_term: ffi::GhosttyTerminal, ptr: *mut TerminalCallbackState| {
            // SAFETY: Clear userdata pointer on `raw_term` before freeing `cb_state` so `raw_term`
            // never holds a dangling pointer during subsequent cleanup.
            unsafe {
                let _ = ffi::ghostty_terminal_set(
                    raw_term,
                    ffi::GHOSTTY_TERMINAL_OPT_USERDATA,
                    ptr::null(),
                );
                drop(Box::from_raw(ptr));
            }
        };

        // SAFETY: All function pointers match exact C callback typedefs in `terminal.h`, and
        // `userdata_ptr` points to raw-allocated `cb_state` freed strictly after `raw`.
        unsafe {
            let limit = config.kitty_image_storage_limit;
            let medium_file = config.kitty_image_medium_file;
            let max_unk = config.unknown_max_bytes;

            let required_opts: [(ffi::GhosttyTerminalOption, *const c_void); 15] = [
                // Explicitly set WRITE_PTY = NULL so client never sends duplicate replies to Rex server!
                (ffi::GHOSTTY_TERMINAL_OPT_WRITE_PTY, ptr::null()),
                (ffi::GHOSTTY_TERMINAL_OPT_USERDATA, userdata_ptr.cast()),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                    (&raw const limit).cast(),
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                    (&raw const medium_file).cast(),
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES,
                    (&raw const max_unk).cast(),
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE,
                    cb_unknown_sequence as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                    cb_program_status as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                    cb_desktop_notification as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                    cb_progress_report as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                    cb_clipboard_write as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                    cb_title_changed as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                    cb_pwd_changed as *const c_void,
                ),
                (ffi::GHOSTTY_TERMINAL_OPT_BELL, cb_bell as *const c_void),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                    cb_render_hold as *const c_void,
                ),
                (
                    ffi::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    cb_color_scheme as *const c_void,
                ),
            ];
            for (opt, val) in required_opts {
                let rc = ffi::ghostty_terminal_set(raw, opt, val);
                if rc != ffi::GHOSTTY_SUCCESS {
                    cleanup_cb(raw, cb_state);
                    return Err(VtError::Ffi(rc));
                }
            }

            if let Some(sb_bytes) = config.scrollback_max_bytes {
                let rc = ffi::ghostty_terminal_set(
                    raw,
                    ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                    (&raw const sb_bytes).cast(),
                );
                if rc != ffi::GHOSTTY_SUCCESS {
                    cleanup_cb(raw, cb_state);
                    return Err(VtError::Ffi(rc));
                }
            }
        }

        let rows = query_rows_locked(raw);
        let active = query_active_screen_locked(raw);
        let scroll_region = ScrollRegionTracker::from_raw_state(
            if active == ActiveScreen::Primary {
                query_initial_scroll_region(raw)
            } else {
                None
            },
            rows,
            active,
        );

        Ok(Self {
            inner: Arc::new(Mutex::new(TerminalInner {
                raw,
                cb_state,
                scroll_region,
                #[cfg(test)]
                on_drop_begin: None,
                #[cfg(test)]
                on_drop_finish: None,
            })),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_drop_hooks<F1, F2>(&self, on_begin: F1, on_finish: F2)
    where
        F1: FnOnce() + Send + 'static,
        F2: FnOnce() + Send + 'static,
    {
        let mut guard = self.inner.lock();
        guard.on_drop_begin = Some(Box::new(on_begin));
        guard.on_drop_finish = Some(Box::new(on_finish));
    }

    /// Configures the fail-closed [`RexApcAuth`] policy for `rex1;<nonce>;<json>` APCs.
    pub fn set_rex_apc_auth(&self, auth: RexApcAuth) {
        self.inner.lock().cb_state_mut().rex_apc_auth = auth;
    }

    /// Returns the active [`RexApcAuth`] policy.
    pub fn rex_apc_auth(&self) -> RexApcAuth {
        self.inner.lock().cb_state().rex_apc_auth
    }

    /// Enables or disables Kitty graphics file-medium (`t=f`) loading for this terminal.
    ///
    /// Should only be enabled for trusted local-host blocks; keep disabled (`false`) for remote
    /// blocks.
    pub fn set_kitty_image_medium_file(&self, enabled: bool) -> Result<(), VtError> {
        let guard = self.inner.lock();
        // SAFETY: `enabled` matches `bool *` for `GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE`.
        let rc = unsafe {
            ffi::ghostty_terminal_set(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                (&raw const enabled).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(())
    }

    /// Queries whether Kitty graphics file-medium (`t=f`) loading is currently enabled.
    pub fn kitty_image_medium_file(&self) -> Result<bool, VtError> {
        let guard = self.inner.lock();
        let mut enabled = false;
        // SAFETY: `enabled` matches `bool *` for `GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_FILE`.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_FILE,
                (&raw mut enabled).cast(),
            )
        };
        match rc {
            ffi::GHOSTTY_SUCCESS => Ok(enabled),
            ffi::GHOSTTY_NO_VALUE => Ok(false),
            other => Err(VtError::Ffi(other)),
        }
    }

    /// Feeds raw VT output bytes into the terminal emulator.
    pub fn write(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut guard = self.inner.lock();
        let was_alt_screen = guard.scroll_region.in_alt_screen;
        let raw = guard.raw;
        // SAFETY: `raw` is locked, `bytes` is valid for `bytes.len()`, and `guard.cb_state`
        // is stored as a raw `*mut TerminalCallbackState` (never aliased by a live `&mut Box`).
        unsafe { ffi::ghostty_terminal_vt_write(raw, bytes.as_ptr(), bytes.len()) };

        let rows = query_rows_locked(raw);
        let screen_after = query_active_screen_locked(raw);
        if rows > 0 {
            guard.scroll_region.feed(bytes, rows);
        }
        // Keep alt-screen flag synchronized with libghostty-vt; if exiting alt-screen, refresh
        // primary scroll region from authoritative C state in case an unrecognized switch occurred.
        guard.scroll_region.in_alt_screen = screen_after == ActiveScreen::Alternate;
        if was_alt_screen && screen_after == ActiveScreen::Primary {
            guard.scroll_region.sync_from_terminal(raw);
        }
    }

    /// Resizes the terminal grid and cell pixel geometry.
    pub fn resize(
        &self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), VtError> {
        let mut guard = self.inner.lock();
        let raw = guard.raw;
        // SAFETY: `raw` is locked.
        let rc =
            unsafe { ffi::ghostty_terminal_resize(raw, cols, rows, cell_width_px, cell_height_px) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        guard.scroll_region.sync_from_terminal(raw);
        Ok(())
    }

    /// Applies foreground, background, cursor, 256-color palette, and Mode 2031 color scheme.
    pub fn set_theme(&self, theme: &TerminalTheme) -> Result<(), VtError> {
        let mut guard = self.inner.lock();

        // SAFETY: All pointers match documented option types in `terminal.h:2299-2327`.
        unsafe {
            match theme.foreground {
                Some(rgb) => {
                    let c = rgb.to_ffi();
                    let rc = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                        (&raw const c).cast(),
                    );
                    if rc != ffi::GHOSTTY_SUCCESS {
                        return Err(VtError::Ffi(rc));
                    }
                }
                None => {
                    let _ = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                        ptr::null(),
                    );
                }
            }

            match theme.background {
                Some(rgb) => {
                    let c = rgb.to_ffi();
                    let rc = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                        (&raw const c).cast(),
                    );
                    if rc != ffi::GHOSTTY_SUCCESS {
                        return Err(VtError::Ffi(rc));
                    }
                }
                None => {
                    let _ = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                        ptr::null(),
                    );
                }
            }

            match theme.cursor {
                Some(rgb) => {
                    let c = rgb.to_ffi();
                    let rc = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                        (&raw const c).cast(),
                    );
                    if rc != ffi::GHOSTTY_SUCCESS {
                        return Err(VtError::Ffi(rc));
                    }
                }
                None => {
                    let _ = ffi::ghostty_terminal_set(
                        guard.raw,
                        ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                        ptr::null(),
                    );
                }
            }

            if !theme.palette_overrides.is_empty() {
                let mut pal = [ffi::GhosttyColorRgb::default(); 256];
                ffi::ghostty_color_palette_default(pal.as_mut_ptr());
                for &(idx, rgb) in &theme.palette_overrides {
                    pal[usize::from(idx)] = rgb.to_ffi();
                }
                let rc = ffi::ghostty_terminal_set(
                    guard.raw,
                    ffi::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                    pal.as_ptr().cast(),
                );
                if rc != ffi::GHOSTTY_SUCCESS {
                    return Err(VtError::Ffi(rc));
                }
            }
        }

        if let Some(scheme) = theme.scheme {
            guard.cb_state_mut().color_scheme = scheme;
        }
        Ok(())
    }

    /// Convenience helper applying a verified [`RexControlApc`] (`Resize` or `Theme`) to this terminal.
    pub fn apply_rex_apc(&self, apc: &RexControlApc) -> Result<(), VtError> {
        match apc {
            RexControlApc::Resize {
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                ..
            } => self.resize(*cols, *rows, *cell_width_px, *cell_height_px),
            RexControlApc::Theme { .. } => {
                if let Some(theme) = apc.to_terminal_theme() {
                    self.set_theme(&theme)?;
                }
                Ok(())
            }
            RexControlApc::ChildExited { .. } | RexControlApc::Unknown { .. } => Ok(()),
        }
    }

    /// Scrolls the terminal viewport and force-releases any active DEC 2026 render hold immediately.
    pub fn scroll_viewport(&self, scroll: ScrollViewport) {
        let mut guard = self.inner.lock();
        {
            let cb = guard.cb_state_mut();
            if matches!(cb.render_hold, RenderHold::Active { .. }) {
                cb.render_hold = RenderHold::ForceReleased;
                cb.events.push(TerminalEvent::RenderHoldChanged(false));
            }
        }
        let behavior = match scroll {
            ScrollViewport::Top => ffi::GhosttyTerminalScrollViewport {
                tag: ffi::GHOSTTY_SCROLL_VIEWPORT_TOP,
                value: ffi::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
            },
            ScrollViewport::Bottom => ffi::GhosttyTerminalScrollViewport {
                tag: ffi::GHOSTTY_SCROLL_VIEWPORT_BOTTOM,
                value: ffi::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
            },
            ScrollViewport::Delta(d) => ffi::GhosttyTerminalScrollViewport {
                tag: ffi::GHOSTTY_SCROLL_VIEWPORT_DELTA,
                value: ffi::GhosttyTerminalScrollViewportValue { delta: d },
            },
            ScrollViewport::Row(r) => ffi::GhosttyTerminalScrollViewport {
                tag: ffi::GHOSTTY_SCROLL_VIEWPORT_ROW,
                value: ffi::GhosttyTerminalScrollViewportValue { row: r },
            },
            ScrollViewport::DeltaPrompt(d) => ffi::GhosttyTerminalScrollViewport {
                tag: ffi::GHOSTTY_SCROLL_VIEWPORT_DELTA_PROMPT,
                value: ffi::GhosttyTerminalScrollViewportValue { delta_prompt: d },
            },
        };
        // SAFETY: `guard.raw` is locked.
        let _ = unsafe { ffi::ghostty_terminal_scroll_viewport(guard.raw, behavior) };
    }

    pub fn scrollbar(&self) -> Result<Scrollbar, VtError> {
        let guard = self.inner.lock();
        let mut raw = ffi::GhosttyTerminalScrollbar::default();
        // SAFETY: `raw` matches `GhosttyTerminalScrollbar *`.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&raw mut raw).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(Scrollbar {
            total: raw.total,
            offset: raw.offset,
            len: raw.len,
        })
    }

    pub fn viewport_is_active(&self) -> Result<bool, VtError> {
        let guard = self.inner.lock();
        let mut active = false;
        // SAFETY: `active` matches `bool *`.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE,
                (&raw mut active).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(active)
    }

    pub fn size(&self) -> Result<(u16, u16), VtError> {
        let guard = self.inner.lock();
        let mut cols: u16 = 0;
        let mut rows: u16 = 0;
        // SAFETY: `cols` and `rows` match `uint16_t *`.
        unsafe {
            let rc1 = ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_COLS,
                (&raw mut cols).cast(),
            );
            if rc1 != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc1));
            }
            let rc2 = ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_ROWS,
                (&raw mut rows).cast(),
            );
            if rc2 != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc2));
            }
        }
        Ok((cols, rows))
    }

    /// Returns the terminal's configured pixel dimensions `(width_px, height_px)` derived from its
    /// last `resize(..., cell_width_px, cell_height_px)` call (`0` if cell pixel size was never set).
    pub fn pixel_size(&self) -> Result<(u32, u32), VtError> {
        let guard = self.inner.lock();
        let mut width_px: u32 = 0;
        let mut height_px: u32 = 0;
        // SAFETY: `width_px` and `height_px` match `uint32_t *`.
        unsafe {
            let rc1 = ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_WIDTH_PX,
                (&raw mut width_px).cast(),
            );
            if rc1 != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc1));
            }
            let rc2 = ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_HEIGHT_PX,
                (&raw mut height_px).cast(),
            );
            if rc2 != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc2));
            }
        }
        Ok((width_px, height_px))
    }

    /// Returns the currently active screen buffer (`Primary` or `Alternate`).
    pub fn active_screen(&self) -> ActiveScreen {
        let guard = self.inner.lock();
        query_active_screen_locked(guard.raw)
    }

    /// Returns `true` when the terminal is currently displaying the alternate screen buffer
    /// (e.g., `nvim`, `btop`, `lazygit`, `tr3x`).
    pub fn is_alternate_screen(&self) -> bool {
        self.active_screen() == ActiveScreen::Alternate
    }

    /// Returns the active DECSTBM vertical scrolling region `(top_row, bottom_row)` (0-based
    /// inclusive) when a proper sub-screen margin is active on the primary screen.
    pub fn scroll_region(&self) -> Option<(u16, u16)> {
        let guard = self.inner.lock();
        if query_active_screen_locked(guard.raw) != ActiveScreen::Primary {
            return None;
        }
        guard.scroll_region.region_tuple()
    }

    pub fn mode(&self, value: u16, ansi: bool) -> Result<bool, VtError> {
        let guard = self.inner.lock();
        query_mode_locked(guard.raw, ffi::ghostty_mode_new(value, ansi))
    }

    /// Returns the active mouse tracking mode (checking DEC modes 1003, 1002, 1000, 9).
    pub fn mouse_tracking_mode(&self) -> Result<MouseTrackingMode, VtError> {
        let guard = self.inner.lock();
        query_mouse_tracking_mode_locked(guard.raw)
    }

    /// Returns the active mouse encoding format (SGR-Pixels, SGR, URXVT, UTF-8, or X10)
    /// atomically under a single terminal lock.
    pub fn mouse_format(&self) -> Result<MouseFormat, VtError> {
        let guard = self.inner.lock();
        query_mouse_format_locked(guard.raw)
    }

    /// Queries the current Kitty keyboard protocol flags bitmask.
    pub fn kitty_keyboard_flags(&self) -> Result<KittyKeyboardFlags, VtError> {
        let guard = self.inner.lock();
        let mut flags: ffi::GhosttyKittyKeyFlags = 0;
        // SAFETY: `flags` matches `GhosttyKittyKeyFlags * (uint8_t *)`.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS,
                (&raw mut flags).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(KittyKeyboardFlags(flags))
    }

    pub fn is_mode_2031_enabled(&self) -> bool {
        self.mode(2031, false).unwrap_or(false)
    }

    pub fn color_scheme(&self) -> ColorScheme {
        self.inner.lock().cb_state().color_scheme
    }

    pub fn set_color_scheme(&self, scheme: ColorScheme) {
        self.inner.lock().cb_state_mut().color_scheme = scheme;
    }

    /// Returns the explicit DEC 2026 [`RenderHold`] state.
    pub fn render_hold(&self) -> RenderHold {
        self.inner.lock().cb_state().render_hold
    }

    /// Returns `true` while DEC 2026 synchronized output is holding frames (auto-releases after 1000ms).
    pub fn is_render_held(&self) -> bool {
        let mut guard = self.inner.lock();
        let cb = guard.cb_state_mut();
        match cb.render_hold {
            RenderHold::Active { since } if since.elapsed() < RENDER_HOLD_SAFETY_TIMEOUT => true,
            RenderHold::Active { .. } => {
                cb.render_hold = RenderHold::ForceReleased;
                cb.events.push(TerminalEvent::RenderHoldChanged(false));
                false
            }
            RenderHold::Inactive | RenderHold::ForceReleased => false,
        }
    }

    /// Immediately force-releases any active DEC 2026 render hold (e.g. on user scroll or selection).
    pub fn clear_render_hold(&self) {
        let mut guard = self.inner.lock();
        let cb = guard.cb_state_mut();
        if matches!(cb.render_hold, RenderHold::Active { .. }) {
            cb.render_hold = RenderHold::ForceReleased;
            cb.events.push(TerminalEvent::RenderHoldChanged(false));
        }
    }

    pub fn mouse_shape(&self) -> Result<MouseShape, VtError> {
        let guard = self.inner.lock();
        let mut shape: ffi::GhosttyMouseShape = 0;
        // SAFETY: `shape` matches `GhosttyMouseShape *`.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_MOUSE_SHAPE,
                (&raw mut shape).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(MouseShape(shape))
    }

    pub fn title(&self) -> Result<String, VtError> {
        let guard = self.inner.lock();
        let mut s = ffi::GhosttyString {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: Borrowed string is copied to an owned `String` while `guard` is held.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_TITLE,
                (&raw mut s).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(unsafe { ghostty_str_to_string(s) })
    }

    pub fn pwd(&self) -> Result<String, VtError> {
        let guard = self.inner.lock();
        let mut s = ffi::GhosttyString {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: Borrowed string is copied to an owned `String` while `guard` is held.
        let rc = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_PWD,
                (&raw mut s).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(unsafe { ghostty_str_to_string(s) })
    }

    /// Drains all queued callback events captured during `write()` calls.
    pub fn drain_events(&self) -> Vec<TerminalEvent> {
        std::mem::take(&mut self.inner.lock().cb_state_mut().events)
    }

    /// Compresses scrollback pages (`full = true` compresses all eligible pages).
    pub fn compress(&self, full: bool) -> Result<CompressionResult, VtError> {
        let guard = self.inner.lock();
        let mode = if full {
            ffi::GHOSTTY_TERMINAL_COMPRESSION_MODE_FULL
        } else {
            ffi::GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL
        };
        let mut res: ffi::GhosttyTerminalCompressionResult = 0;
        // SAFETY: `guard.raw` is locked.
        let rc = unsafe { ffi::ghostty_terminal_compress(guard.raw, mode, &raw mut res) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(match res {
            ffi::GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE => CompressionResult::Complete,
            ffi::GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING => CompressionResult::Pending,
            _ => CompressionResult::Unsupported,
        })
    }

    /// Encodes a complete `GHOSTSNP` v1 snapshot of this terminal (useful for fixtures/tests).
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, VtError> {
        let guard = self.inner.lock();
        let mut required: usize = 0;
        // SAFETY: NULL buffer queries exact snapshot length.
        let rc = unsafe {
            ffi::ghostty_snapshot_encode_buf(guard.raw, ptr::null_mut(), 0, &raw mut required)
        };
        if rc != ffi::GHOSTTY_SUCCESS && rc != ffi::GHOSTTY_OUT_OF_SPACE {
            return Err(VtError::Ffi(rc));
        }
        let mut buf = vec![0u8; required];
        let mut written: usize = 0;
        // SAFETY: `buf` has exact required length while `guard` holds the lock.
        let rc2 = unsafe {
            ffi::ghostty_snapshot_encode_buf(
                guard.raw,
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut written,
            )
        };
        if rc2 != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc2));
        }
        buf.truncate(written);
        Ok(buf)
    }
}

fn query_mode_locked(raw: ffi::GhosttyTerminal, mode: ffi::GhosttyMode) -> Result<bool, VtError> {
    let mut cfg = ffi::GhosttyTerminalModeConfig { mode, value: false };
    // SAFETY: Caller holds `TerminalInner` mutex; `GHOSTTY_TERMINAL_DATA_MODE` reads `cfg.mode`
    // and writes `cfg.value`.
    let rc = unsafe {
        ffi::ghostty_terminal_get(raw, ffi::GHOSTTY_TERMINAL_DATA_MODE, (&raw mut cfg).cast())
    };
    if rc != ffi::GHOSTTY_SUCCESS {
        return Err(VtError::Ffi(rc));
    }
    Ok(cfg.value)
}

pub(crate) fn query_mouse_tracking_mode_locked(
    raw: ffi::GhosttyTerminal,
) -> Result<MouseTrackingMode, VtError> {
    let mut tracking = false;
    // SAFETY: Caller holds `TerminalInner` mutex; `tracking` matches `bool *`.
    let rc = unsafe {
        ffi::ghostty_terminal_get(
            raw,
            ffi::GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,
            (&raw mut tracking).cast(),
        )
    };
    if rc != ffi::GHOSTTY_SUCCESS {
        return Err(VtError::Ffi(rc));
    }
    if !tracking {
        return Ok(MouseTrackingMode::None);
    }
    let check = |mode: ffi::GhosttyMode| -> Result<bool, VtError> {
        match query_mode_locked(raw, mode) {
            Ok(v) => Ok(v),
            Err(VtError::Ffi(ffi::GHOSTTY_NO_VALUE)) => Ok(false),
            Err(e) => Err(e),
        }
    };
    if check(ffi::GHOSTTY_MODE_ANY_MOUSE)? {
        Ok(MouseTrackingMode::Any)
    } else if check(ffi::GHOSTTY_MODE_BUTTON_MOUSE)? {
        Ok(MouseTrackingMode::Button)
    } else if check(ffi::GHOSTTY_MODE_NORMAL_MOUSE)? {
        Ok(MouseTrackingMode::Normal)
    } else if check(ffi::GHOSTTY_MODE_X10_MOUSE)? {
        Ok(MouseTrackingMode::X10)
    } else {
        Ok(MouseTrackingMode::Normal)
    }
}

pub(crate) fn query_mouse_format_locked(raw: ffi::GhosttyTerminal) -> Result<MouseFormat, VtError> {
    let check = |value: u16| -> Result<bool, VtError> {
        match query_mode_locked(raw, ffi::ghostty_mode_new(value, false)) {
            Ok(v) => Ok(v),
            Err(VtError::Ffi(ffi::GHOSTTY_NO_VALUE)) => Ok(false),
            Err(e) => Err(e),
        }
    };
    if check(1016)? {
        Ok(MouseFormat::SgrPixels)
    } else if check(1006)? {
        Ok(MouseFormat::Sgr)
    } else if check(1015)? {
        Ok(MouseFormat::Urxvt)
    } else if check(1005)? {
        Ok(MouseFormat::Utf8)
    } else {
        Ok(MouseFormat::X10)
    }
}

// ---------------------------------------------------------------------------
// Two-Phase Lock-Minimal `RenderState` with Zero-Alloc Dirty-Row Extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct Overscan {
    pub above: u16,
    pub below: u16,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub struct RowId(pub [u64; 2]);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum DirtyState {
    Clean,
    Partial,
    Full,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CursorStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

/// Viewport-visible cursor coordinates paired with its wide-tail flag so `wide_tail == true`
/// cannot exist without a viewport position.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CursorViewport {
    pub col: u16,
    pub row: u16,
    pub wide_tail: bool,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CursorState {
    pub visible: bool,
    pub blinking: bool,
    pub password_input: bool,
    pub style: CursorStyle,
    /// `Some((col, row))` when the cursor is within the visible viewport.
    pub viewport_pos: Option<(u16, u16)>,
    pub wide_tail: bool,
}

impl CursorState {
    /// Returns the validated viewport position paired with its `wide_tail` flag.
    #[inline]
    pub const fn viewport(&self) -> Option<CursorViewport> {
        match self.viewport_pos {
            Some((col, row)) => Some(CursorViewport {
                col,
                row,
                wide_tail: self.wide_tail,
            }),
            None => None,
        }
    }
}

impl Default for CursorState {
    fn default() -> Self {
        Self {
            visible: false,
            blinking: false,
            password_input: false,
            style: CursorStyle::Block,
            viewport_pos: None,
            wide_tail: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderColors {
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor: Option<Rgb>,
    pub palette: [Rgb; 256],
}

impl Default for RenderColors {
    fn default() -> Self {
        Self {
            background: Rgb::new(0, 0, 0),
            foreground: Rgb::new(255, 255, 255),
            cursor: None,
            palette: [Rgb::default(); 256],
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct RowSelection {
    pub start_x: u16,
    pub end_x: u16,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CellContent {
    Empty,
    Codepoint(char),
    /// Slice into [`DirtyRow::graphemes`] UTF-8 slab (zero per-cell `String` allocations!).
    Grapheme {
        offset: u32,
        len: u16,
    },
    BgOnly,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CellWide {
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum UnderlineStyle {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Compact cell style/state flags.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct CellFlags(pub u16);

impl CellFlags {
    pub const EMPTY: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const ITALIC: Self = Self(1 << 1);
    pub const FAINT: Self = Self(1 << 2);
    pub const BLINK: Self = Self(1 << 3);
    pub const INVERSE: Self = Self(1 << 4);
    pub const INVISIBLE: Self = Self(1 << 5);
    pub const STRIKETHROUGH: Self = Self(1 << 6);
    pub const OVERLINE: Self = Self(1 << 7);
    pub const HYPERLINK: Self = Self(1 << 8);
    pub const PROTECTED: Self = Self(1 << 9);
    pub const SELECTED: Self = Self(1 << 10);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl std::ops::BitOr for CellFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Active underline style paired with its optional custom color (never present for `UnderlineStyle::None`).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct ActiveUnderline {
    pub style: UnderlineStyle,
    pub color: Option<Rgb>,
}

/// Zero-allocation POD representation of one rendered terminal cell.
/// A contiguous horizontal span of cells sharing a non-dominant background color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportBgSpan {
    pub span: RowCellSpan,
    /// `None` means the terminal default background (non-dominant when a TUI paints an explicit
    /// base background over the rest of the viewport).
    pub bg: Option<Rgb>,
}

/// Visible viewport background summary used to locate styled code blocks and inline code spans.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewportBgSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub dominant_bg: Option<Rgb>,
    pub spans: Vec<ViewportBgSpan>,
    /// Cell spans containing non-whitespace glyphs that are concealed (`SGR 8` / `INVISIBLE`) or
    /// rendered with foreground nearly indistinguishable from their effective background.
    pub concealed_spans: Vec<RowCellSpan>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CellData {
    pub content: CellContent,
    pub wide: CellWide,
    pub fg: Rgb,
    /// `None` means default terminal background (enables translucent pane backgrounds).
    pub bg: Option<Rgb>,
    pub underline_color: Option<Rgb>,
    pub underline: UnderlineStyle,
    pub flags: CellFlags,
}

impl CellData {
    /// Returns the active underline style and optional color, or `None` when not underlined.
    #[inline]
    pub const fn active_underline(&self) -> Option<ActiveUnderline> {
        if matches!(self.underline, UnderlineStyle::None) {
            None
        } else {
            Some(ActiveUnderline {
                style: self.underline,
                color: self.underline_color,
            })
        }
    }
}

/// Borrowed view of one row yielded by [`RenderState::for_each_dirty_row`] / [`RenderState::for_each_row`].
pub struct DirtyRow<'a> {
    pub row_idx: u16,
    pub viewport_y: i32,
    pub row_id: RowId,
    pub dirty: bool,
    pub selection: Option<RowSelection>,
    pub cells: &'a [CellData],
    graphemes: &'a [u8],
}

impl<'a> DirtyRow<'a> {
    /// Returns the borrowed UTF-8 grapheme cluster slice if `cell.content` is `CellContent::Grapheme`.
    #[inline]
    pub fn cell_grapheme(&self, cell: &CellData) -> Option<&'a str> {
        match cell.content {
            CellContent::Grapheme { offset, len } => {
                let start = offset as usize;
                let end = start + usize::from(len);
                std::str::from_utf8(self.graphemes.get(start..end)?).ok()
            }
            _ => None,
        }
    }
}

/// Metadata snapshotted during the microsecond lock in [`RenderState::start_update`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct UpdateSnapshot {
    pub scrollbar: Scrollbar,
    pub viewport_active: bool,
    pub kitty_storage_generation: u64,
}

#[derive(Copy, Clone)]
struct ResolvedStyle {
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    underline_color: Option<Rgb>,
    underline: UnderlineStyle,
    flags: CellFlags,
}

#[derive(Debug, Clone)]
struct FrameMetadata {
    actual_overscan: Overscan,
    cols: u16,
    rows: u16,
    dirty: DirtyState,
    colors: RenderColors,
    cursor: CursorState,
    image_placements_generation: u64,
    captured_screen: ActiveScreen,
    captured_kitty_storage_gen: u64,
}

/// Explicit two-phase protocol state of [`RenderState`].
///
/// Enforces that `kitty_placements()`, row iteration, and `clean()` can NEVER run in
/// `Uninitialized` or mid-update `Updating` phases (`VtSnapshotRenderLifecycle.tla`).
enum RenderPhase {
    Uninitialized,
    Updating {
        captured_screen: ActiveScreen,
        captured_kitty_storage_gen: u64,
    },
    Ready(Box<FrameMetadata>),
}

static DEFAULT_RENDER_COLORS: std::sync::LazyLock<RenderColors> =
    std::sync::LazyLock::new(RenderColors::default);

/// Typestate guard enforcing Phase 1 (`start_update`) -> Phase 2 (`finish`) on [`RenderState`].
///
/// Because `PendingRenderUpdate` holds `&'a mut RenderState`, it is a **compile-time error** to
/// invoke `kitty_placements()`, `for_each_dirty_row()`, `for_each_row()`, `sample_program_bg()`,
/// or `clean()` before calling [`finish()`](Self::finish). Dropping this guard without calling
/// `finish()` safely completes C `end_update` and resets the phase to `Uninitialized`.
pub struct PendingRenderUpdate<'a> {
    state: &'a mut RenderState,
    snapshot: UpdateSnapshot,
    finished: bool,
}

impl<'a> PendingRenderUpdate<'a> {
    /// Returns the metadata snapshotted during the microsecond terminal lock.
    #[inline]
    pub const fn snapshot(&self) -> UpdateSnapshot {
        self.snapshot
    }

    /// Completes Phase 2 completely lock-free (`ghostty_render_state_end_update`), propagating
    /// every `ghostty_render_state_get` FFI error and transitioning `RenderState` to `Ready`.
    pub fn finish(mut self) -> Result<UpdateSnapshot, VtError> {
        self.finished = true;
        self.state.finish_update_inner()?;
        Ok(self.snapshot)
    }
}

impl Drop for PendingRenderUpdate<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // SAFETY: Close out any in-progress C update if the caller dropped the guard early.
            let _ = unsafe { ffi::ghostty_render_state_end_update(self.state.raw) };
            self.state.phase = RenderPhase::Uninitialized;
        }
    }
}

/// Two-phase lock-minimal render state owning reusable C iterators and zero-alloc row buffers.
pub struct RenderState {
    raw: ffi::GhosttyRenderState,
    row_iter: ffi::GhosttyRenderStateRowIterator,
    row_cells: ffi::GhosttyRenderStateRowCells,
    image_iter: ffi::GhosttyRenderStateImageIterator,

    requested_overscan: Overscan,
    phase: RenderPhase,

    // Reusable per-row scratch buffers (zero heap allocations in steady state).
    cell_buf: Vec<CellData>,
    grapheme_buf: Vec<u8>,
    style_cache: Vec<(u16, ResolvedStyle)>,
}

// SAFETY: `RenderState` exclusively owns all C handles and scratch buffers.
unsafe impl Send for RenderState {}

impl RenderState {
    pub fn new() -> Result<Self, VtError> {
        let mut raw: ffi::GhosttyRenderState = ptr::null_mut();
        // SAFETY: NULL allocator uses default allocator.
        let rc = unsafe { ffi::ghostty_render_state_new(ptr::null(), &raw mut raw) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }

        let mut row_iter: ffi::GhosttyRenderStateRowIterator = ptr::null_mut();
        let rc =
            unsafe { ffi::ghostty_render_state_row_iterator_new(ptr::null(), &raw mut row_iter) };
        if rc != ffi::GHOSTTY_SUCCESS {
            unsafe { ffi::ghostty_render_state_free(raw) };
            return Err(VtError::Ffi(rc));
        }

        let mut row_cells: ffi::GhosttyRenderStateRowCells = ptr::null_mut();
        let rc =
            unsafe { ffi::ghostty_render_state_row_cells_new(ptr::null(), &raw mut row_cells) };
        if rc != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(raw);
            }
            return Err(VtError::Ffi(rc));
        }

        let mut image_iter: ffi::GhosttyRenderStateImageIterator = ptr::null_mut();
        let rc = unsafe {
            ffi::ghostty_render_state_image_iterator_new(ptr::null(), &raw mut image_iter)
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_render_state_row_cells_free(row_cells);
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(raw);
            }
            return Err(VtError::Ffi(rc));
        }

        Ok(Self {
            raw,
            row_iter,
            row_cells,
            image_iter,
            requested_overscan: Overscan::default(),
            phase: RenderPhase::Uninitialized,
            cell_buf: Vec::with_capacity(256),
            grapheme_buf: Vec::with_capacity(256),
            style_cache: Vec::with_capacity(32),
        })
    }

    /// **Phase 1 (microsecond lock, typestate-enforced)**: snapshots viewport pointers, active
    /// screen, scrollbar, and Kitty storage generation from `terminal`, drops the terminal mutex
    /// immediately, and returns a [`PendingRenderUpdate`] guard that must be completed via
    /// [`PendingRenderUpdate::finish`] before reading rows or Kitty placements.
    pub fn start_update(
        &mut self,
        terminal: &Terminal,
        overscan: Overscan,
    ) -> Result<PendingRenderUpdate<'_>, VtError> {
        let snapshot = self.begin_update_inner(terminal, overscan)?;
        Ok(PendingRenderUpdate {
            state: self,
            snapshot,
            finished: false,
        })
    }

    fn begin_update_inner(
        &mut self,
        terminal: &Terminal,
        overscan: Overscan,
    ) -> Result<UpdateSnapshot, VtError> {
        if matches!(self.phase, RenderPhase::Updating { .. }) {
            return Err(VtError::InvalidRenderPhase(
                "begin_update called while previous update has not finished",
            ));
        }

        if overscan != self.requested_overscan {
            let raw_os = ffi::GhosttyRenderStateOverscan {
                above: overscan.above,
                below: overscan.below,
            };
            // SAFETY: `raw_os` matches `GHOSTTY_RENDER_STATE_OPT_OVERSCAN`.
            let rc = unsafe {
                ffi::ghostty_render_state_set(
                    self.raw,
                    ffi::GHOSTTY_RENDER_STATE_OPT_OVERSCAN,
                    (&raw const raw_os).cast(),
                )
            };
            if rc != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc));
            }
            self.requested_overscan = overscan;
        }

        let guard = terminal.inner.lock();
        let captured_screen = query_active_screen_locked(guard.raw);
        // SAFETY: `guard.raw` is locked for the duration of `begin_update` only.
        let rc = unsafe { ffi::ghostty_render_state_begin_update(self.raw, guard.raw) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }

        let mut sb = ffi::GhosttyTerminalScrollbar::default();
        let _ = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&raw mut sb).cast(),
            )
        };
        let mut viewport_active = true;
        let _ = unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE,
                (&raw mut viewport_active).cast(),
            )
        };
        let mut kitty_gen: u64 = 0;
        let mut graphics: ffi::GhosttyKittyGraphics = ptr::null_mut();
        if unsafe {
            ffi::ghostty_terminal_get(
                guard.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&raw mut graphics).cast(),
            ) == ffi::GHOSTTY_SUCCESS
                && !graphics.is_null()
        } {
            let _ = unsafe {
                ffi::ghostty_kitty_graphics_get(
                    graphics,
                    ffi::GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,
                    (&raw mut kitty_gen).cast(),
                )
            };
        }

        // Terminal lock drops RIGHT HERE before `end_update()`.
        drop(guard);

        self.phase = RenderPhase::Updating {
            captured_screen,
            captured_kitty_storage_gen: kitty_gen,
        };

        Ok(UpdateSnapshot {
            scrollbar: Scrollbar {
                total: sb.total,
                offset: sb.offset,
                len: sb.len,
            },
            viewport_active,
            kitty_storage_generation: kitty_gen,
        })
    }

    fn finish_update_inner(&mut self) -> Result<(), VtError> {
        let RenderPhase::Updating {
            captured_screen,
            captured_kitty_storage_gen,
        } = self.phase
        else {
            return Err(VtError::InvalidRenderPhase(
                "end_update called without an active begin_update",
            ));
        };

        // SAFETY: `end_update` operates exclusively on `self.raw` (`render.h:42-52`).
        let rc = unsafe { ffi::ghostty_render_state_end_update(self.raw) };
        if rc != ffi::GHOSTTY_SUCCESS {
            self.phase = RenderPhase::Uninitialized;
            return Err(VtError::Ffi(rc));
        }

        let mut cols: u16 = 0;
        let mut rows: u16 = 0;
        let mut dirty: ffi::GhosttyRenderStateDirty = ffi::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
        let mut raw_colors = ffi::GhosttyRenderStateColors::default();
        let mut raw_cursor = ffi::GhosttyRenderStateCursor::default();
        let mut raw_overscan = ffi::GhosttyRenderStateOverscan::default();
        let mut img_gen: u64 = 0;

        // SAFETY: All output pointers match `render.h` types; sized structs have `.size` initialized.
        let get_res: Result<(), VtError> = unsafe {
            for (data, out) in [
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_COLS,
                    (&raw mut cols).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_ROWS,
                    (&raw mut rows).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_DIRTY,
                    (&raw mut dirty).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_COLORS,
                    (&raw mut raw_colors).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR,
                    (&raw mut raw_cursor).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_OVERSCAN,
                    (&raw mut raw_overscan).cast::<c_void>(),
                ),
                (
                    ffi::GHOSTTY_RENDER_STATE_DATA_IMAGE_PLACEMENTS_GENERATION,
                    (&raw mut img_gen).cast::<c_void>(),
                ),
            ] {
                let rc = ffi::ghostty_render_state_get(self.raw, data, out);
                if rc != ffi::GHOSTTY_SUCCESS {
                    self.phase = RenderPhase::Uninitialized;
                    return Err(VtError::Ffi(rc));
                }
            }
            Ok(())
        };
        get_res?;

        let dirty_state = match dirty {
            ffi::GHOSTTY_RENDER_STATE_DIRTY_FULL => DirtyState::Full,
            ffi::GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => DirtyState::Partial,
            _ => DirtyState::Clean,
        };
        let actual_overscan = Overscan {
            above: raw_overscan.above,
            below: raw_overscan.below,
        };

        let mut palette = [Rgb::default(); 256];
        for (dst, src) in palette.iter_mut().zip(raw_colors.palette.iter()) {
            *dst = Rgb::from_ffi(*src);
        }
        let colors = RenderColors {
            background: Rgb::from_ffi(raw_colors.background),
            foreground: Rgb::from_ffi(raw_colors.foreground),
            cursor: raw_colors
                .cursor_has_value
                .then_some(Rgb::from_ffi(raw_colors.cursor)),
            palette,
        };

        let cursor = CursorState {
            visible: raw_cursor.visible,
            blinking: raw_cursor.blinking,
            password_input: raw_cursor.password_input,
            style: match raw_cursor.visual_style {
                ffi::GHOSTTY_CURSOR_STYLE_BAR => CursorStyle::Bar,
                ffi::GHOSTTY_CURSOR_STYLE_UNDERLINE => CursorStyle::Underline,
                ffi::GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => CursorStyle::BlockHollow,
                _ => CursorStyle::Block,
            },
            viewport_pos: raw_cursor
                .viewport_has_value
                .then_some((raw_cursor.viewport_x, raw_cursor.viewport_y)),
            wide_tail: raw_cursor.viewport_has_value && raw_cursor.wide_tail,
        };

        self.phase = RenderPhase::Ready(Box::new(FrameMetadata {
            actual_overscan,
            cols,
            rows,
            dirty: dirty_state,
            colors,
            cursor,
            image_placements_generation: img_gen,
            captured_screen,
            captured_kitty_storage_gen,
        }));

        Ok(())
    }

    fn ready_meta(&self) -> Result<&FrameMetadata, VtError> {
        match &self.phase {
            RenderPhase::Ready(meta) => Ok(meta),
            RenderPhase::Uninitialized => Err(VtError::InvalidRenderPhase(
                "render state is uninitialized; call start_update()?.finish() first",
            )),
            RenderPhase::Updating { .. } => Err(VtError::InvalidRenderPhase(
                "render state update is in progress; finish() must complete before reading",
            )),
        }
    }

    /// Returns `true` when `RenderState` has completed both Phase 1 and Phase 2 and is safe to read.
    #[inline]
    pub fn is_ready(&self) -> bool {
        matches!(self.phase, RenderPhase::Ready(_))
    }

    /// Canonical phase name matching `formal/app/VtSnapshotRenderLifecycle.tla`.
    #[cfg(test)]
    pub(crate) fn phase_name(&self) -> &'static str {
        match &self.phase {
            RenderPhase::Uninitialized => "Uninitialized",
            RenderPhase::Updating { .. } => "Updating",
            RenderPhase::Ready(_) => "Ready",
        }
    }

    /// Active screen captured during Phase 1 (`Some` once `Ready`).
    #[inline]
    pub fn captured_screen(&self) -> Option<ActiveScreen> {
        match &self.phase {
            RenderPhase::Ready(meta) => Some(meta.captured_screen),
            RenderPhase::Updating {
                captured_screen, ..
            } => Some(*captured_screen),
            RenderPhase::Uninitialized => None,
        }
    }

    /// Kitty storage generation captured during Phase 1 (`Some` once `Ready`).
    #[inline]
    pub fn captured_kitty_storage_generation(&self) -> Option<u64> {
        match &self.phase {
            RenderPhase::Ready(meta) => Some(meta.captured_kitty_storage_gen),
            RenderPhase::Updating {
                captured_kitty_storage_gen,
                ..
            } => Some(*captured_kitty_storage_gen),
            RenderPhase::Uninitialized => None,
        }
    }

    /// Builds a `(screen, image_id, generation)`-verified [`KittyImageRef`] for a placement
    /// extracted from this completed frame.
    pub fn kitty_image_ref(&self, placement: &KittyPlacement) -> Result<KittyImageRef, VtError> {
        let meta = self.ready_meta()?;
        Ok(KittyImageRef {
            screen: meta.captured_screen,
            image_id: placement.image_id,
            generation: placement.generation,
        })
    }

    #[inline]
    pub fn dirty_state(&self) -> DirtyState {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.dirty,
            _ => DirtyState::Clean,
        }
    }

    #[inline]
    pub fn cols(&self) -> u16 {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.cols,
            _ => 0,
        }
    }

    #[inline]
    pub fn rows(&self) -> u16 {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.rows,
            _ => 0,
        }
    }

    #[inline]
    pub fn overscan(&self) -> Overscan {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.actual_overscan,
            _ => Overscan::default(),
        }
    }

    #[inline]
    pub fn colors(&self) -> &RenderColors {
        match &self.phase {
            RenderPhase::Ready(meta) => &meta.colors,
            _ => &DEFAULT_RENDER_COLORS,
        }
    }

    #[inline]
    pub fn cursor(&self) -> CursorState {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.cursor,
            _ => CursorState::default(),
        }
    }

    #[inline]
    pub fn image_placements_generation(&self) -> u64 {
        match &self.phase {
            RenderPhase::Ready(meta) => meta.image_placements_generation,
            _ => 0,
        }
    }

    /// Visits only dirty rows using `ghostty_render_state_row_iterator_next_dirty()` with
    /// **zero per-cell heap allocations** (reusing internal `cell_buf` and `grapheme_buf`).
    pub fn for_each_dirty_row<F>(&mut self, mut f: F) -> Result<(), VtError>
    where
        F: FnMut(DirtyRow<'_>),
    {
        if self.ready_meta()?.dirty == DirtyState::Clean {
            return Ok(());
        }
        self.populate_row_iterator()?;
        let mut row_idx: u16 = 0;
        // SAFETY: `self.row_iter` was just populated from `self.raw` in `Ready` phase.
        while unsafe {
            ffi::ghostty_render_state_row_iterator_next_dirty(self.row_iter, &raw mut row_idx)
        } {
            let (viewport_y, row_id, selection) = self.decode_current_row()?;
            f(DirtyRow {
                row_idx,
                viewport_y,
                row_id,
                dirty: true,
                selection,
                cells: &self.cell_buf,
                graphemes: &self.grapheme_buf,
            });
        }
        Ok(())
    }

    /// Visits every captured row (viewport + overscan) with zero per-cell heap allocations.
    pub fn for_each_row<F>(&mut self, mut f: F) -> Result<(), VtError>
    where
        F: FnMut(DirtyRow<'_>),
    {
        let _ = self.ready_meta()?;
        self.populate_row_iterator()?;
        let mut row_idx: u16 = 0;
        // SAFETY: `self.row_iter` was just populated from `self.raw` in `Ready` phase.
        while unsafe { ffi::ghostty_render_state_row_iterator_next(self.row_iter) } {
            let mut dirty = false;
            let _ = unsafe {
                ffi::ghostty_render_state_row_get(
                    self.row_iter,
                    ffi::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                    (&raw mut dirty).cast(),
                )
            };
            let (viewport_y, row_id, selection) = self.decode_current_row()?;
            f(DirtyRow {
                row_idx,
                viewport_y,
                row_id,
                dirty,
                selection,
                cells: &self.cell_buf,
                graphemes: &self.grapheme_buf,
            });
            row_idx = row_idx.saturating_add(1);
        }
        Ok(())
    }

    /// Extracts all visible (and overscan) Kitty graphics placements into caller's reusable `Vec`.
    ///
    /// Returns [`VtError::InvalidRenderPhase`] unless `RenderState` has completed `end_update()`
    /// (enforcing `images.rs`'s `unsafe` precondition).
    pub fn kitty_placements(&mut self, out: &mut Vec<KittyPlacement>) -> Result<(), VtError> {
        let _ = self.ready_meta()?;
        // SAFETY: `self.raw` and `self.image_iter` are valid handles and `self.phase` is `Ready`.
        unsafe { images::collect_render_state_placements(self.raw, self.image_iter, out) }
    }

    /// Marks the render state and all rows clean after GPU instance upload.
    pub fn clean(&mut self) -> Result<(), VtError> {
        let _ = self.ready_meta()?;
        // SAFETY: `self.raw` is valid and in `Ready` phase.
        let rc = unsafe { ffi::ghostty_render_state_clean(self.raw) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        if let RenderPhase::Ready(meta) = &mut self.phase {
            meta.dirty = DirtyState::Clean;
        }
        Ok(())
    }

    /// Collects non-dominant background color spans across the visible viewport in a single pass.
    ///
    /// Cells with `SELECTED` or `INVERSE` flags are ignored so active text selections and inverted
    /// cursors are never misclassified as styled spans.
    pub fn viewport_bg_snapshot(&mut self) -> Result<ViewportBgSnapshot, VtError> {
        let (default_bg, rows, cols) = {
            let meta = self.ready_meta()?;
            (meta.colors.background, meta.rows, meta.cols)
        };
        if rows == 0 || cols == 0 {
            return Ok(ViewportBgSnapshot {
                cols,
                rows,
                dominant_bg: None,
                spans: Vec::new(),
                concealed_spans: Vec::new(),
            });
        }

        let rows_i32 = i32::from(rows);
        let mut counts: std::collections::HashMap<Option<Rgb>, usize> =
            std::collections::HashMap::new();
        let mut edge_counts: std::collections::HashMap<Option<Rgb>, usize> =
            std::collections::HashMap::new();
        let mut raw_runs: Vec<ViewportBgSpan> = Vec::new();
        let mut concealed_spans: Vec<RowCellSpan> = Vec::new();

        self.for_each_row(|dirty_row| {
            if dirty_row.viewport_y < 0 || dirty_row.viewport_y >= rows_i32 {
                return;
            }
            let row = dirty_row.viewport_y as u32;
            let mut active: Option<(u16, u16, Option<Rgb>)> = None;
            let mut active_concealed_real: Option<(u16, u16)> = None;
            let mut active_concealed_est: Option<(u16, u16)> = None;
            let mut est_col: u16 = 0;

            let push_concealed = |slot: &mut Option<(u16, u16)>,
                                  start: u16,
                                  end: u16,
                                  out: &mut Vec<RowCellSpan>| {
                match *slot {
                    Some((s, e)) if start <= e => {
                        *slot = Some((s.min(start), e.max(end)));
                    }
                    Some((s, e)) => {
                        out.push(RowCellSpan {
                            row,
                            start_col: s,
                            end_col: e,
                        });
                        *slot = Some((start, end));
                    }
                    None => *slot = Some((start, end)),
                }
            };

            for (col_idx, cell) in dirty_row.cells.iter().enumerate() {
                let Ok(col) = u16::try_from(col_idx) else {
                    break;
                };

                // Track estimated display-column cursor matching `selection::read_raw_viewport_row`
                // so concealed-cell spans align with `UnwrappedLine` spans even after wide emojis
                // or multi-codepoint graphemes where terminal width differs from `char_display_width`.
                let est_range: Option<(u16, u16)> =
                    if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                        None
                    } else {
                        match cell.content {
                            CellContent::Empty | CellContent::BgOnly => {
                                let s = est_col;
                                est_col = est_col.saturating_add(1);
                                Some((s, est_col))
                            }
                            CellContent::Codepoint(ch) => {
                                let w = selection::char_display_width(ch);
                                if w == 0 {
                                    let prev = est_col.saturating_sub(1);
                                    Some((prev, prev.saturating_add(1)))
                                } else {
                                    let s = est_col;
                                    est_col = est_col.saturating_add(u16::from(w));
                                    Some((s, est_col))
                                }
                            }
                            CellContent::Grapheme { .. } => {
                                let mut g_start = est_col;
                                let mut g_end = est_col;
                                let mut any = false;
                                if let Some(g) = dirty_row.cell_grapheme(cell) {
                                    for ch in g.chars() {
                                        let w = selection::char_display_width(ch);
                                        let (cs, ce) = if w == 0 {
                                            let prev = est_col.saturating_sub(1);
                                            (prev, prev.saturating_add(1))
                                        } else {
                                            let s = est_col;
                                            est_col = est_col.saturating_add(u16::from(w));
                                            (s, est_col)
                                        };
                                        if !any {
                                            g_start = cs;
                                            g_end = ce;
                                            any = true;
                                        } else {
                                            g_start = g_start.min(cs);
                                            g_end = g_end.max(ce);
                                        }
                                    }
                                }
                                if !any {
                                    let s = est_col;
                                    est_col = est_col.saturating_add(1);
                                    g_start = s;
                                    g_end = est_col;
                                }
                                Some((g_start, g_end))
                            }
                        }
                    };

                // Track concealed / near-zero-contrast non-whitespace cells (paste-jacking defense).
                let has_non_ws_glyph = match cell.content {
                    CellContent::Codepoint(ch) => !ch.is_whitespace(),
                    CellContent::Grapheme { .. } => dirty_row
                        .cell_grapheme(cell)
                        .is_some_and(|g| !g.trim().is_empty()),
                    CellContent::Empty | CellContent::BgOnly => false,
                };
                let eff_bg = cell.bg.unwrap_or(default_bg);
                let max_channel_diff = cell
                    .fg
                    .r
                    .abs_diff(eff_bg.r)
                    .max(cell.fg.g.abs_diff(eff_bg.g))
                    .max(cell.fg.b.abs_diff(eff_bg.b));
                let low_contrast_threshold = if cell.flags.contains(CellFlags::FAINT) {
                    36
                } else {
                    24
                };
                let is_concealed = has_non_ws_glyph
                    && (cell.flags.contains(CellFlags::INVISIBLE)
                        || max_channel_diff < low_contrast_threshold);
                let cell_end = col.saturating_add(if cell.wide == CellWide::Wide { 2 } else { 1 });
                if is_concealed {
                    push_concealed(
                        &mut active_concealed_real,
                        col,
                        cell_end,
                        &mut concealed_spans,
                    );
                    if let Some((es, ee)) = est_range
                        && (es, ee) != (col, cell_end)
                    {
                        push_concealed(&mut active_concealed_est, es, ee, &mut concealed_spans);
                    }
                } else if !matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                    if let Some((s, e)) = active_concealed_real.take() {
                        concealed_spans.push(RowCellSpan {
                            row,
                            start_col: s,
                            end_col: e,
                        });
                    }
                    if let Some((s, e)) = active_concealed_est.take() {
                        concealed_spans.push(RowCellSpan {
                            row,
                            start_col: s,
                            end_col: e,
                        });
                    }
                }

                if cell.flags.contains(CellFlags::SELECTED)
                    || cell.flags.contains(CellFlags::INVERSE)
                {
                    if let Some((start_col, end_col, bg)) = active.take() {
                        raw_runs.push(ViewportBgSpan {
                            span: RowCellSpan {
                                row,
                                start_col,
                                end_col,
                            },
                            bg,
                        });
                    }
                    continue;
                }

                let bg_norm = cell.bg.filter(|&c| c != default_bg);
                *counts.entry(bg_norm).or_insert(0) += 1;
                if col == 0 || col.saturating_add(1) == cols {
                    *edge_counts.entry(bg_norm).or_insert(0) += 1;
                }

                match active {
                    Some((start_col, end_col, prev_bg)) if prev_bg == bg_norm && col == end_col => {
                        active = Some((start_col, col.saturating_add(1), prev_bg));
                    }
                    _ => {
                        if let Some((start_col, end_col, prev_bg)) = active.take() {
                            raw_runs.push(ViewportBgSpan {
                                span: RowCellSpan {
                                    row,
                                    start_col,
                                    end_col,
                                },
                                bg: prev_bg,
                            });
                        }
                        active = Some((col, col.saturating_add(1), bg_norm));
                    }
                }
            }

            if let Some((start_col, end_col, prev_bg)) = active.take() {
                raw_runs.push(ViewportBgSpan {
                    span: RowCellSpan {
                        row,
                        start_col,
                        end_col,
                    },
                    bg: prev_bg,
                });
            }
            if let Some((s, e)) = active_concealed_real.take() {
                concealed_spans.push(RowCellSpan {
                    row,
                    start_col: s,
                    end_col: e,
                });
            }
            if let Some((s, e)) = active_concealed_est.take() {
                concealed_spans.push(RowCellSpan {
                    row,
                    start_col: s,
                    end_col: e,
                });
            }
        })?;

        // Choose the viewport canvas background deterministically:
        // 1. If the terminal's own default background (`None`) covers a meaningful portion of
        //    the viewport (at least half a row or 25% of cells), treat `None` as the canvas so a
        //    large explicit-background code block occupying >50% of the pane is never discarded.
        // 2. Otherwise (custom-canvas TUIs that paint every cell with an explicit RGB color),
        //    prefer the color covering the viewport left/right edges so inset/partial-width code
        //    blocks remain selectable even when they occupy most rows, breaking ties
        //    deterministically by total cell count, default-bg preference, and RGB value.
        let total_counted: usize = counts.values().sum();
        let none_count = counts.get(&None).copied().unwrap_or(0);
        let dominant_bg = if none_count > 0
            && (none_count >= usize::from(cols / 2).max(1)
                || none_count.saturating_mul(4) >= total_counted)
        {
            None
        } else {
            counts
                .into_iter()
                .max_by(|(bg_a, count_a), (bg_b, count_b)| {
                    let edge_a = edge_counts.get(bg_a).copied().unwrap_or(0);
                    let edge_b = edge_counts.get(bg_b).copied().unwrap_or(0);
                    let key_a = (
                        edge_a,
                        *count_a,
                        bg_a.is_none(),
                        std::cmp::Reverse(bg_a.map(|c| (c.r, c.g, c.b))),
                    );
                    let key_b = (
                        edge_b,
                        *count_b,
                        bg_b.is_none(),
                        std::cmp::Reverse(bg_b.map(|c| (c.r, c.g, c.b))),
                    );
                    key_a.cmp(&key_b)
                })
                .map(|(bg, _)| bg)
                .unwrap_or(None)
        };

        let spans = raw_runs
            .into_iter()
            .filter(|run| run.bg != dominant_bg)
            .collect();

        Ok(ViewportBgSnapshot {
            cols,
            rows,
            dominant_bg,
            spans,
            concealed_spans,
        })
    }

    /// Returns `(viewport_row, col, cell_width)` for every visible cell carrying an OSC 8
    /// hyperlink flag. Scans only packed 64-bit `GhosttyCell` bits without decoding styles or
    /// graphemes.
    pub fn viewport_hyperlink_cells(&mut self) -> Result<Vec<(u32, u16, u8)>, VtError> {
        let rows = i32::from(self.ready_meta()?.rows);
        if rows <= 0 {
            return Ok(Vec::new());
        }
        self.populate_row_iterator()?;
        let mut out = Vec::new();
        // SAFETY: `self.row_iter` was just populated from `self.raw` in `Ready` phase.
        while unsafe { ffi::ghostty_render_state_row_iterator_next(self.row_iter) } {
            let mut viewport_y: i32 = 0;
            let mut cells_view = ffi::GhosttyCellsView {
                ptr: ptr::null(),
                len: 0,
            };
            // SAFETY: `self.row_iter` is positioned on a valid row.
            let rc_cells = unsafe {
                let _ = ffi::ghostty_render_state_row_get(
                    self.row_iter,
                    ffi::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y,
                    (&raw mut viewport_y).cast(),
                );
                ffi::ghostty_render_state_row_get(
                    self.row_iter,
                    ffi::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW,
                    (&raw mut cells_view).cast(),
                )
            };
            if rc_cells != ffi::GHOSTTY_SUCCESS
                || viewport_y < 0
                || viewport_y >= rows
                || cells_view.ptr.is_null()
                || cells_view.len == 0
            {
                continue;
            }
            // SAFETY: `cells_view` is borrowed from `self.raw` while unmutated.
            let raw_cells = unsafe { std::slice::from_raw_parts(cells_view.ptr, cells_view.len) };
            let row = viewport_y as u32;
            for (col_idx, &raw_cell) in raw_cells.iter().enumerate() {
                if !ffi::cell_has_hyperlink(raw_cell) {
                    continue;
                }
                let wide = ffi::cell_wide(raw_cell);
                if wide == ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL {
                    continue;
                }
                let width = if wide == ffi::GHOSTTY_CELL_WIDE_WIDE {
                    2
                } else {
                    1
                };
                if let Ok(col) = u16::try_from(col_idx) {
                    out.push((row, col, width));
                }
            }
        }
        Ok(out)
    }

    /// Samples a fullscreen TUI program background color (`!= default_bg`) from viewport border
    /// cells after `end_update()`.
    ///
    /// Returns `None` for normal shells (including prompts with isolated colored segments) or
    /// transparent alt-screen apps so Omarchy desktop translucency is preserved.
    pub fn sample_program_bg(&mut self, is_alt_screen: bool) -> Result<Option<Rgb>, VtError> {
        let (default_bg, rows, cols) = {
            let meta = self.ready_meta()?;
            (
                meta.colors.background,
                i32::from(meta.rows),
                usize::from(meta.cols),
            )
        };
        if rows <= 0 || cols == 0 {
            return Ok(None);
        }

        let mut total_cells = 0usize;
        let mut explicit_bg_cells = 0usize;
        let mut edge_cells = 0usize;
        let mut edge_counts: Vec<(Rgb, usize)> = Vec::new();

        self.for_each_row(|dirty_row| {
            if dirty_row.viewport_y < 0 || dirty_row.viewport_y >= rows {
                return;
            }
            let is_top_or_bot = dirty_row.viewport_y == 0 || dirty_row.viewport_y == rows - 1;
            for (col_idx, cell) in dirty_row.cells.iter().enumerate() {
                total_cells += 1;
                let is_edge = is_top_or_bot || col_idx == 0 || col_idx + 1 == cols;
                if is_edge {
                    edge_cells += 1;
                }
                if cell.flags.contains(CellFlags::SELECTED)
                    || cell.flags.contains(CellFlags::INVERSE)
                {
                    continue;
                }
                if let Some(bg) = cell.bg
                    && bg != default_bg
                {
                    explicit_bg_cells += 1;
                    if is_edge {
                        if let Some((_, count)) = edge_counts.iter_mut().find(|(c, _)| *c == bg) {
                            *count += 1;
                        } else if edge_counts.len() < 32 {
                            edge_counts.push((bg, 1));
                        }
                    }
                }
            }
        })?;

        let mostly_explicit = total_cells > 0 && (explicit_bg_cells * 100) >= (total_cells * 85);
        if !is_alt_screen && !mostly_explicit {
            return Ok(None);
        }

        let best = edge_counts.into_iter().max_by_key(|&(_, count)| count);
        if let Some((rgb, count)) = best
            && edge_cells > 0
            && (count * 100) >= (edge_cells * 35)
        {
            return Ok(Some(rgb));
        }

        Ok(None)
    }

    fn populate_row_iterator(&mut self) -> Result<(), VtError> {
        let mut iter_handle = self.row_iter;
        // SAFETY: Populates pre-allocated `self.row_iter` from `self.raw`.
        let rc = unsafe {
            ffi::ghostty_render_state_get(
                self.raw,
                ffi::GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&raw mut iter_handle).cast(),
            )
        };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }
        Ok(())
    }

    fn decode_current_row(&mut self) -> Result<(i32, RowId, Option<RowSelection>), VtError> {
        let mut viewport_y: i32 = 0;
        let mut raw_id = ffi::GhosttyRenderStateRowId::default();
        let mut raw_sel = ffi::GhosttyRenderStateRowSelection::default();
        let mut cells_view = ffi::GhosttyCellsView {
            ptr: ptr::null(),
            len: 0,
        };

        // SAFETY: `self.row_iter` is positioned on a valid row.
        let has_selection = unsafe {
            let _ = ffi::ghostty_render_state_row_get(
                self.row_iter,
                ffi::GHOSTTY_RENDER_STATE_ROW_DATA_VIEWPORT_Y,
                (&raw mut viewport_y).cast(),
            );
            let _ = ffi::ghostty_render_state_row_get(
                self.row_iter,
                ffi::GHOSTTY_RENDER_STATE_ROW_DATA_ID,
                (&raw mut raw_id).cast(),
            );
            let rc_cells = ffi::ghostty_render_state_row_get(
                self.row_iter,
                ffi::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW,
                (&raw mut cells_view).cast(),
            );
            if rc_cells != ffi::GHOSTTY_SUCCESS {
                return Err(VtError::Ffi(rc_cells));
            }
            ffi::ghostty_render_state_row_get(
                self.row_iter,
                ffi::GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                (&raw mut raw_sel).cast(),
            ) == ffi::GHOSTTY_SUCCESS
        };

        let selection = has_selection.then_some(RowSelection {
            start_x: raw_sel.start_x,
            end_x: raw_sel.end_x,
        });

        self.cell_buf.clear();
        self.grapheme_buf.clear();
        self.style_cache.clear();

        if cells_view.ptr.is_null() || cells_view.len == 0 {
            return Ok((viewport_y, RowId(raw_id.bits), selection));
        }

        // SAFETY: `cells_view` is borrowed from `self.raw` and valid while `self` is unmutated.
        let raw_cells = unsafe { std::slice::from_raw_parts(cells_view.ptr, cells_view.len) };
        let mut row_cells_populated = false;

        let (default_fg, default_bg, palette) = {
            let meta = self.ready_meta()?;
            (
                meta.colors.foreground,
                meta.colors.background,
                meta.colors.palette,
            )
        };

        for (col_idx, &raw_cell) in raw_cells.iter().enumerate() {
            let tag = ffi::cell_content_tag(raw_cell);
            let style_id = ffi::cell_style_id(raw_cell);
            let wide = match ffi::cell_wide(raw_cell) {
                ffi::GHOSTTY_CELL_WIDE_WIDE => CellWide::Wide,
                ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL => CellWide::SpacerTail,
                ffi::GHOSTTY_CELL_WIDE_SPACER_HEAD => CellWide::SpacerHead,
                _ => CellWide::Narrow,
            };
            let selected = selection
                .is_some_and(|s| (col_idx as u16) >= s.start_x && (col_idx as u16) <= s.end_x);

            // Populate GhosttyRenderStateRowCells lazily ONLY if a cell has styling or graphemes!
            let need_row_cells =
                style_id != 0 || tag == ffi::GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME;
            if need_row_cells && !row_cells_populated {
                let mut cells_handle = self.row_cells;
                // SAFETY: Populates pre-allocated `self.row_cells` for current row.
                let rc = unsafe {
                    ffi::ghostty_render_state_row_get(
                        self.row_iter,
                        ffi::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                        (&raw mut cells_handle).cast(),
                    )
                };
                if rc != ffi::GHOSTTY_SUCCESS {
                    return Err(VtError::Ffi(rc));
                }
                row_cells_populated = true;
            }

            let content = match tag {
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT => {
                    let cp = ffi::cell_codepoint(raw_cell);
                    if cp == 0 {
                        CellContent::Empty
                    } else {
                        char::from_u32(cp)
                            .map(CellContent::Codepoint)
                            .unwrap_or(CellContent::Empty)
                    }
                }
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME => {
                    // SAFETY: `self.row_cells` is populated; select `col_idx` and read UTF-8 cluster.
                    let rc_sel = unsafe {
                        ffi::ghostty_render_state_row_cells_select(self.row_cells, col_idx as u16)
                    };
                    if rc_sel != ffi::GHOSTTY_SUCCESS {
                        return Err(VtError::Ffi(rc_sel));
                    }
                    let offset = self.grapheme_buf.len() as u32;
                    let mut stack = [0u8; 64];
                    let mut gbuf = ffi::GhosttyBuffer {
                        ptr: stack.as_mut_ptr(),
                        cap: stack.len(),
                        len: 0,
                    };
                    // SAFETY: `gbuf` points to writable 64-byte stack buffer.
                    let rc = unsafe {
                        ffi::ghostty_render_state_row_cells_get(
                            self.row_cells,
                            ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                            (&raw mut gbuf).cast(),
                        )
                    };
                    if rc == ffi::GHOSTTY_SUCCESS && gbuf.len > 0 {
                        let clamped = clamp_utf8_len(&stack[..gbuf.len], u16::MAX as usize);
                        self.grapheme_buf.extend_from_slice(&stack[..clamped]);
                        CellContent::Grapheme {
                            offset,
                            len: clamped as u16,
                        }
                    } else if rc == ffi::GHOSTTY_OUT_OF_SPACE && gbuf.len > 0 {
                        let start = self.grapheme_buf.len();
                        self.grapheme_buf.resize(start + gbuf.len, 0);
                        let mut gbuf2 = ffi::GhosttyBuffer {
                            ptr: self.grapheme_buf[start..].as_mut_ptr(),
                            cap: gbuf.len,
                            len: 0,
                        };
                        let rc2 = unsafe {
                            ffi::ghostty_render_state_row_cells_get(
                                self.row_cells,
                                ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                                (&raw mut gbuf2).cast(),
                            )
                        };
                        if rc2 == ffi::GHOSTTY_SUCCESS && gbuf2.len > 0 {
                            let clamped = clamp_utf8_len(
                                &self.grapheme_buf[start..start + gbuf2.len],
                                u16::MAX as usize,
                            );
                            self.grapheme_buf.truncate(start + clamped);
                            CellContent::Grapheme {
                                offset,
                                len: clamped as u16,
                            }
                        } else {
                            self.grapheme_buf.truncate(start);
                            CellContent::Empty
                        }
                    } else {
                        CellContent::Empty
                    }
                }
                ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE
                | ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_RGB => CellContent::BgOnly,
                _ => CellContent::Empty,
            };

            // Fast path: plain default cell (`style_id == 0`) requires ZERO style FFI calls!
            let (mut fg, mut bg, underline_color, underline, mut flags) = if style_id == 0 {
                let bg_direct = match tag {
                    ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE => {
                        Some(palette[usize::from(ffi::cell_bg_palette(raw_cell))])
                    }
                    ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_RGB => {
                        Some(Rgb::from_ffi(ffi::cell_bg_rgb(raw_cell)))
                    }
                    _ => None,
                };
                (
                    default_fg,
                    bg_direct,
                    None,
                    UnderlineStyle::None,
                    CellFlags::EMPTY,
                )
            } else {
                let resolved = if let Some(&(_, cached)) =
                    self.style_cache.iter().find(|&&(id, _)| id == style_id)
                {
                    cached
                } else {
                    let mut raw_style = ffi::GhosttyStyle::default();
                    // SAFETY: `self.row_cells` is populated; select `col_idx` and fetch `GhosttyStyle`.
                    unsafe {
                        let rc_sel = ffi::ghostty_render_state_row_cells_select(
                            self.row_cells,
                            col_idx as u16,
                        );
                        if rc_sel != ffi::GHOSTTY_SUCCESS {
                            return Err(VtError::Ffi(rc_sel));
                        }
                        let rc_style = ffi::ghostty_render_state_row_cells_get(
                            self.row_cells,
                            ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                            (&raw mut raw_style).cast(),
                        );
                        if rc_style != ffi::GHOSTTY_SUCCESS {
                            return Err(VtError::Ffi(rc_style));
                        }
                    }
                    let resolved = resolve_style(&raw_style, &palette);
                    self.style_cache.push((style_id, resolved));
                    resolved
                };
                (
                    resolved.fg.unwrap_or(default_fg),
                    resolved.bg,
                    resolved.underline_color,
                    resolved.underline,
                    resolved.flags,
                )
            };

            if flags.contains(CellFlags::INVERSE) {
                let prev_fg = fg;
                fg = bg.unwrap_or(default_bg);
                bg = Some(prev_fg);
            }
            if ffi::cell_has_hyperlink(raw_cell) {
                flags.0 |= CellFlags::HYPERLINK.0;
            }
            if ffi::cell_protected(raw_cell) {
                flags.0 |= CellFlags::PROTECTED.0;
            }
            if selected {
                flags.0 |= CellFlags::SELECTED.0;
            }

            self.cell_buf.push(CellData {
                content,
                wide,
                fg,
                bg,
                underline_color,
                underline,
                flags,
            });
        }

        Ok((viewport_y, RowId(raw_id.bits), selection))
    }
}

/// Clamps a UTF-8 byte slice length to `max_bytes` without splitting a multi-byte scalar.
fn clamp_utf8_len(bytes: &[u8], max_bytes: usize) -> usize {
    if bytes.len() <= max_bytes {
        return bytes.len();
    }
    let mut end = max_bytes;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    end
}

fn resolve_style_color(sc: &ffi::GhosttyStyleColor, palette: &[Rgb; 256]) -> Option<Rgb> {
    match i32::from(sc.tag) {
        ffi::GHOSTTY_STYLE_COLOR_PALETTE => {
            // SAFETY: `tag == PALETTE` selects `palette` arm.
            let idx = unsafe { sc.value.palette };
            Some(palette[usize::from(idx)])
        }
        ffi::GHOSTTY_STYLE_COLOR_RGB => {
            // SAFETY: `tag == RGB` selects `rgb` arm.
            let rgb = unsafe { sc.value.rgb };
            Some(Rgb::from_ffi(rgb))
        }
        _ => None,
    }
}

fn resolve_style(s: &ffi::GhosttyStyle, palette: &[Rgb; 256]) -> ResolvedStyle {
    let mut bits: u16 = 0;
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_BOLD) != 0 {
        bits |= CellFlags::BOLD.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_ITALIC) != 0 {
        bits |= CellFlags::ITALIC.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_FAINT) != 0 {
        bits |= CellFlags::FAINT.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_BLINK) != 0 {
        bits |= CellFlags::BLINK.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_INVERSE) != 0 {
        bits |= CellFlags::INVERSE.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_INVISIBLE) != 0 {
        bits |= CellFlags::INVISIBLE.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0 {
        bits |= CellFlags::STRIKETHROUGH.0;
    }
    if (s.flags & ffi::GHOSTTY_STYLE_FLAG_OVERLINE) != 0 {
        bits |= CellFlags::OVERLINE.0;
    }

    let underline_raw = ((s.flags & ffi::GHOSTTY_STYLE_UNDERLINE_MASK)
        >> ffi::GHOSTTY_STYLE_UNDERLINE_SHIFT) as ffi::GhosttySgrUnderline;
    let underline = match underline_raw {
        ffi::GHOSTTY_SGR_UNDERLINE_SINGLE => UnderlineStyle::Single,
        ffi::GHOSTTY_SGR_UNDERLINE_DOUBLE => UnderlineStyle::Double,
        ffi::GHOSTTY_SGR_UNDERLINE_CURLY => UnderlineStyle::Curly,
        ffi::GHOSTTY_SGR_UNDERLINE_DOTTED => UnderlineStyle::Dotted,
        ffi::GHOSTTY_SGR_UNDERLINE_DASHED => UnderlineStyle::Dashed,
        _ => UnderlineStyle::None,
    };

    let underline_color = if matches!(underline, UnderlineStyle::None) {
        None
    } else {
        resolve_style_color(&s.underline_color, palette)
    };

    ResolvedStyle {
        fg: resolve_style_color(&s.fg_color, palette),
        bg: resolve_style_color(&s.bg_color, palette),
        underline_color,
        underline,
        flags: CellFlags(bits),
    }
}

impl Drop for RenderState {
    fn drop(&mut self) {
        // SAFETY: Every handle was allocated in `RenderState::new` and freed once here.
        unsafe {
            ffi::ghostty_render_state_image_iterator_free(self.image_iter);
            ffi::ghostty_render_state_row_cells_free(self.row_cells);
            ffi::ghostty_render_state_row_iterator_free(self.row_iter);
            ffi::ghostty_render_state_free(self.raw);
        }
    }
}

// ---------------------------------------------------------------------------
// Comprehensive ABI, Snapshot, Kitty PNG, Input, Selection & Search Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn abi_layout_and_discriminants_match_type_manifest() {
        let info = build_info().expect("build_info should succeed");
        assert!(!info.version.is_empty());
        assert!(
            info.kitty_graphics,
            "expected Kitty graphics enabled in libghostty-vt"
        );

        let manifest_str = type_manifest_json().expect("type_manifest_json should succeed");
        let manifest: serde_json::Value =
            serde_json::from_str(manifest_str).expect("manifest JSON must parse");
        let types = manifest["types"].as_object().expect("types map");

        // Verify every bound C struct size and alignment against the live linked library's manifest.
        let check_layout = |name: &str, rust_size: usize, rust_align: usize| {
            let expected_size = types[name]["size"]
                .as_u64()
                .unwrap_or_else(|| panic!("missing size for {name}"))
                as usize;
            let expected_align = types[name]["align"]
                .as_u64()
                .unwrap_or_else(|| panic!("missing align for {name}"))
                as usize;
            assert_eq!(rust_size, expected_size, "ABI size mismatch for {name}");
            assert_eq!(rust_align, expected_align, "ABI align mismatch for {name}");
        };
        let check_enum = |enum_name: &str, member: &str, rust_val: i32| {
            let expected = types[enum_name]["values"][member]
                .as_i64()
                .unwrap_or_else(|| panic!("missing enum {enum_name}.{member}"));
            assert_eq!(
                i64::from(rust_val),
                expected,
                "ABI enum discriminant mismatch for {enum_name}.{member}"
            );
        };

        check_layout(
            "GhosttyAllocatorVtable",
            std::mem::size_of::<ffi::GhosttyAllocatorVtable>(),
            std::mem::align_of::<ffi::GhosttyAllocatorVtable>(),
        );
        check_layout(
            "GhosttyCell",
            std::mem::size_of::<ffi::GhosttyCell>(),
            std::mem::align_of::<ffi::GhosttyCell>(),
        );
        check_layout(
            "GhosttyStyle",
            std::mem::size_of::<ffi::GhosttyStyle>(),
            std::mem::align_of::<ffi::GhosttyStyle>(),
        );
        check_layout(
            "GhosttyStyleColor",
            std::mem::size_of::<ffi::GhosttyStyleColor>(),
            std::mem::align_of::<ffi::GhosttyStyleColor>(),
        );
        check_layout(
            "GhosttyPoint",
            std::mem::size_of::<ffi::GhosttyPoint>(),
            std::mem::align_of::<ffi::GhosttyPoint>(),
        );
        check_layout(
            "GhosttyGridRef",
            std::mem::size_of::<ffi::GhosttyGridRef>(),
            std::mem::align_of::<ffi::GhosttyGridRef>(),
        );
        check_layout(
            "GhosttySelection",
            std::mem::size_of::<ffi::GhosttySelection>(),
            std::mem::align_of::<ffi::GhosttySelection>(),
        );
        check_layout(
            "GhosttySelectionBuffer",
            std::mem::size_of::<ffi::GhosttySelectionBuffer>(),
            std::mem::align_of::<ffi::GhosttySelectionBuffer>(),
        );
        check_layout(
            "GhosttyTerminalSelectWordOptions",
            std::mem::size_of::<ffi::GhosttyTerminalSelectWordOptions>(),
            std::mem::align_of::<ffi::GhosttyTerminalSelectWordOptions>(),
        );
        check_layout(
            "GhosttyTerminalSelectLineOptions",
            std::mem::size_of::<ffi::GhosttyTerminalSelectLineOptions>(),
            std::mem::align_of::<ffi::GhosttyTerminalSelectLineOptions>(),
        );
        check_layout(
            "GhosttyRenderStateColors",
            std::mem::size_of::<ffi::GhosttyRenderStateColors>(),
            std::mem::align_of::<ffi::GhosttyRenderStateColors>(),
        );
        check_layout(
            "GhosttyRenderStateCursor",
            std::mem::size_of::<ffi::GhosttyRenderStateCursor>(),
            std::mem::align_of::<ffi::GhosttyRenderStateCursor>(),
        );
        check_layout(
            "GhosttyRenderStateRowId",
            std::mem::size_of::<ffi::GhosttyRenderStateRowId>(),
            std::mem::align_of::<ffi::GhosttyRenderStateRowId>(),
        );
        check_layout(
            "GhosttyRenderStateRowSelection",
            std::mem::size_of::<ffi::GhosttyRenderStateRowSelection>(),
            std::mem::align_of::<ffi::GhosttyRenderStateRowSelection>(),
        );
        check_layout(
            "GhosttyTerminalScrollbar",
            std::mem::size_of::<ffi::GhosttyTerminalScrollbar>(),
            std::mem::align_of::<ffi::GhosttyTerminalScrollbar>(),
        );
        check_layout(
            "GhosttyTerminalScrollViewport",
            std::mem::size_of::<ffi::GhosttyTerminalScrollViewport>(),
            std::mem::align_of::<ffi::GhosttyTerminalScrollViewport>(),
        );
        check_layout(
            "GhosttyTerminalUnknownSequence",
            std::mem::size_of::<ffi::GhosttyTerminalUnknownSequence>(),
            std::mem::align_of::<ffi::GhosttyTerminalUnknownSequence>(),
        );
        check_layout(
            "GhosttyClipboardWrite",
            std::mem::size_of::<ffi::GhosttyClipboardWrite>(),
            std::mem::align_of::<ffi::GhosttyClipboardWrite>(),
        );
        check_layout(
            "GhosttyClipboardWriteReply",
            std::mem::size_of::<ffi::GhosttyClipboardWriteReply>(),
            std::mem::align_of::<ffi::GhosttyClipboardWriteReply>(),
        );
        check_layout(
            "GhosttyTerminalDesktopNotification",
            std::mem::size_of::<ffi::GhosttyTerminalDesktopNotification>(),
            std::mem::align_of::<ffi::GhosttyTerminalDesktopNotification>(),
        );
        check_layout(
            "GhosttyTerminalProgressReport",
            std::mem::size_of::<ffi::GhosttyTerminalProgressReport>(),
            std::mem::align_of::<ffi::GhosttyTerminalProgressReport>(),
        );
        check_layout(
            "GhosttyTerminalProgramStatus",
            std::mem::size_of::<ffi::GhosttyTerminalProgramStatus>(),
            std::mem::align_of::<ffi::GhosttyTerminalProgramStatus>(),
        );
        check_layout(
            "GhosttySysImage",
            std::mem::size_of::<ffi::GhosttySysImage>(),
            std::mem::align_of::<ffi::GhosttySysImage>(),
        );
        check_layout(
            "GhosttyMouseEncoderSize",
            std::mem::size_of::<ffi::GhosttyMouseEncoderSize>(),
            std::mem::align_of::<ffi::GhosttyMouseEncoderSize>(),
        );

        // Verify GhosttyStyleFlags packed bit positions.
        let style_bits = &types["GhosttyStyleFlags"]["bits"];
        assert_eq!(style_bits["bold"]["lsb"].as_u64(), Some(0));
        assert_eq!(style_bits["italic"]["lsb"].as_u64(), Some(1));
        assert_eq!(style_bits["faint"]["lsb"].as_u64(), Some(2));
        assert_eq!(style_bits["blink"]["lsb"].as_u64(), Some(3));
        assert_eq!(style_bits["inverse"]["lsb"].as_u64(), Some(4));
        assert_eq!(style_bits["invisible"]["lsb"].as_u64(), Some(5));
        assert_eq!(style_bits["strikethrough"]["lsb"].as_u64(), Some(6));
        assert_eq!(style_bits["overline"]["lsb"].as_u64(), Some(7));
        assert_eq!(style_bits["underline"]["lsb"].as_u64(), Some(8));
        assert_eq!(style_bits["underline"]["width"].as_u64(), Some(3));

        // Verify GhosttyCell packed bit positions match our fast-path bitfield decoder.
        let cell_bits = &types["GhosttyCell"]["bits"];
        assert_eq!(cell_bits["content_tag"]["lsb"].as_u64(), Some(0));
        assert_eq!(cell_bits["content_tag"]["width"].as_u64(), Some(2));
        assert_eq!(cell_bits["content"]["lsb"].as_u64(), Some(2));
        assert_eq!(cell_bits["content"]["width"].as_u64(), Some(24));
        assert_eq!(cell_bits["style_id"]["lsb"].as_u64(), Some(26));
        assert_eq!(cell_bits["style_id"]["width"].as_u64(), Some(16));
        assert_eq!(cell_bits["wide"]["lsb"].as_u64(), Some(42));
        assert_eq!(cell_bits["wide"]["width"].as_u64(), Some(2));
        assert_eq!(cell_bits["protected"]["lsb"].as_u64(), Some(44));
        assert_eq!(cell_bits["hyperlink"]["lsb"].as_u64(), Some(45));
        assert_eq!(cell_bits["semantic_content"]["lsb"].as_u64(), Some(46));

        // Verify all key option & data enum discriminants against the linked library's manifest.
        check_enum(
            "GhosttySysOption",
            "USERDATA",
            ffi::GHOSTTY_SYS_OPT_USERDATA,
        );
        check_enum(
            "GhosttySysOption",
            "DECODE_PNG",
            ffi::GHOSTTY_SYS_OPT_DECODE_PNG,
        );
        check_enum("GhosttySysOption", "LOG", ffi::GHOSTTY_SYS_OPT_LOG);
        check_enum(
            "GhosttyFormatterOption",
            "EMIT",
            ffi::GHOSTTY_FORMATTER_OPT_EMIT,
        );
        check_enum(
            "GhosttyFormatterOption",
            "UNWRAP",
            ffi::GHOSTTY_FORMATTER_OPT_UNWRAP,
        );
        check_enum(
            "GhosttyFormatterOption",
            "TRIM",
            ffi::GHOSTTY_FORMATTER_OPT_TRIM,
        );
        check_enum(
            "GhosttyFormatterOption",
            "SELECTION",
            ffi::GHOSTTY_FORMATTER_OPT_SELECTION,
        );
        check_enum(
            "GhosttyFormatterOption",
            "EXTRAS",
            ffi::GHOSTTY_FORMATTER_OPT_EXTRAS,
        );
        check_enum(
            "GhosttyTerminalOption",
            "USERDATA",
            ffi::GHOSTTY_TERMINAL_OPT_USERDATA,
        );
        check_enum(
            "GhosttyTerminalOption",
            "WRITE_PTY",
            ffi::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
        );
        check_enum(
            "GhosttyTerminalOption",
            "BELL",
            ffi::GHOSTTY_TERMINAL_OPT_BELL,
        );
        check_enum(
            "GhosttyTerminalOption",
            "TITLE_CHANGED",
            ffi::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
        );
        check_enum(
            "GhosttyTerminalOption",
            "COLOR_SCHEME",
            ffi::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
        );
        check_enum(
            "GhosttyTerminalOption",
            "COLOR_FOREGROUND",
            ffi::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
        );
        check_enum(
            "GhosttyTerminalOption",
            "COLOR_BACKGROUND",
            ffi::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
        );
        check_enum(
            "GhosttyTerminalOption",
            "COLOR_CURSOR",
            ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
        );
        check_enum(
            "GhosttyTerminalOption",
            "COLOR_PALETTE",
            ffi::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
        );
        check_enum(
            "GhosttyTerminalOption",
            "KITTY_IMAGE_STORAGE_LIMIT",
            ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
        );
        check_enum(
            "GhosttyTerminalOption",
            "KITTY_IMAGE_MEDIUM_FILE",
            ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
        );
        check_enum(
            "GhosttyTerminalOption",
            "SELECTION",
            ffi::GHOSTTY_TERMINAL_OPT_SELECTION,
        );
        check_enum(
            "GhosttyTerminalOption",
            "PWD_CHANGED",
            ffi::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
        );
        check_enum(
            "GhosttyTerminalOption",
            "CLIPBOARD_WRITE",
            ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
        );
        check_enum(
            "GhosttyTerminalOption",
            "SCROLLBACK_MAX_BYTES",
            ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
        );
        check_enum(
            "GhosttyTerminalOption",
            "DESKTOP_NOTIFICATION",
            ffi::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
        );
        check_enum(
            "GhosttyTerminalOption",
            "PROGRESS_REPORT",
            ffi::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
        );
        check_enum(
            "GhosttyTerminalOption",
            "MODE",
            ffi::GHOSTTY_TERMINAL_OPT_MODE,
        );
        check_enum(
            "GhosttyTerminalOption",
            "UNKNOWN_SEQUENCE",
            ffi::GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE,
        );
        check_enum(
            "GhosttyTerminalOption",
            "UNKNOWN_MAX_BYTES",
            ffi::GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES,
        );
        check_enum(
            "GhosttyTerminalOption",
            "RENDER_HOLD",
            ffi::GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
        );
        check_enum(
            "GhosttyTerminalOption",
            "PROGRAM_STATUS",
            ffi::GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
        );
        check_enum(
            "GhosttyTerminalData",
            "KITTY_IMAGE_MEDIUM_FILE",
            ffi::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_MEDIUM_FILE,
        );
        check_enum(
            "GhosttyTerminalData",
            "KITTY_GRAPHICS",
            ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
        );
        check_enum(
            "GhosttyTerminalData",
            "SELECTION",
            ffi::GHOSTTY_TERMINAL_DATA_SELECTION,
        );
        check_enum(
            "GhosttyTerminalData",
            "MODE",
            ffi::GHOSTTY_TERMINAL_DATA_MODE,
        );
        check_enum(
            "GhosttyTerminalData",
            "MOUSE_SHAPE",
            ffi::GHOSTTY_TERMINAL_DATA_MOUSE_SHAPE,
        );
        check_enum(
            "GhosttyRenderStateOption",
            "DIRTY",
            ffi::GHOSTTY_RENDER_STATE_OPT_DIRTY,
        );
        check_enum(
            "GhosttyRenderStateOption",
            "OVERSCAN",
            ffi::GHOSTTY_RENDER_STATE_OPT_OVERSCAN,
        );
        check_enum(
            "GhosttySnapshotDecoderOption",
            "COMPRESS_HISTORY",
            ffi::GHOSTTY_SNAPSHOT_DECODER_OPT_COMPRESS_HISTORY,
        );
        check_enum(
            "GhosttySnapshotDecoderOption",
            "KITTY_IMAGE_STORAGE_LIMIT",
            ffi::GHOSTTY_SNAPSHOT_DECODER_OPT_KITTY_IMAGE_STORAGE_LIMIT,
        );
        check_enum(
            "GhosttyKittyGraphicsImageData",
            "PIXELS",
            ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS,
        );
        check_enum(
            "GhosttyKittyGraphicsImageData",
            "GENERATION",
            ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION,
        );
        check_enum(
            "GhosttyKeyEncoderOption",
            "CURSOR_KEY_APPLICATION",
            ffi::GHOSTTY_KEY_ENCODER_OPT_CURSOR_KEY_APPLICATION,
        );
        check_enum(
            "GhosttyKeyEncoderOption",
            "KITTY_FLAGS",
            ffi::GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS,
        );
        check_enum(
            "GhosttyKeyEncoderOption",
            "BACKARROW_KEY_MODE",
            ffi::GHOSTTY_KEY_ENCODER_OPT_BACKARROW_KEY_MODE,
        );
        check_enum(
            "GhosttyMouseEncoderOption",
            "EVENT",
            ffi::GHOSTTY_MOUSE_ENCODER_OPT_EVENT,
        );
        check_enum(
            "GhosttyMouseEncoderOption",
            "FORMAT",
            ffi::GHOSTTY_MOUSE_ENCODER_OPT_FORMAT,
        );
        check_enum(
            "GhosttyMouseEncoderOption",
            "SIZE",
            ffi::GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
        );
        check_enum(
            "GhosttyMouseEncoderOption",
            "TRACK_LAST_CELL",
            ffi::GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
        );
        check_enum(
            "GhosttySelectionGestureData",
            "AUTOSCROLL",
            ffi::GHOSTTY_SELECTION_GESTURE_DATA_AUTOSCROLL,
        );
        check_enum(
            "GhosttySelectionGestureEventOption",
            "REF",
            ffi::GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
        );
        check_enum(
            "GhosttySelectionGestureEventOption",
            "VIEWPORT",
            ffi::GHOSTTY_SELECTION_GESTURE_EVENT_OPT_VIEWPORT,
        );
        check_enum(
            "GhosttySearchData",
            "STATUS",
            ffi::GHOSTTY_SEARCH_DATA_STATUS,
        );
        check_enum(
            "GhosttySearchData",
            "VIEWPORT_MATCHES",
            ffi::GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES,
        );
        check_enum(
            "GhosttySearchOption",
            "NEEDLE",
            ffi::GHOSTTY_SEARCH_OPT_NEEDLE,
        );
        check_enum(
            "GhosttySearchOption",
            "SELECT_SCROLL",
            ffi::GHOSTTY_SEARCH_OPT_SELECT_SCROLL,
        );

        // Verify GhosttyKey enum discriminants for PhysicalKey.
        let key_vals = types["GhosttyKey"]["values"]
            .as_object()
            .expect("GhosttyKey values");
        assert_eq!(
            key_vals["UNIDENTIFIED"].as_i64(),
            Some(PhysicalKey::Unidentified as i64)
        );
        assert_eq!(key_vals["A"].as_i64(), Some(PhysicalKey::KeyA as i64));
        assert_eq!(key_vals["Z"].as_i64(), Some(PhysicalKey::KeyZ as i64));
        assert_eq!(key_vals["ENTER"].as_i64(), Some(PhysicalKey::Enter as i64));
        assert_eq!(
            key_vals["ARROW_UP"].as_i64(),
            Some(PhysicalKey::ArrowUp as i64)
        );
        assert_eq!(
            key_vals["ESCAPE"].as_i64(),
            Some(PhysicalKey::Escape as i64)
        );
        assert_eq!(key_vals["PASTE"].as_i64(), Some(PhysicalKey::Paste as i64));
    }

    #[test]
    fn rex1_apc_nonce_authentication_and_osc_callbacks() {
        let nonce = 7125604888214214440u64;
        let term = Terminal::new(
            80,
            24,
            TerminalConfig {
                channel_nonce: Some(nonce),
                ..TerminalConfig::default()
            },
        )
        .expect("terminal creation should succeed");

        // Spoofed rex1 APC with wrong nonce MUST be rejected!
        term.write(b"\x1b_rex1;9999999;{\"type\":\"resize\",\"cols\":10,\"rows\":10}\x1b\\");
        assert!(
            term.drain_events().is_empty(),
            "spoofed rex1 APC with wrong nonce must be ignored"
        );

        // Authentic rex1 resize + theme APCs + OSC 7501 + OSC 777 + DEC 2026 hold
        let stream = format!(
            "\x1b_rex1;{nonce};{{\"type\":\"resize\",\"cols\":98,\"rows\":32,\"cell_width_px\":8,\"cell_height_px\":16,\"owner\":null}}\x1b\\\
             \x1b_rex1;{nonce};{{\"type\":\"theme\",\"foreground\":\"#ffffff\",\"background\":\"#121212\",\"scheme\":\"dark\"}}\x1b\\\
             \x1b]7501;state=working:app=claude:progress=42\x1b\\\
             \x1b]777;notify;Build Done;All tests green\x1b\\\
             \x1b[?2026h\x1b[?2031h"
        );
        term.write(stream.as_bytes());
        assert!(
            term.is_render_held(),
            "DEC 2026h should activate render hold"
        );
        assert!(term.is_mode_2031_enabled(), "DEC 2031h should be tracked");

        let events = term.drain_events();
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEvent::RexApc(RexControlApc::Resize {
                cols: 98,
                rows: 32,
                ..
            })
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TerminalEvent::RexApc(RexControlApc::Theme { .. })))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEvent::ProgramStatus(ProgramStatusReport {
                state: ProgramStatusState::Working,
                progress: Some(42),
                ..
            })
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEvent::DesktopNotification { title, body }
                if title == "Build Done" && body == "All tests green"
        )));

        // Apply resize & theme APCs to terminal.
        for ev in &events {
            if let TerminalEvent::RexApc(apc) = ev {
                term.apply_rex_apc(apc)
                    .expect("apply_rex_apc should succeed");
            }
        }
        assert_eq!(term.size().unwrap(), (98, 32));

        // Release DEC 2026 hold
        term.write(b"\x1b[?2026l");
        assert!(!term.is_render_held());
    }

    #[test]
    fn streaming_snapshot_decode_ready_background_and_dirty_row_ids() {
        // Build a synthetic terminal with multi-page scrollback (1,200 lines exceeds a single
        // Ghostty Page so older pages arrive after READY inside HISTORY!), encode to GHOSTSNP,
        // append a rex1 resize APC, and stream it in small 256-byte chunks!
        let src = Terminal::new(
            80,
            12,
            TerminalConfig {
                scrollback_max_bytes: Some(2 * 1024 * 1024),
                ..TerminalConfig::default()
            },
        )
        .unwrap();
        for i in 0..1200 {
            src.write(
                format!("\x1b[38;2;120;200;255mLine {i:04}\x1b[0m hello omarex scrollback\r\n")
                    .as_bytes(),
            );
        }
        let mut payload = src
            .encode_snapshot()
            .expect("snapshot encode should succeed");
        let snapshot_len = payload.len();
        let trailing_apc =
            b"\x1b_rex1;42;{\"type\":\"resize\",\"cols\":80,\"rows\":12,\"cell_width_px\":8,\"cell_height_px\":16,\"owner\":null}\x1b\\";
        payload.extend_from_slice(trailing_apc);

        let mut decoder = SnapshotDecoder::new(TerminalConfig {
            channel_nonce: Some(42),
            ..TerminalConfig::default()
        })
        .expect("decoder new");

        let mut restored: Option<Terminal> = None;
        let mut pages_total = 0usize;
        let mut collected_trailing = Vec::new();

        for chunk in payload.chunks(256) {
            match decoder.feed(chunk).expect("feed chunk") {
                SnapshotFeedStatus::NeedMoreData => {}
                SnapshotFeedStatus::Ready(term) => {
                    assert!(restored.is_none(), "Ready must fire exactly once");
                    restored = Some(term);
                }
                SnapshotFeedStatus::Buffered => {
                    match decoder.step_background(Duration::from_millis(2)).unwrap() {
                        BackgroundStep::Progress { pages_decoded, .. } => {
                            pages_total += pages_decoded;
                        }
                        BackgroundStep::Finished {
                            trailing_bytes,
                            pages_decoded,
                            ..
                        } => {
                            pages_total += pages_decoded;
                            collected_trailing.extend_from_slice(&trailing_bytes);
                        }
                        BackgroundStep::NeedMoreData => {}
                    }
                }
            }
        }

        let term = restored.expect("should reach READY while streaming");
        // Drain remaining background history to FINISH (or drain any post-FINISH overflow).
        let consumed = loop {
            match decoder.step_background(Duration::from_millis(10)).unwrap() {
                BackgroundStep::Progress { pages_decoded, .. } => pages_total += pages_decoded,
                BackgroundStep::Finished {
                    consumed_bytes,
                    trailing_bytes,
                    pages_decoded,
                    ..
                } => {
                    pages_total += pages_decoded;
                    collected_trailing.extend_from_slice(&trailing_bytes);
                    break consumed_bytes;
                }
                BackgroundStep::NeedMoreData => {
                    panic!("unexpected NeedMoreData after full payload")
                }
            }
        };

        assert!(decoder.is_finished());
        assert_eq!(
            consumed, snapshot_len,
            "SOURCE_OFFSET must match exact GHOSTSNP end"
        );
        assert_eq!(
            collected_trailing, trailing_apc,
            "trailing bytes after FINISH must be preserved across chunk boundaries"
        );
        assert!(
            pages_total >= 1,
            "expected multi-page scrollback history loaded in background (got {pages_total})"
        );

        // Feed trailing rex1 APC and verify it parses cleanly.
        term.write(&collected_trailing);
        let evs = term.drain_events();
        assert!(evs.iter().any(|e| matches!(
            e,
            TerminalEvent::RexApc(RexControlApc::Resize {
                cols: 80,
                rows: 12,
                ..
            })
        )));

        // Verify two-phase RenderState, RowId caching, and zero-alloc dirty row extraction.
        let mut rs = RenderState::new().unwrap();
        let snap = rs
            .start_update(&term, Overscan { above: 1, below: 1 })
            .unwrap()
            .finish()
            .unwrap();
        assert!(
            snap.scrollbar.total >= 1200,
            "all 1200 scrollback rows should be restored (got {})",
            snap.scrollbar.total
        );
        assert_ne!(rs.dirty_state(), DirtyState::Clean);

        let mut seen_ids = Vec::new();
        let mut found_text = false;
        rs.for_each_dirty_row(|row| {
            seen_ids.push((row.viewport_y, row.row_id));
            let line: String = row
                .cells
                .iter()
                .filter_map(|c| match c.content {
                    CellContent::Codepoint(ch) => Some(ch),
                    _ => None,
                })
                .collect();
            if line.contains("Line 1199") {
                found_text = true;
            }
        })
        .unwrap();
        assert!(
            found_text,
            "expected active viewport text 'Line 1199' in dirty rows"
        );
        rs.clean().unwrap();

        // Second render update with no new writes MUST report DirtyState::Clean (0 dirty rows!).
        rs.start_update(&term, Overscan { above: 1, below: 1 })
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(rs.dirty_state(), DirtyState::Clean);
        let mut dirty_count = 0;
        rs.for_each_dirty_row(|_| dirty_count += 1).unwrap();
        assert_eq!(dirty_count, 0);
    }

    #[test]
    fn live_captured_rex_ghostsnp_fixture_decodes_cleanly() {
        let sample_path = std::path::Path::new("/tmp/omarex-re/sample_stream.bin");
        let Ok(live_bytes) = std::fs::read(sample_path) else {
            return;
        };
        let (live_term, consumed_live) =
            SnapshotDecoder::decode_slice(&live_bytes, TerminalConfig::default())
                .expect("live Rex GHOSTSNP fixture should decode");
        assert_eq!(consumed_live, 11300);
        assert_eq!(live_term.size().unwrap(), (98, 32));
        // Feed trailing rex1 resize + theme APCs captured from the live Rex server!
        live_term.set_rex_apc_auth(RexApcAuth::RequireNonce(7125604888214214440));
        live_term.write(&live_bytes[consumed_live..]);
        let evs = live_term.drain_events();
        assert_eq!(evs.len(), 2, "expected live rex1 resize + theme APCs");
    }

    #[test]
    fn zero_alloc_grapheme_and_styled_cell_rendering() {
        let term = Terminal::new(40, 4, TerminalConfig::default()).unwrap();
        // Styled text + RGB foreground + combining grapheme cluster (e + U+0301 acute accent)
        term.write("\x1b[1;3;4:3;38;2;250;100;50mHi e\u{0301}\x1b[0m".as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();

        let mut found_grapheme = None;
        let mut found_style = false;
        rs.for_each_dirty_row(|row| {
            if row.viewport_y == 0 {
                for cell in row.cells {
                    if let Some(g) = row.cell_grapheme(cell) {
                        found_grapheme = Some(g.to_owned());
                    }
                    if cell.content == CellContent::Codepoint('H') {
                        assert!(cell.flags.contains(CellFlags::BOLD));
                        assert!(cell.flags.contains(CellFlags::ITALIC));
                        assert_eq!(cell.underline, UnderlineStyle::Curly);
                        assert_eq!(cell.fg, Rgb::new(250, 100, 50));
                        found_style = true;
                    }
                }
            }
        })
        .unwrap();
        assert!(found_style, "expected bold/italic/curly/RGB styled 'H'");
        assert_eq!(found_grapheme.as_deref(), Some("e\u{0301}"));
    }

    #[test]
    fn kitty_graphics_png_decode_and_placement_iteration() {
        // Generate a real 4x4 RGBA PNG in memory using the `image` crate.
        let mut img = image::RgbaImage::new(4, 4);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([0x11, 0x88, 0xEE, 0xFF]);
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode test PNG");

        // Base64-encode without extra deps.
        let b64 = base64_encode(&png_bytes);

        let term = Terminal::new(80, 24, TerminalConfig::default()).unwrap();
        term.resize(80, 24, 8, 16).unwrap();

        // Transmit & display Kitty PNG (`a=T,f=100,t=d,i=7,c=2,r=1`) -> triggers `decode_png_cb`!
        let seq = format!("\x1b_Ga=T,f=100,t=d,i=7,c=2,r=1;{b64}\x1b\\");
        term.write(seq.as_bytes());

        let mut rs = RenderState::new().unwrap();
        let snap = rs
            .start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        assert!(
            snap.kitty_storage_generation > 0,
            "Kitty storage generation must advance"
        );
        assert!(
            rs.image_placements_generation() > 0,
            "placements generation must advance"
        );

        let mut placements = Vec::new();
        rs.kitty_placements(&mut placements).unwrap();
        assert_eq!(placements.len(), 1, "expected 1 Kitty image placement");
        let p = placements[0];
        assert_eq!(p.image_id, 7);
        assert_eq!(p.grid_cols, 2);
        assert_eq!(p.grid_rows, 1);
        assert_eq!(p.z_layer, KittyImageLayer::AboveText);

        let pixels = read_kitty_image_for_placement(&term, &rs, &p)
            .expect("read_kitty_image_for_placement should succeed")
            .expect("image 7 should be present and decoded");
        assert_eq!(pixels.width, 4);
        assert_eq!(pixels.height, 4);
        assert_eq!(pixels.generation, p.generation);
        assert_eq!(pixels.rgba8.len(), 4 * 4 * 4);
        assert_eq!(&pixels.rgba8[0..4], &[0x11, 0x88, 0xEE, 0xFF]);
    }

    #[test]
    fn key_encoder_kitty_shift_enter_and_german_layout() {
        let mut enc = KeyEncoder::new().unwrap();
        enc.set_kitty_flags(KittyKeyboardFlags::DISAMBIGUATE);

        // 1. Shift+Enter under Kitty disambiguate flags -> `CSI 13 ; 2 u` (`\x1b[13;2u`)
        let mut out = Vec::new();
        enc.encode(
            &KeyEventInput {
                action: KeyAction::Press,
                key: PhysicalKey::Enter,
                mods: Modifiers::SHIFT,
                consumed_mods: Modifiers::NONE,
                utf8: None,
                unshifted_codepoint: Some('\r'),
                composing: false,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"\x1b[13;2u", "Shift+Enter must emit Kitty CSI 13;2u");

        // 2. German QWERTZ characters: ä, ö, ü, ß, and `@` via AltGr (ALT_RIGHT consumed!)
        for (phys, ch, mods, consumed) in [
            (PhysicalKey::Quote, 'ä', Modifiers::NONE, Modifiers::NONE),
            (
                PhysicalKey::Semicolon,
                'ö',
                Modifiers::NONE,
                Modifiers::NONE,
            ),
            (
                PhysicalKey::BracketLeft,
                'ü',
                Modifiers::NONE,
                Modifiers::NONE,
            ),
            (PhysicalKey::Minus, 'ß', Modifiers::NONE, Modifiers::NONE),
            (
                PhysicalKey::KeyQ,
                '@',
                Modifiers::ALT_RIGHT,
                Modifiers::ALT_RIGHT,
            ),
        ] {
            let mut buf = [0u8; 4];
            let text = ch.encode_utf8(&mut buf);
            out.clear();
            enc.encode(
                &KeyEventInput {
                    action: KeyAction::Press,
                    key: phys,
                    mods,
                    consumed_mods: consumed,
                    utf8: Some(text),
                    unshifted_codepoint: Some(ch),
                    composing: false,
                },
                &mut out,
            )
            .unwrap();
            assert_eq!(
                std::str::from_utf8(&out).unwrap(),
                text,
                "German character '{ch}' must encode cleanly without bogus ESC prefix"
            );
        }

        // 3. Mouse encoder SGR + Shift-bypass check + Paste + Focus + Mode 2031
        let mut menc = MouseEncoder::new().unwrap();
        menc.set_tracking_mode(MouseTrackingMode::Normal);
        menc.set_format(MouseFormat::Sgr);
        menc.set_geometry(MouseGeometry {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        });
        out.clear();
        let sent = menc
            .encode_event(
                &MouseEvent {
                    kind: MouseEventKind::Press(MouseButton::Left),
                    mods: Modifiers::NONE,
                    x: 25.0,
                    y: 45.0,
                },
                &mut out,
            )
            .unwrap();
        assert!(sent);
        assert_eq!(out, b"\x1b[<0;3;3M");

        out.clear();
        let bypassed = menc
            .encode_event(
                &MouseEvent {
                    kind: MouseEventKind::Press(MouseButton::Left),
                    mods: Modifiers::SHIFT,
                    x: 25.0,
                    y: 45.0,
                },
                &mut out,
            )
            .unwrap();
        assert!(!bypassed, "Shift+click must bypass mouse reporting");
        assert!(out.is_empty());

        assert!(is_paste_safe(b"hello world"));
        assert!(!is_paste_safe(b"rm -rf /\n"));
        assert_eq!(encode_paste(b"hi", true).unwrap(), b"\x1b[200~hi\x1b[201~");
        assert_eq!(encode_focus(true).unwrap(), b"\x1b[I");
        assert_eq!(encode_focus(false).unwrap(), b"\x1b[O");
        assert_eq!(
            encode_color_scheme_report(ColorScheme::Dark).unwrap(),
            b"\x1b[?997;1n"
        );
    }

    #[test]
    fn viewport_bg_snapshot_identifies_dominant_and_non_dominant_code_spans() {
        let term = Terminal::new(60, 8, TerminalConfig::default()).unwrap();
        // Simulate a TUI with explicit dark base bg (26,27,38) and inline code bg (65,72,104).
        term.write(
            concat!(
                "\x1b[48;2;26;27;38m\x1b[2J\x1b[H",
                "Run \x1b[48;2;65;72;104mopencode auth login\x1b[48;2;26;27;38m now\r\n",
                "Inverted \x1b[7mcursor\x1b[27m ignored",
            )
            .as_bytes(),
        );

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        assert_eq!(bg_snap.cols, 60);
        assert_eq!(bg_snap.rows, 8);
        assert_eq!(
            bg_snap.dominant_bg,
            Some(Rgb {
                r: 26,
                g: 27,
                b: 38
            })
        );
        let code_span = bg_snap
            .spans
            .iter()
            .find(|s| {
                s.bg == Some(Rgb {
                    r: 65,
                    g: 72,
                    b: 104,
                })
            })
            .expect("inline code background span must be detected");
        assert_eq!(
            code_span.span,
            RowCellSpan {
                row: 0,
                start_col: 4,
                end_col: 23,
            }
        );
        // Inverse-flagged cells on row 1 ([9, 15)) must not overlap any styled span.
        assert!(
            !bg_snap
                .spans
                .iter()
                .any(|s| s.span.row == 1 && s.span.start_col < 15 && s.span.end_col > 9),
            "inverse cells must be excluded from bg spans"
        );
    }

    #[test]
    fn viewport_bg_snapshot_preserves_large_code_block_and_tie_breaks_deterministically() {
        // 1. Default-bg terminal with a 6-of-8 full-width code block keeps dominant_bg == None.
        let term = Terminal::new(60, 8, TerminalConfig::default()).unwrap();
        let code_bg = "\x1b[48;2;40;44;52m";
        let reset = "\x1b[49m";
        let payload = format!(
            concat!(
                "Header\r\n",
                "{code_bg}items = [\x1b[K\r\n",
                "  1,\x1b[K\r\n",
                "  2,\x1b[K\r\n",
                "  3,\x1b[K\r\n",
                "  4,\x1b[K\r\n",
                "]\x1b[K{reset}\r\n",
                "Footer",
            ),
            code_bg = code_bg,
            reset = reset,
        );
        term.write(payload.as_bytes());
        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        assert_eq!(bg_snap.dominant_bg, None);
        let code_rows: std::collections::HashSet<u32> = bg_snap
            .spans
            .iter()
            .filter(|s| {
                s.bg == Some(Rgb {
                    r: 40,
                    g: 44,
                    b: 52,
                })
            })
            .map(|s| s.span.row)
            .collect();
        assert_eq!(
            code_rows,
            std::collections::HashSet::from([1, 2, 3, 4, 5, 6])
        );

        // 2. Custom-canvas TUI with an inset 6-of-8 code block keeps canvas as dominant_bg.
        let term2 = Terminal::new(60, 8, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m";
        let payload2 = format!(
            concat!(
                "{base}\x1b[2J\x1b[H",
                "Header\r\n",
                "  {code_bg}items = [                                            {base}\r\n",
                "  {code_bg}  1,                                                 {base}\r\n",
                "  {code_bg}  2,                                                 {base}\r\n",
                "  {code_bg}  3,                                                 {base}\r\n",
                "  {code_bg}  4,                                                 {base}\r\n",
                "  {code_bg}]                                                    {base}\r\n",
                "Footer",
            ),
            base = base,
            code_bg = code_bg,
        );
        term2.write(payload2.as_bytes());
        let mut rs2 = RenderState::new().unwrap();
        rs2.start_update(&term2, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let bg_snap2 = rs2.viewport_bg_snapshot().unwrap();
        assert_eq!(
            bg_snap2.dominant_bg,
            Some(Rgb {
                r: 26,
                g: 27,
                b: 38
            })
        );
        let code_rows2: std::collections::HashSet<u32> = bg_snap2
            .spans
            .iter()
            .filter(|s| {
                s.bg == Some(Rgb {
                    r: 40,
                    g: 44,
                    b: 52,
                })
            })
            .map(|s| s.span.row)
            .collect();
        assert_eq!(
            code_rows2,
            std::collections::HashSet::from([1, 2, 3, 4, 5, 6])
        );
    }

    #[test]
    fn viewport_bg_snapshot_aligns_concealed_spans_after_wide_emoji() {
        let term = Terminal::new(60, 4, TerminalConfig::default()).unwrap();
        term.write("echo \u{2705}\x1b[8mx\x1b[28m".as_bytes());
        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let hl = rs.viewport_hyperlink_cells().unwrap();
        let link_snap = viewport_link_snapshot(&term, &hl).unwrap();
        let line = link_snap.soft_wrapped_lines.first().expect("line present");
        let line_spans = line.cell_spans_for_char_range(0..line.char_cells().len());
        assert!(
            line_spans.iter().any(|s| {
                bg_snap
                    .concealed_spans
                    .iter()
                    .any(|c| c.row == s.row && s.start_col < c.end_col && c.start_col < s.end_col)
            }),
            "concealed span {:?} must overlap UnwrappedLine span {:?}",
            bg_snap.concealed_spans,
            line_spans
        );
    }

    #[test]
    fn viewport_link_snapshot_captures_osc8_and_lines_after_blanks() {
        let term = Terminal::new(80, 12, TerminalConfig::default()).unwrap();
        term.write(
            b"Top https://top.example\r\n\
              \r\n\
              \r\n\
              \r\n\
              Visit \x1b]8;;https://superlogical.com/rex\x1b\\Rex Docs\x1b]8;;\x1b\\ now\r\n\
              \r\n\
              \r\n\
              Bottom https://bottom.example",
        );

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let snap = viewport_link_snapshot(&term, &hl_cells).unwrap();

        assert_eq!(snap.osc8_spans.len(), 1);
        assert_eq!(snap.osc8_spans[0].uri, "https://superlogical.com/rex");
        assert_eq!(
            snap.osc8_spans[0].span,
            RowCellSpan {
                row: 4,
                start_col: 6,
                end_col: 14,
            }
        );

        let bottom = snap
            .lines
            .iter()
            .find(|l| l.text().contains("https://bottom.example"))
            .expect("bottom line after blank rows must be present");
        let start = bottom.text().find("https://bottom.example").unwrap();
        let spans = bottom.cell_spans_for_char_range(start..start + "https://bottom.example".len());
        assert_eq!(
            spans,
            vec![RowCellSpan {
                row: 7,
                start_col: 7,
                end_col: 29,
            }]
        );
    }

    #[test]
    fn selection_gestures_hyperlinks_and_scrollback_search() {
        let term = Terminal::new(80, 10, TerminalConfig::default()).unwrap();
        term.write(
            b"Alpha beta gamma\r\n\
              Visit \x1b]8;;https://superlogical.com/rex\x1b\\Rex Docs\x1b]8;;\x1b\\ now\r\n\
              Target needle ALPHA here\r\n",
        );

        // OSC 8 hyperlink extraction
        let url = hyperlink_at(&term, 7, 1).unwrap();
        assert_eq!(url.as_deref(), Some("https://superlogical.com/rex"));
        assert_eq!(hyperlink_at(&term, 0, 1).unwrap(), None);

        // Word selection & plain-text extraction
        assert!(select_word(&term, 6, 0).unwrap());
        assert_eq!(
            selection_text(&term, true, true).unwrap().as_deref(),
            Some("beta")
        );

        // Drag selection gesture (linear & rectangular)
        let mut gesture = SelectionGesture::new(&term).unwrap();
        let geom = SelectionGeometry {
            columns: 80,
            cell_width: 10,
            padding_left: 0,
            screen_height: 200,
        };
        gesture.press(0, 0, 5.0, 10.0, 1_000_000).unwrap();
        assert!(gesture.drag(9, 0, 95.0, 10.0, geom, false).unwrap());
        gesture.release(Some((9, 0))).unwrap();
        let dragged = selection_text(&term, true, true)
            .unwrap()
            .unwrap_or_default();
        assert!(
            dragged.starts_with("Alpha bet"),
            "unexpected dragged selection: {dragged:?}"
        );

        // Rectangular (Alt+drag) block selection across rows 0..=1, cols 0..=4
        gesture.reset();
        gesture.press(0, 0, 1.0, 10.0, 10_000_000_000).unwrap();
        assert!(gesture.drag(4, 1, 49.0, 30.0, geom, true).unwrap());
        gesture.release(Some((4, 1))).unwrap();
        let rect_text = selection_text(&term, true, true)
            .unwrap()
            .unwrap_or_default();
        assert_eq!(
            rect_text, "Alpha\nVisit",
            "unexpected rectangular selection: {rect_text:?}"
        );
        clear_selection(&term).unwrap();
        assert_eq!(selection_text(&term, true, true).unwrap(), None);

        // Scrollback search (ASCII case-insensitive!)
        let mut search = TerminalSearch::new(&term).unwrap();
        search.set_needle("alpha").unwrap();
        search.run().unwrap();
        assert_eq!(search.status().unwrap(), SearchStatus::Complete);
        assert_eq!(search.total_matches().unwrap(), 2);

        let vmatches = search.viewport_matches().unwrap();
        assert_eq!(vmatches.len(), 2);
        assert!(search.select_next().unwrap());
        assert_eq!(search.selected_index().unwrap(), Some(0));
        assert!(search.select_next().unwrap());
        assert_eq!(search.selected_index().unwrap(), Some(1));
    }

    #[test]
    fn scroll_region_tracks_live_decstbm_reset_resize_and_snapshot_restore() {
        let term = Terminal::new(80, 24, TerminalConfig::default()).unwrap();
        assert_eq!(term.scroll_region(), None);

        // Set DECSTBM scroll region rows 1..20 (1-based) => 0..=19 (0-based).
        term.write(b"\x1b[1;20r");
        assert_eq!(term.scroll_region(), Some((0, 19)));

        // Snapshot export + restore must preserve the active DECSTBM scroll region immediately.
        let snap = term.encode_snapshot().unwrap();
        let mut decoder = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        let restored = match decoder.feed(&snap).unwrap() {
            SnapshotFeedStatus::Ready(t) => t,
            SnapshotFeedStatus::NeedMoreData => {
                panic!("expected SnapshotFeedStatus::Ready, got NeedMoreData")
            }
            SnapshotFeedStatus::Buffered => {
                panic!("expected SnapshotFeedStatus::Ready, got Buffered")
            }
        };
        assert_eq!(restored.scroll_region(), Some((0, 19)));

        // Resetting DECSTBM (`\x1b[r`) clears the restricted region.
        term.write(b"\x1b[r");
        assert_eq!(term.scroll_region(), None);

        // Resizing resets DECSTBM in `libghostty-vt` and updates tracker cleanly.
        term.write(b"\x1b[2;15r");
        assert_eq!(term.scroll_region(), Some((1, 14)));
        term.resize(90, 30, 10, 20).unwrap();
        assert_eq!(term.scroll_region(), None);
        assert_eq!(term.pixel_size().unwrap(), (900, 600));
    }

    #[test]
    fn logical_line_at_unwraps_soft_wrapped_paths_and_blank_span_checks_scrollback() {
        let term = Terminal::new(20, 6, TerminalConfig::default()).unwrap();
        // Write a long path that soft-wraps across 2 rows on a 20-column grid.
        term.write(b"open /home/user/projects/omarex/README.md now\r\n");
        let (line_row0, col_row0) = logical_line_at(&term, 6, 0).unwrap().expect("row 0 line");
        let (line_row1, col_row1) = logical_line_at(&term, 3, 1).unwrap().expect("row 1 line");
        assert!(
            line_row0.contains("/home/user/projects/omarex/README.md"),
            "expected unwrapped full path on row 0, got {line_row0:?}"
        );
        assert_eq!(line_row0, line_row1);
        assert_eq!(col_row0, 6);
        assert!(
            col_row1 >= 20,
            "expected row 1 char index to include wrapped prefix, got {col_row1}"
        );

        // Push rows into scrollback and verify `viewport_row_span_is_blank` works for negative rows.
        term.write(b"\r\n\r\n\r\n\r\n\r\nbottom line\r\n");
        assert_eq!(
            viewport_row_span_is_blank(&term, 0, 0, 10).unwrap(),
            Some(true)
        );
        // Row 0 of the original output scrolled above the viewport (`viewport_row < 0`).
        let mut saw_non_blank_scrollback = false;
        for neg_row in -8..0 {
            if viewport_row_span_is_blank(&term, neg_row, 0, 15).unwrap() == Some(false) {
                saw_non_blank_scrollback = true;
                break;
            }
        }
        assert!(
            saw_non_blank_scrollback,
            "expected viewport_row_span_is_blank to detect non-blank scrollback row"
        );
    }

    #[test]
    fn kitty_graphics_decodes_jpeg_webp_and_supports_local_file_medium_option() {
        use std::io::Cursor;

        // 1. Verify JPEG payload via Kitty `f=100,t=d` decodes through `decode_png_cb`.
        let mut img = image::RgbaImage::new(4, 4);
        for px in img.pixels_mut() {
            *px = image::Rgba([0xCC, 0x44, 0x22, 0xFF]);
        }
        let dyn_img = image::DynamicImage::ImageRgba8(img);

        let mut jpeg_bytes = Vec::new();
        dyn_img
            .to_rgb8()
            .write_to(&mut Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
            .expect("encode test JPEG");
        let jpeg_b64 = base64_encode(&jpeg_bytes);

        let term = Terminal::new(80, 24, TerminalConfig::default()).unwrap();
        term.resize(80, 24, 8, 16).unwrap();
        assert!(
            !term.kitty_image_medium_file().unwrap(),
            "file medium must default to false for remote/untrusted safety"
        );

        let seq_jpg = format!("\x1b_Ga=T,f=100,t=d,i=11,c=2,r=1;{jpeg_b64}\x1b\\");
        term.write(seq_jpg.as_bytes());
        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let mut placements = Vec::new();
        rs.kitty_placements(&mut placements).unwrap();
        let p_jpg = placements
            .iter()
            .find(|p| p.image_id == 11)
            .copied()
            .expect("placement for JPEG 11");
        let jpg_pixels = read_kitty_image_for_placement(&term, &rs, &p_jpg)
            .expect("read_kitty_image JPEG")
            .expect("JPEG image 11 should decode cleanly");
        assert_eq!((jpg_pixels.width, jpg_pixels.height), (4, 4));

        // 2. Verify WebP payload via Kitty `f=100,t=d` decodes through `decode_png_cb`.
        let mut webp_bytes = Vec::new();
        dyn_img
            .write_to(&mut Cursor::new(&mut webp_bytes), image::ImageFormat::WebP)
            .expect("encode test WebP");
        let webp_b64 = base64_encode(&webp_bytes);
        let seq_webp = format!("\x1b_Ga=T,f=100,t=d,i=12,c=2,r=1;{webp_b64}\x1b\\");
        term.write(seq_webp.as_bytes());
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        rs.kitty_placements(&mut placements).unwrap();
        let p_webp = placements
            .iter()
            .find(|p| p.image_id == 12)
            .copied()
            .expect("placement for WebP 12");
        let webp_pixels = read_kitty_image_for_placement(&term, &rs, &p_webp)
            .expect("read_kitty_image WebP")
            .expect("WebP image 12 should decode cleanly");
        assert_eq!((webp_pixels.width, webp_pixels.height), (4, 4));

        // 3. Verify `kitty_image_medium_file` option toggles on Terminal & loads local `t=f` file.
        let mut png_bytes = Vec::new();
        dyn_img
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode test PNG");
        let tmp_path = std::env::temp_dir().join(format!(
            "omarex-vt-kitty-file-medium-{}.png",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &png_bytes).expect("write temp png");
        let path_b64 = base64_encode(tmp_path.to_string_lossy().as_bytes());

        // With `kitty_image_medium_file = false`, `t=f` is ignored.
        let seq_file_disabled = format!("\x1b_Ga=T,f=100,t=f,i=13,c=2,r=1;{path_b64}\x1b\\");
        term.write(seq_file_disabled.as_bytes());
        assert!(
            read_kitty_image_verified(
                &term,
                KittyImageRef {
                    screen: ActiveScreen::Primary,
                    image_id: 13,
                    generation: 0,
                }
            )
            .unwrap()
            .is_none(),
            "t=f must remain blocked when kitty_image_medium_file is false"
        );

        // Enable via setter & via TerminalConfig for local blocks.
        term.set_kitty_image_medium_file(true).unwrap();
        assert!(term.kitty_image_medium_file().unwrap());
        let seq_file_enabled = format!("\x1b_Ga=T,f=100,t=f,i=14,c=3,r=2;{path_b64}\x1b\\");
        term.write(seq_file_enabled.as_bytes());
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        rs.kitty_placements(&mut placements).unwrap();
        let p_file = placements
            .iter()
            .find(|p| p.image_id == 14)
            .copied()
            .expect("placement for t=f 14");
        let file_pixels = read_kitty_image_for_placement(&term, &rs, &p_file)
            .expect("read_kitty_image t=f")
            .expect("t=f image 14 should load when kitty_image_medium_file is enabled");
        assert_eq!((file_pixels.width, file_pixels.height), (4, 4));

        let local_term = Terminal::new(
            80,
            24,
            TerminalConfig {
                kitty_image_medium_file: true,
                ..TerminalConfig::default()
            },
        )
        .unwrap();
        assert!(local_term.kitty_image_medium_file().unwrap());

        let _ = std::fs::remove_file(&tmp_path);

        // 4. Verify `kitty_placement_at` hit-testing against live RenderState placements.
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        rs.kitty_placements(&mut placements).unwrap();
        assert!(
            !placements.is_empty(),
            "expected Kitty placements from transmitted images"
        );
        let first = placements[0];
        let hit = kitty_placement_at(
            &placements,
            first.viewport_col.max(0) as u16,
            first.viewport_row.max(0) as u32,
        );
        assert!(hit.is_some(), "expected kitty_placement_at hit on image");
        assert!(
            kitty_placement_at(&placements, 79, 23).is_none(),
            "expected miss outside image bounds"
        );
    }

    #[test]
    fn logical_line_with_tui_unwrap_stitches_tr3x_gutter_wrapped_paths_and_spans() {
        // Exact screenshot layout (86 cols): `│ ` fenced `text` and `sh` blocks with wrapped path.
        let term = Terminal::new(86, 12, TerminalConfig::default()).unwrap();
        let screen = concat!(
            "  • Clickable link: omarex_demo_video_v2.mp4\r\n",
            "  text\r\n",
            "  │ /home/user/.cache/demo/2026-11-26-sample-session-id001/omarex_demo_vide\r\n",
            "  │ o_v2.mp4\r\n",
            "  sh\r\n",
            "  │ xdg-open /home/user/.cache/demo/2026-11-26-sample-session-id001/omarex_de\r\n",
            "  │   mo_video_v2.mp4\r\n",
            "  │ /tmp/a.png\r\n",
            "  │ /tmp/b.png\r\n",
        );
        term.write(screen.as_bytes());

        // Hover row 2 (`│ /home/user/.../omarex_demo_vide`) and row 3 (`│ o_v2.mp4`):
        let u2 = logical_line_with_tui_unwrap_at(&term, 10, 2)
            .unwrap()
            .expect("row 2 unwrapped");
        let u3 = logical_line_with_tui_unwrap_at(&term, 6, 3)
            .unwrap()
            .expect("row 3 unwrapped");
        let expected_path =
            "/home/user/.cache/demo/2026-11-26-sample-session-id001/omarex_demo_video_v2.mp4";
        assert!(
            u2.text.contains(expected_path),
            "expected stitched path on row 2, got {:?}",
            u2.text
        );
        assert_eq!(u2.text, u3.text);

        // Verify per-row cell spans cover BOTH row 2 and row 3 without including row 3's gutter.
        let path_start = u2.text.find(expected_path).unwrap();
        let char_start = u2.text[..path_start].chars().count();
        let char_len = expected_path.chars().count();
        let spans = u2.cell_spans_for_char_range(char_start..(char_start + char_len));
        assert_eq!(
            spans.len(),
            2,
            "expected 2 wrapped row spans, got {spans:?}"
        );
        assert_eq!(spans[0].row, 2);
        assert_eq!(spans[0].start_col, 4);
        assert_eq!(spans[1].row, 3);
        assert_eq!(spans[1].start_col, 4);
        assert_eq!(spans[1].end_col, 12);

        // Hover hanging-indent `sh` block on row 6 (`│   unch_video_v2.mp4`):
        let u6 = logical_line_with_tui_unwrap_at(&term, 8, 6)
            .unwrap()
            .expect("row 6 unwrapped");
        assert!(
            u6.text.contains(expected_path),
            "expected stitched sh path on row 6, got {:?}",
            u6.text
        );
        let sh_start = u6.text.find(expected_path).unwrap();
        let sh_cstart = u6.text[..sh_start].chars().count();
        let sh_spans = u6.cell_spans_for_char_range(sh_cstart..(sh_cstart + char_len));
        assert_eq!(sh_spans.len(), 2);
        assert_eq!(sh_spans[0].row, 5);
        assert_eq!(sh_spans[1].row, 6);
        assert_eq!(sh_spans[1].start_col, 6); // hanging indent skipped!

        // Short consecutive path lines (rows 7 & 8) must NOT be falsely stitched together!
        let u7 = logical_line_with_tui_unwrap_at(&term, 6, 7)
            .unwrap()
            .expect("row 7");
        assert!(u7.text.contains("/tmp/a.png"));
        assert!(!u7.text.contains("/tmp/b.png"));

        // `viewport_text_lines` exposes the full stitched path for bare-filename resolution.
        let all_lines = viewport_text_lines(&term).unwrap();
        assert!(
            all_lines.iter().any(|l| l.contains(expected_path)),
            "expected viewport_text_lines to contain stitched path: {all_lines:?}"
        );
    }

    fn base64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3F) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3F) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn sample_program_bg_gates_on_alt_screen_and_ignores_normal_prompts() {
        let term = Terminal::new(40, 10, TerminalConfig::default()).unwrap();

        // 1. Normal shell with a colored prompt on row 0 must NOT trigger program_bg.
        term.write(b"\x1b[48;2;30;120;200m prompt > \x1b[0mls -la\r\n");
        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        assert!(!term.is_alternate_screen());
        assert_eq!(
            rs.sample_program_bg(term.is_alternate_screen()).unwrap(),
            None
        );

        // 2. Alternate screen with explicit background (#282828) MUST return Some((40,40,40)).
        term.write(b"\x1b[?1049h\x1b[48;2;40;40;40m\x1b[2J\x1b[Hnvim");
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        assert!(term.is_alternate_screen());
        assert_eq!(
            rs.sample_program_bg(term.is_alternate_screen()).unwrap(),
            Some(Rgb {
                r: 40,
                g: 40,
                b: 40
            })
        );

        // 3. Leaving alternate screen clears program_bg back to None.
        term.write(b"\x1b[?1049l");
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        assert!(!term.is_alternate_screen());
        assert_eq!(
            rs.sample_program_bg(term.is_alternate_screen()).unwrap(),
            None
        );
    }

    #[test]
    fn selection_viewport_spans_reports_normal_and_rectangular_bounds() {
        let term = Terminal::new(20, 5, TerminalConfig::default()).unwrap();
        term.write(b"alpha beta gamma\r\nsecond line here\r\nthird line");

        let geom = selection::SelectionGeometry {
            columns: 20,
            cell_width: 10,
            padding_left: 0,
            screen_height: 100,
        };
        let mut g = selection::SelectionGesture::new(&term).unwrap();
        g.press(2, 0, 22.0, 10.0, 1_000_000).unwrap();
        g.drag(7, 1, 79.0, 30.0, geom, false).unwrap();
        g.release(Some((7, 1))).unwrap();

        let spans = selection::selection_viewport_spans(&term).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].row, 0);
        assert_eq!(spans[0].start_col, 2);
        assert_eq!(spans[1].row, 1);
        assert_eq!(spans[1].end_col, 8);

        // Rectangular selection across rows 0..=1, cols 3..=6
        let mut rect_g = selection::SelectionGesture::new(&term).unwrap();
        rect_g.press(3, 0, 32.0, 10.0, 2_000_000_000).unwrap();
        rect_g.drag(6, 1, 69.0, 30.0, geom, true).unwrap();
        rect_g.release(Some((6, 1))).unwrap();

        let rect_spans = selection::selection_viewport_spans(&term).unwrap();
        assert_eq!(
            rect_spans,
            vec![
                selection::RowCellSpan {
                    row: 0,
                    start_col: 3,
                    end_col: 7,
                },
                selection::RowCellSpan {
                    row: 1,
                    start_col: 3,
                    end_col: 7,
                },
            ]
        );
    }

    #[test]
    fn selection_viewport_spans_preserves_terminal_dirty_rows() {
        let term = Terminal::new(20, 4, TerminalConfig::default()).unwrap();
        let mut rs = RenderState::new().unwrap();

        // Establish clean baseline.
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        rs.clean().unwrap();

        // Write text and create a selection, then query `selection_viewport_spans`.
        term.write(b"dirty text check");
        selection::select_range(
            &term,
            selection::ScreenPoint { col: 0, row: 0 },
            selection::ScreenPoint { col: 4, row: 0 },
            selection::SelectionMode::Char,
        )
        .unwrap();

        let spans = selection::selection_viewport_spans(&term).unwrap();
        assert_eq!(
            spans,
            vec![selection::RowCellSpan {
                row: 0,
                start_col: 0,
                end_col: 5,
            }]
        );

        // `selection_viewport_spans` must NOT consume `term`'s dirty state!
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        assert_ne!(
            rs.dirty_state(),
            DirtyState::Clean,
            "selection_viewport_spans must not clear terminal dirty flags"
        );
        let mut dirty_rows = 0usize;
        rs.for_each_dirty_row(|_| dirty_rows += 1).unwrap();
        assert!(dirty_rows >= 1, "expected row 0 to remain dirty");
    }

    #[test]
    fn select_range_char_line_block_and_backward_order() {
        let term = Terminal::new(24, 4, TerminalConfig::default()).unwrap();
        for i in 0..8 {
            term.write(format!("line{i} alpha beta\r\n").as_bytes());
        }
        let (cols, total) = selection::screen_row_bounds(&term).unwrap();
        assert_eq!(cols, 24);
        assert!(total >= 8);

        // Forward char selection in scrollback row 1.
        selection::select_range(
            &term,
            selection::ScreenPoint { col: 6, row: 1 },
            selection::ScreenPoint { col: 10, row: 1 },
            selection::SelectionMode::Char,
        )
        .unwrap();
        assert_eq!(
            selection::selection_text(&term, true, true)
                .unwrap()
                .as_deref(),
            Some("alpha")
        );

        // Backward char selection across rows 2 -> 1.
        selection::select_range(
            &term,
            selection::ScreenPoint { col: 4, row: 2 },
            selection::ScreenPoint { col: 6, row: 1 },
            selection::SelectionMode::Char,
        )
        .unwrap();
        let backward = selection::selection_text(&term, true, true)
            .unwrap()
            .unwrap();
        assert!(backward.contains("alpha beta"));
        assert!(backward.contains("line2"));

        // Line selection across rows 0..=1.
        selection::select_range(
            &term,
            selection::ScreenPoint { col: 12, row: 1 },
            selection::ScreenPoint { col: 2, row: 0 },
            selection::SelectionMode::Line,
        )
        .unwrap();
        let line_sel = selection::selection_text(&term, true, true)
            .unwrap()
            .unwrap();
        assert!(line_sel.contains("line0 alpha beta"));
        assert!(line_sel.contains("line1 alpha beta"));

        // Block (rectangular) selection across rows 0..=1, cols 6..=10.
        selection::select_range(
            &term,
            selection::ScreenPoint { col: 6, row: 0 },
            selection::ScreenPoint { col: 10, row: 1 },
            selection::SelectionMode::Block,
        )
        .unwrap();
        let block_sel = selection::selection_text(&term, true, true)
            .unwrap()
            .unwrap();
        assert_eq!(block_sel, "alpha\nalpha");
    }

    #[test]
    fn word_and_line_motions_and_search_selected_match_screen_range() {
        let term = Terminal::new(32, 4, TerminalConfig::default()).unwrap();
        term.write(b"   foo.bar baz\r\n");
        term.write(b"second_word\r\n");
        term.write(b"needle one\r\n");
        term.write(b"fourth\r\n");
        term.write(b"needle two\r\n");

        assert_eq!(selection::screen_first_non_blank_col(&term, 0).unwrap(), 3);
        assert_eq!(selection::screen_line_end_col(&term, 0).unwrap(), 13);

        // `w` from col 3 ("foo") -> "." (col 6) -> "bar" (col 7) -> "baz" (col 11) -> "second_word" (row 1, col 0)
        let p0 = selection::ScreenPoint { col: 3, row: 0 };
        let p1 =
            selection::screen_word_motion(&term, p0, selection::WordMotion::NextStart).unwrap();
        assert_eq!(p1, selection::ScreenPoint { col: 6, row: 0 });
        let p2 =
            selection::screen_word_motion(&term, p1, selection::WordMotion::NextStart).unwrap();
        assert_eq!(p2, selection::ScreenPoint { col: 7, row: 0 });
        let p3 =
            selection::screen_word_motion(&term, p2, selection::WordMotion::NextStart).unwrap();
        assert_eq!(p3, selection::ScreenPoint { col: 11, row: 0 });
        let p4 =
            selection::screen_word_motion(&term, p3, selection::WordMotion::NextStart).unwrap();
        assert_eq!(p4, selection::ScreenPoint { col: 0, row: 1 });

        // `b` back from row 1 col 0 -> "baz" (col 11, row 0)
        let pb =
            selection::screen_word_motion(&term, p4, selection::WordMotion::PrevStart).unwrap();
        assert_eq!(pb, selection::ScreenPoint { col: 11, row: 0 });

        // `e` from col 3 -> end of "foo" (col 5, row 0)
        let pe = selection::screen_word_motion(&term, p0, selection::WordMotion::NextEnd).unwrap();
        assert_eq!(pe, selection::ScreenPoint { col: 5, row: 0 });

        // TerminalSearch::selected_match_range (no foreign &Terminal param)
        let mut search = selection::TerminalSearch::new(&term).unwrap();
        search
            .set_scroll_policy(selection::SearchScroll::None)
            .unwrap();
        search.set_needle("needle").unwrap();
        search.run().unwrap();
        assert_eq!(search.total_matches().unwrap(), 2);
        assert!(search.select_next().unwrap());
        let (m1_start, m1_end) = search.selected_match_range().unwrap().expect("first match");
        assert_eq!(m1_start.col, 0);
        assert_eq!(m1_end.col, 5);
        assert!(search.select_next().unwrap());
        let (m2_start, _) = search
            .selected_match_range()
            .unwrap()
            .expect("second match");
        assert!(m2_start.row < m1_start.row);
    }

    #[test]
    fn snapshot_finish_before_ready_immediately_poisons_instead_of_stalling() {
        let mut decoder = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        // 10-byte GHOSTSNP v1 envelope + 10-byte FINISH record header (tag=6, len=0, crc=0).
        let mut malformed = Vec::new();
        malformed.extend_from_slice(b"GHOSTSNP\x01\x00");
        malformed.extend_from_slice(&6u16.to_le_bytes());
        malformed.extend_from_slice(&0u32.to_le_bytes());
        malformed.extend_from_slice(&0u32.to_le_bytes());

        let err = decoder.feed(&malformed);
        assert!(
            matches!(err, Err(VtError::InvalidSnapshot(_))),
            "FINISH before READY must fail immediately"
        );
        assert!(decoder.is_poisoned());
        assert_eq!(decoder.phase_name(), "Poisoned");
        assert!(matches!(
            decoder.feed(b"more"),
            Err(VtError::InvalidSnapshot(_))
        ));
    }

    #[test]
    fn snapshot_from_raw_error_poisons_and_frees_decoder_before_terminal() {
        let src = Terminal::new(40, 10, TerminalConfig::default()).unwrap();
        src.write(b"hello snapshot\r\n");
        let snap = src.encode_snapshot().unwrap();

        let mut decoder = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        let err = decoder.feed_with_terminal_builder(&snap, |_raw, _cfg| {
            Err(VtError::Ffi(ffi::GHOSTTY_INVALID_VALUE))
        });
        assert!(matches!(err, Err(VtError::Ffi(ffi::GHOSTTY_INVALID_VALUE))));
        assert!(decoder.is_poisoned());
        assert_eq!(decoder.phase_name(), "Poisoned");
        assert!(matches!(
            decoder.step_background(Duration::from_millis(5)),
            Err(VtError::InvalidSnapshot(_))
        ));
    }

    #[test]
    fn render_state_enforces_two_phase_protocol_and_drop_safety() {
        let term = Terminal::new(40, 10, TerminalConfig::default()).unwrap();
        term.write(b"phase check");
        let mut rs = RenderState::new().unwrap();
        let mut placements = Vec::new();

        // Uninitialized reads MUST be rejected rather than violating C preconditions.
        assert_eq!(rs.phase_name(), "Uninitialized");
        assert!(matches!(
            rs.kitty_placements(&mut placements),
            Err(VtError::InvalidRenderPhase(_))
        ));
        assert!(matches!(
            rs.for_each_dirty_row(|_| {}),
            Err(VtError::InvalidRenderPhase(_))
        ));
        assert!(matches!(rs.clean(), Err(VtError::InvalidRenderPhase(_))));

        // Dropping PendingRenderUpdate without finish() safely resets to Uninitialized.
        {
            let pending = rs.start_update(&term, Overscan::default()).unwrap();
            let _ = pending.snapshot();
        }
        assert_eq!(rs.phase_name(), "Uninitialized");
        assert!(matches!(
            rs.kitty_placements(&mut placements),
            Err(VtError::InvalidRenderPhase(_))
        ));

        // Internal Updating phase still enforces runtime rejection before finish_update_inner().
        let _ = rs.begin_update_inner(&term, Overscan::default()).unwrap();
        assert_eq!(rs.phase_name(), "Updating");
        assert!(matches!(
            rs.kitty_placements(&mut placements),
            Err(VtError::InvalidRenderPhase(_))
        ));
        rs.finish_update_inner().unwrap();
        assert_eq!(rs.phase_name(), "Ready");
        rs.kitty_placements(&mut placements).unwrap();
        rs.clean().unwrap();

        // Standard typestate path transitions cleanly to Ready.
        let pending = rs.start_update(&term, Overscan::default()).unwrap();
        let _ = pending.finish().unwrap();
        assert_eq!(rs.phase_name(), "Ready");
        rs.kitty_placements(&mut placements).unwrap();
    }

    #[test]
    fn kitty_image_verified_rejects_screen_switch_and_generation_mismatch() {
        let make_png = |rgba: [u8; 4]| {
            let mut img = image::RgbaImage::new(2, 2);
            for p in img.pixels_mut() {
                *p = image::Rgba(rgba);
            }
            let mut bytes = Vec::new();
            img.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            base64_encode(&bytes)
        };

        let term = Terminal::new(80, 24, TerminalConfig::default()).unwrap();
        term.resize(80, 24, 8, 16).unwrap();
        let b64_a = make_png([0xAA, 0x11, 0x22, 0xFF]);
        term.write(format!("\x1b_Ga=T,f=100,t=d,i=42,c=2,r=1;{b64_a}\x1b\\").as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let mut placements = Vec::new();
        rs.kitty_placements(&mut placements).unwrap();
        assert_eq!(placements.len(), 1);
        let p = placements[0];

        // 1. Matching screen + generation succeeds.
        let ok = read_kitty_image_for_placement(&term, &rs, &p)
            .unwrap()
            .expect("matching screen and generation should read pixels");
        assert_eq!(ok.rgba8.len(), 2 * 2 * 4);
        assert_eq!(&ok.rgba8[0..4], &[0xAA, 0x11, 0x22, 0xFF]);

        // 2. Switching to alt screen rejects cross-lock TOCTOU read with Ok(None).
        term.write(b"\x1b[?1049h");
        assert_eq!(term.active_screen(), ActiveScreen::Alternate);
        assert!(
            read_kitty_image_for_placement(&term, &rs, &p)
                .unwrap()
                .is_none(),
            "screen switch must prevent stale placement pixel read"
        );

        // 3. Returning to primary and overwriting image_id 42 rejects stale generation.
        term.write(b"\x1b[?1049l");
        let b64_b = make_png([0x11, 0x22, 0xFF, 0xFF]);
        term.write(format!("\x1b_Ga=T,f=100,t=d,i=42,c=2,r=1;{b64_b}\x1b\\").as_bytes());
        assert!(
            read_kitty_image_for_placement(&term, &rs, &p)
                .unwrap()
                .is_none(),
            "overwritten image generation must prevent stale pixel read"
        );
    }

    #[test]
    fn search_and_gesture_strong_arc_serialize_drop_before_terminal_free() {
        use std::sync::Mutex as StdMutex;

        let events: Arc<StdMutex<Vec<&'static str>>> = Arc::new(StdMutex::new(Vec::new()));
        let term = Terminal::new(40, 8, TerminalConfig::default()).unwrap();
        term.write(b"alpha beta gamma\r\n");

        let ev_b = Arc::clone(&events);
        let ev_f = Arc::clone(&events);
        term.set_drop_hooks(
            move || ev_b.lock().unwrap().push("term_begin_free"),
            move || ev_f.lock().unwrap().push("term_finish_free"),
        );

        let mut search = TerminalSearch::new(&term).unwrap();
        let ev_s = Arc::clone(&events);
        search.set_on_drop(move || ev_s.lock().unwrap().push("search_free"));
        let mut gesture = SelectionGesture::new(&term).unwrap();

        // Dropping caller's `Terminal` MUST NOT free `TerminalInner` while search/gesture live!
        drop(term);
        assert!(events.lock().unwrap().is_empty());

        search.set_needle("beta").unwrap();
        search.run().unwrap();
        assert_eq!(search.total_matches().unwrap(), 1);
        gesture.press(0, 0, 2.0, 2.0, 1_000).unwrap();
        assert!(matches!(gesture.phase(), GesturePhase::Pressed { .. }));
        gesture.release(Some((0, 0))).unwrap();
        assert_eq!(gesture.phase(), GesturePhase::Idle);

        drop(search);
        // Gesture still keeps TerminalInner alive.
        assert_eq!(*events.lock().unwrap(), vec!["search_free"]);

        drop(gesture);
        // Now TerminalInner drops strictly AFTER search_free completed!
        assert_eq!(
            *events.lock().unwrap(),
            vec!["search_free", "term_begin_free", "term_finish_free"]
        );
    }

    #[test]
    fn search_selected_match_range_uses_owning_terminal_only() {
        let term_a = Terminal::new(30, 5, TerminalConfig::default()).unwrap();
        term_a.write(b"needle here\r\n");

        let mut search = TerminalSearch::new(&term_a).unwrap();
        search.set_needle("needle").unwrap();
        search.run().unwrap();
        assert!(search.select_next().unwrap());
        assert!(search.selected_match_range().unwrap().is_some());
    }

    #[test]
    fn scroll_region_tracker_preserves_primary_across_alt_screen_and_malformed_csi() {
        let term = Terminal::new(40, 20, TerminalConfig::default()).unwrap();
        // Set primary scroll region rows 2..=12 (0-based 1..=11).
        term.write(b"\x1b[2;12r");
        assert_eq!(term.scroll_region(), Some((1, 11)));

        // Enter alt screen, issue DECSTBM + DECSTR there, and return to primary: primary intact!
        term.write(b"\x1b[?1049h\x1b[1;5r\x1b[!p\x1b[?1049l");
        assert_eq!(term.scroll_region(), Some((1, 11)));

        // DECCARA (`CSI ... $ r`) and private bang (`CSI ? ! p`) must NOT touch scroll region.
        term.write(b"\x1b[1;5$r\x1b[?!p");
        assert_eq!(term.scroll_region(), Some((1, 11)));

        // Invalid DECSTBM (`top >= bottom`) must be ignored, preserving existing region.
        term.write(b"\x1b[10;3r\x1b[5;5r");
        assert_eq!(term.scroll_region(), Some((1, 11)));

        // BEL inside APC (`StString`) must NOT terminate the string prematurely.
        term.write(b"\x1b_custom\x07\x1b[1;4r\x1b\\");
        assert_eq!(term.scroll_region(), Some((1, 11)));

        // Explicit full-screen reset (`CSI r`) clears sub-region back to None.
        term.write(b"\x1b[r");
        assert_eq!(term.scroll_region(), None);
    }

    #[test]
    fn rex_apc_auth_fails_closed_when_disabled() {
        let term = Terminal::new(40, 10, TerminalConfig::default()).unwrap();
        assert_eq!(term.rex_apc_auth(), RexApcAuth::Disabled);

        // Default Disabled MUST reject any rex1 APC regardless of nonce!
        term.write(b"\x1b_rex1;0;{\"type\":\"child_exited\",\"exit_code\":7}\x1b\\");
        term.write(b"\x1b_rex1;12345;{\"type\":\"child_exited\",\"exit_code\":7}\x1b\\");
        assert!(term.drain_events().is_empty());

        // Enabling RequireNonce(99) accepts ONLY nonce 99.
        term.set_rex_apc_auth(RexApcAuth::RequireNonce(99));
        term.write(b"\x1b_rex1;100;{\"type\":\"child_exited\",\"exit_code\":1}\x1b\\");
        term.write(b"\x1b_rex1;99;{\"type\":\"child_exited\",\"exit_code\":42}\x1b\\");
        assert_eq!(
            term.drain_events(),
            vec![TerminalEvent::RexApc(RexControlApc::ChildExited {
                exit_code: 42
            })]
        );
    }

    #[test]
    fn render_hold_fsm_prevents_timeout_extension_and_emits_release() {
        let term = Terminal::new(40, 10, TerminalConfig::default()).unwrap();
        assert_eq!(term.render_hold(), RenderHold::Inactive);

        term.write(b"\x1b[?2026h");
        assert!(term.is_render_held());
        let RenderHold::Active { since: first_since } = term.render_hold() else {
            panic!("expected RenderHold::Active");
        };

        // Repeated `CSI ? 2026 h` must NOT reset `since`!
        std::thread::sleep(Duration::from_millis(5));
        term.write(b"\x1b[?2026h");
        assert_eq!(
            term.render_hold(),
            RenderHold::Active { since: first_since }
        );

        // Force-releasing transitions to ForceReleased and emits RenderHoldChanged(false).
        let _ = term.drain_events();
        term.clear_render_hold();
        assert_eq!(term.render_hold(), RenderHold::ForceReleased);
        assert!(!term.is_render_held());
        assert_eq!(
            term.drain_events(),
            vec![TerminalEvent::RenderHoldChanged(false)]
        );

        // Subsequent `CSI ? 2026 l` transitions ForceReleased -> Inactive without duplicate event.
        term.write(b"\x1b[?2026l");
        assert_eq!(term.render_hold(), RenderHold::Inactive);
        assert!(term.drain_events().is_empty());
    }

    #[test]
    fn modifiers_without_clears_side_bits_and_mouse_encoder_tracks_own_mode() {
        assert_eq!(
            Modifiers::SHIFT_RIGHT.without(Modifiers::SHIFT),
            Modifiers::NONE
        );
        assert_eq!(
            Modifiers::ALT_RIGHT.without(Modifiers::ALT),
            Modifiers::NONE
        );
        assert_eq!(
            Modifiers::from_bits(ffi::GHOSTTY_MODS_SHIFT_SIDE | ffi::GHOSTTY_MODS_CTRL_SIDE),
            Modifiers::NONE
        );

        let mut enc = MouseEncoder::new().unwrap();
        assert_eq!(enc.state(), MouseEncoderState::Unconfigured);
        let mut out = Vec::new();
        // Unconfigured encoder safely returns Ok(false).
        assert!(
            !enc.encode_event(
                &MouseEvent {
                    kind: MouseEventKind::Press(MouseButton::Left),
                    mods: Modifiers::NONE,
                    x: 10.0,
                    y: 10.0,
                },
                &mut out
            )
            .unwrap()
        );
        assert!(out.is_empty());

        // MouseEventInput rejects invalid Press+None and Release+WheelUp.
        assert!(
            MouseEventInput {
                action: MouseAction::Press,
                button: None,
                mods: Modifiers::NONE,
                x: 0.0,
                y: 0.0,
            }
            .into_validated()
            .is_none()
        );
        assert!(
            MouseEventInput {
                action: MouseAction::Release,
                button: Some(MouseButton::WheelUp),
                mods: Modifiers::NONE,
                x: 0.0,
                y: 0.0,
            }
            .into_validated()
            .is_none()
        );
    }

    #[test]
    fn mouse_encoder_sync_from_terminal_clears_any_button_pressed_when_disabled() {
        let term = Terminal::new(80, 24, TerminalConfig::default()).unwrap();
        let geom = MouseGeometry {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_left: 0,
            padding_right: 0,
        };
        let mut enc = MouseEncoder::new().unwrap();
        enc.set_geometry(geom);

        // Enable button-event SGR mouse tracking (`?1002h` + `?1006h`) and press left button.
        term.write(b"\x1b[?1002;1006h");
        enc.sync_from_terminal(&term);
        assert_eq!(enc.tracking_mode(), MouseTrackingMode::Button);

        let mut out = Vec::new();
        assert!(
            enc.encode_event(
                &MouseEvent {
                    kind: MouseEventKind::Press(MouseButton::Left),
                    mods: Modifiers::NONE,
                    x: 15.0,
                    y: 25.0,
                },
                &mut out,
            )
            .unwrap()
        );
        assert!(matches!(
            enc.state(),
            MouseEncoderState::Configured {
                mode: MouseTrackingMode::Button,
                any_button_pressed: true,
                ..
            }
        ));

        // Disable mouse tracking in terminal and sync -> MUST clear both Rust & C `any_button_pressed`.
        term.write(b"\x1b[?1002l");
        enc.sync_from_terminal(&term);
        assert!(matches!(
            enc.state(),
            MouseEncoderState::Configured {
                mode: MouseTrackingMode::None,
                any_button_pressed: false,
                ..
            }
        ));

        // Re-enable button-event tracking and send unpressed motion: C encoder MUST emit nothing!
        term.write(b"\x1b[?1002;1006h");
        enc.sync_from_terminal(&term);
        assert!(matches!(
            enc.state(),
            MouseEncoderState::Configured {
                mode: MouseTrackingMode::Button,
                any_button_pressed: false,
                ..
            }
        ));
        out.clear();
        let emitted_motion = enc
            .encode_event(
                &MouseEvent {
                    kind: MouseEventKind::Motion { held: None },
                    mods: Modifiers::NONE,
                    x: 45.0,
                    y: 65.0,
                },
                &mut out,
            )
            .unwrap();
        assert!(!emitted_motion && out.is_empty());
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

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let trace_path = std::env::temp_dir().join(format!(
            "omx-vt-conform-{}-{nanos}.jsonl",
            std::process::id()
        ));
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
        let _ = std::fs::remove_file(&trace_path);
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

    #[test]
    fn everystate_conform_vt_snapshot_render_lifecycle() {
        use std::sync::Mutex as StdMutex;

        // Build a real snapshot with scrollback history so `SnapshotDecoder::feed`
        // enters `BackgroundHistory` after `READY`.
        let mut img = image::RgbaImage::new(2, 2);
        for px in img.pixels_mut() {
            *px = image::Rgba([0x44, 0xCC, 0x88, 0xFF]);
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let b64 = base64_encode(&png_bytes);

        let src = Terminal::new(40, 10, TerminalConfig::default()).unwrap();
        src.resize(40, 10, 8, 16).unwrap();
        for i in 0..80 {
            src.write(format!("scrollback history line {i:03}\r\n").as_bytes());
        }
        let snap_bytes = src.encode_snapshot().unwrap();

        // Trace 1: Full READY -> RenderBeginUpdate -> RenderEndUpdate -> RenderQueryKitty ->
        //          TerminalSwitchScreenOrImage -> ReadKittyImagePixels (verified None) ->
        //          SearchDropFree -> TermBeginFree -> TermFinishFree.
        let trace: Arc<StdMutex<Vec<serde_json::Value>>> =
            Arc::new(StdMutex::new(vec![serde_json::json!({
                "state": {
                    "decPhase": "BeforeReady",
                    "rawTermDangling": false,
                    "stalledWithoutReady": false,
                    "renderPhase": "Uninitialized",
                    "capturedScreen": "Primary",
                    "capturedImgGen": 1,
                    "activeScreen": "Primary",
                    "activeImgGen": 1,
                    "termDropPhase": "Alive",
                    "searchState": "Alive",
                    "uafDoubleReady": false,
                    "renderPreconditionViolated": false,
                    "kittyToctouMismatch": false,
                    "concurrentFreeRace": false
                }
            })]));

        let mut decoder = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        let term = match decoder.feed(&snap_bytes).unwrap() {
            SnapshotFeedStatus::Ready(t) => t,
            _ => panic!("expected Ready"),
        };
        assert_eq!(decoder.phase_name(), "BackgroundHistory");
        // Restore cell pixel geometry and transmit a live Kitty PNG on Primary screen
        // while background history decoding is still pending.
        term.resize(40, 10, 8, 16).unwrap();
        term.write(format!("\x1b_Ga=T,f=100,t=d,i=1,c=2,r=1;{b64}\x1b\\").as_bytes());
        trace.lock().unwrap().push(serde_json::json!({
            "action": "FeedReadyOk",
            "state": { "decPhase": decoder.phase_name() }
        }));

        let mut rs = RenderState::new().unwrap();
        // Verify uninitialized `kitty_placements` is rejected at runtime too.
        let mut early_placements = Vec::new();
        assert!(matches!(
            rs.kitty_placements(&mut early_placements),
            Err(VtError::InvalidRenderPhase(_))
        ));

        let pending = rs.start_update(&term, Overscan::default()).unwrap();
        trace.lock().unwrap().push(serde_json::json!({
            "action": "RenderBeginUpdate",
            "state": {
                "renderPhase": "Updating",
                "capturedScreen": term.active_screen().as_tla_name(),
                "capturedImgGen": 1
            }
        }));
        pending.finish().unwrap();
        trace.lock().unwrap().push(serde_json::json!({
            "action": "RenderEndUpdate",
            "state": {
                "renderPhase": rs.phase_name(),
                "capturedScreen": rs.captured_screen().unwrap().as_tla_name()
            }
        }));

        let mut placements = Vec::new();
        rs.kitty_placements(&mut placements).unwrap();
        assert_eq!(placements.len(), 1);
        let p = placements[0];
        trace.lock().unwrap().push(serde_json::json!({
            "action": "RenderQueryKitty",
            "state": {
                "renderPhase": rs.phase_name(),
                "renderPreconditionViolated": false
            }
        }));

        // Switch screen to Alternate between RenderState capture and Kitty pixel read.
        term.write(b"\x1b[?1049h");
        assert_eq!(term.active_screen(), ActiveScreen::Alternate);
        trace.lock().unwrap().push(serde_json::json!({
            "action": "TerminalSwitchScreenOrImage",
            "state": {
                "activeScreen": term.active_screen().as_tla_name(),
                "activeImgGen": 2
            }
        }));

        // Verified Kitty read checks (screen, generation) and cleanly returns Ok(None).
        let read_res = read_kitty_image_for_placement(&term, &rs, &p).unwrap();
        assert!(read_res.is_none());
        trace.lock().unwrap().push(serde_json::json!({
            "action": "ReadKittyImagePixels",
            "state": {
                "kittyToctouMismatch": false
            }
        }));

        // Complete background decode so `decoder` releases its terminal Arc before drop test.
        loop {
            if matches!(
                decoder.step_background(Duration::from_secs(2)).unwrap(),
                BackgroundStep::Finished { .. }
            ) {
                break;
            }
        }
        assert!(decoder.is_finished());

        // Wire drop observers to record exact real drop ordering of Search vs TerminalInner.
        let mut search = TerminalSearch::new(&term).unwrap();
        let t_s = Arc::clone(&trace);
        search.set_on_drop(move || {
            t_s.lock().unwrap().push(serde_json::json!({
                "action": "SearchDropFree",
                "state": {
                    "searchState": "Freed",
                    "termDropPhase": "Alive",
                    "concurrentFreeRace": false
                }
            }));
        });
        let t_b = Arc::clone(&trace);
        let t_f = Arc::clone(&trace);
        term.set_drop_hooks(
            move || {
                t_b.lock().unwrap().push(serde_json::json!({
                    "action": "TermBeginFree",
                    "state": {
                        "termDropPhase": "FreeingC",
                        "searchState": "Freed"
                    }
                }));
            },
            move || {
                t_f.lock().unwrap().push(serde_json::json!({
                    "action": "TermFinishFree",
                    "state": {
                        "termDropPhase": "Freed"
                    }
                }));
            },
        );

        // Drop Terminal BEFORE Search — strong Arc keeps TerminalInner alive until Search drops!
        drop(term);
        drop(search);

        let trace1 = trace.lock().unwrap().clone();
        run_everystate_conform("formal/app/VtSnapshotRenderLifecycle.tla", &trace1);

        // Trace 2: FeedFinishBeforeReady -> immediate Poisoned (no stall).
        let mut dec2 = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        let mut malformed = Vec::new();
        malformed.extend_from_slice(b"GHOSTSNP\x01\x00");
        malformed.extend_from_slice(&6u16.to_le_bytes());
        malformed.extend_from_slice(&0u32.to_le_bytes());
        malformed.extend_from_slice(&0u32.to_le_bytes());
        assert!(dec2.feed(&malformed).is_err());
        let trace2 = vec![
            serde_json::json!({
                "state": { "decPhase": "BeforeReady", "stalledWithoutReady": false }
            }),
            serde_json::json!({
                "action": "FeedFinishBeforeReady",
                "state": {
                    "decPhase": dec2.phase_name(),
                    "stalledWithoutReady": false
                }
            }),
        ];
        run_everystate_conform("formal/app/VtSnapshotRenderLifecycle.tla", &trace2);

        // Trace 3: FeedReadyFromRawFail -> immediate Poisoned (no dangling raw_term / UAF).
        let mut dec3 = SnapshotDecoder::new(TerminalConfig::default()).unwrap();
        assert!(
            dec3.feed_with_terminal_builder(&snap_bytes, |_, _| {
                Err(VtError::Ffi(ffi::GHOSTTY_INVALID_VALUE))
            })
            .is_err()
        );
        let trace3 = vec![
            serde_json::json!({
                "state": { "decPhase": "BeforeReady", "rawTermDangling": false, "uafDoubleReady": false }
            }),
            serde_json::json!({
                "action": "FeedReadyFromRawFail",
                "state": {
                    "decPhase": dec3.phase_name(),
                    "rawTermDangling": false,
                    "uafDoubleReady": false
                }
            }),
        ];
        run_everystate_conform("formal/app/VtSnapshotRenderLifecycle.tla", &trace3);

        // Negative conformance checks: verify TLA+ rejects the old buggy transitions!
        let bad_stall = vec![
            serde_json::json!({ "state": { "decPhase": "BeforeReady", "stalledWithoutReady": false } }),
            serde_json::json!({
                "action": "FeedFinishBeforeReady",
                "state": { "decPhase": "BeforeReady", "stalledWithoutReady": true }
            }),
        ];
        assert_everystate_conform_rejected("formal/app/VtSnapshotRenderLifecycle.tla", &bad_stall);

        let bad_render_query = vec![
            serde_json::json!({ "state": { "decPhase": "BeforeReady", "renderPhase": "Uninitialized" } }),
            serde_json::json!({ "action": "FeedReadyOk", "state": { "decPhase": "BackgroundHistory" } }),
            serde_json::json!({ "action": "RenderBeginUpdate", "state": { "renderPhase": "Updating" } }),
            serde_json::json!({ "action": "RenderQueryKitty", "state": { "renderPhase": "Updating" } }),
        ];
        assert_everystate_conform_rejected(
            "formal/app/VtSnapshotRenderLifecycle.tla",
            &bad_render_query,
        );

        let bad_drop_race = vec![
            serde_json::json!({ "state": { "termDropPhase": "Alive", "searchState": "Alive" } }),
            serde_json::json!({ "action": "TermBeginFree", "state": { "termDropPhase": "FreeingC", "searchState": "Alive" } }),
        ];
        assert_everystate_conform_rejected(
            "formal/app/VtSnapshotRenderLifecycle.tla",
            &bad_drop_race,
        );
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// Bug class #1: arbitrary UTF-8 strings in `Rgb::parse` and `RexControlApc::Theme`
            /// never panic when parsed or fed through `Terminal::write`.
            #[test]
            fn rex_apc_theme_arbitrary_utf8_never_panics(
                fg in ".*",
                bg in ".*",
                cur in ".*",
                pal_entry in ".*",
                scheme in ".*",
            ) {
                let _ = Rgb::parse(&fg);
                let apc = RexControlApc::Theme {
                    foreground: Some(fg.clone()),
                    background: Some(bg.clone()),
                    cursor: Some(cur.clone()),
                    palette: vec![pal_entry.clone()],
                    scheme: Some(scheme.clone()),
                };
                let _ = apc.to_terminal_theme();

                let term = Terminal::new(
                    24,
                    6,
                    TerminalConfig::default().with_rex_apc_auth(RexApcAuth::RequireNonce(77)),
                )
                .unwrap();
                let payload = serde_json::json!({
                    "type": "theme",
                    "foreground": fg,
                    "background": bg,
                    "cursor": cur,
                    "palette": [pal_entry],
                    "scheme": scheme,
                });
                let wire = format!("\x1b_rex1;77;{payload}\x1b\\");
                term.write(wire.as_bytes());
                for ev in term.drain_events() {
                    if let TerminalEvent::RexApc(parsed) = ev {
                        let _ = term.apply_rex_apc(&parsed);
                    }
                }
            }

            /// Bug class #4: arbitrary selection coordinates (including backward & OOB) across all
            /// `SelectionMode`s produce valid clamped viewport spans and never consume dirty rows.
            #[test]
            fn selection_clamping_and_dirty_row_preservation(
                cols in 4u16..=40,
                rows in 2u16..=12,
                a_col in 0u16..=80,
                a_row in 0u32..=30,
                c_col in 0u16..=80,
                c_row in 0u32..=30,
                mode_idx in 0u8..3,
            ) {
                let term = Terminal::new(cols, rows, TerminalConfig::default()).unwrap();
                let mut rs = RenderState::new().unwrap();
                rs.start_update(&term, Overscan::default())
                    .unwrap()
                    .finish()
                    .unwrap();
                rs.clean().unwrap();

                term.write(b"row0 content\r\nrow1 content\r\nrow2 content");

                let mode = match mode_idx {
                    0 => SelectionMode::Char,
                    1 => SelectionMode::Line,
                    _ => SelectionMode::Block,
                };
                selection::select_range(
                    &term,
                    ScreenPoint { col: a_col, row: a_row },
                    ScreenPoint { col: c_col, row: c_row },
                    mode,
                )
                .unwrap();

                let spans = selection::selection_viewport_spans(&term).unwrap();
                for span in &spans {
                    prop_assert!(span.row < u32::from(rows), "span row OOB: {span:?}");
                    prop_assert!(
                        span.start_col < span.end_col && span.end_col <= cols,
                        "span cols invalid: {span:?} cols={cols}"
                    );
                }

                // `selection_viewport_spans` must NEVER clear terminal dirty flags!
                rs.start_update(&term, Overscan::default())
                    .unwrap()
                    .finish()
                    .unwrap();
                prop_assert_ne!(rs.dirty_state(), DirtyState::Clean);
            }

            /// Bug class #12: Kitty `f=100` decodes arbitrary valid PNG dimensions cleanly with
            /// exact `w * h * 4` RGBA8 length and rejects arbitrary garbage payloads without panic.
            #[test]
            fn kitty_f100_valid_and_malformed_payloads(
                w in 1u32..=8,
                h in 1u32..=8,
                r in any::<u8>(),
                g in any::<u8>(),
                b in any::<u8>(),
                garbage in prop::collection::vec(any::<u8>(), 0..96),
            ) {
                let term = Terminal::new(40, 12, TerminalConfig::default()).unwrap();
                term.resize(40, 12, 8, 16).unwrap();

                // Arbitrary garbage payload must never panic.
                let bad_b64 = base64_encode(&garbage);
                term.write(format!("\x1b_Ga=T,f=100,t=d,i=99,c=1,r=1;{bad_b64}\x1b\\").as_bytes());

                // Valid PNG must decode with exact `w * h * 4` RGBA8 buffer.
                let mut img = image::RgbaImage::new(w, h);
                for px in img.pixels_mut() {
                    *px = image::Rgba([r, g, b, 255]);
                }
                let mut png = Vec::new();
                img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
                    .unwrap();
                let b64 = base64_encode(&png);
                term.write(format!("\x1b_Ga=T,f=100,t=d,i=1,c=2,r=1;{b64}\x1b\\").as_bytes());

                let mut rs = RenderState::new().unwrap();
                rs.start_update(&term, Overscan::default())
                    .unwrap()
                    .finish()
                    .unwrap();
                let mut placements = Vec::new();
                rs.kitty_placements(&mut placements).unwrap();
                let p = placements
                    .iter()
                    .find(|p| p.image_id == 1)
                    .copied()
                    .expect("image 1 placement");
                let pixels = read_kitty_image_for_placement(&term, &rs, &p)
                    .unwrap()
                    .expect("image 1 pixels");
                prop_assert_eq!(pixels.width, w);
                prop_assert_eq!(pixels.height, h);
                prop_assert_eq!(pixels.rgba8.len(), (w as usize) * (h as usize) * 4);
                prop_assert_eq!(&pixels.rgba8[0..4], &[r, g, b, 255]);
            }

            /// Bug class #12: `MouseEncoder` transitions across all tracking modes, formats,
            /// event kinds, and Shift-bypass never panic and always obey bypass/None contracts.
            #[test]
            fn mouse_encoder_transitions_and_shift_bypass(
                steps in prop::collection::vec(
                    (
                        0u8..5, // mode
                        0u8..5, // format
                        0u8..4, // event kind
                        0u8..4, // button/wheel choice
                        any::<bool>(), // shift
                        any::<bool>(), // ctrl
                        0u16..400, // x
                        0u16..200, // y
                    ),
                    1..24
                )
            ) {
                let mut enc = MouseEncoder::new().unwrap();
                enc.set_geometry(MouseGeometry {
                    screen_width: 400,
                    screen_height: 200,
                    cell_width: 10,
                    cell_height: 20,
                    padding_top: 0,
                    padding_bottom: 0,
                    padding_right: 0,
                    padding_left: 0,
                });

                let mut out = Vec::new();
                for (mode_i, fmt_i, kind_i, btn_i, shift, ctrl, x, y) in steps {
                    let mode = match mode_i {
                        0 => MouseTrackingMode::None,
                        1 => MouseTrackingMode::X10,
                        2 => MouseTrackingMode::Normal,
                        3 => MouseTrackingMode::Button,
                        _ => MouseTrackingMode::Any,
                    };
                    let fmt = match fmt_i {
                        0 => MouseFormat::X10,
                        1 => MouseFormat::Utf8,
                        2 => MouseFormat::Sgr,
                        3 => MouseFormat::Urxvt,
                        _ => MouseFormat::SgrPixels,
                    };
                    enc.set_tracking_mode(mode);
                    enc.set_format(fmt);

                    let btn = match btn_i {
                        0 => MouseButton::Left,
                        1 => MouseButton::Middle,
                        2 => MouseButton::Right,
                        _ => MouseButton::Left,
                    };
                    let kind = match kind_i {
                        0 => MouseEventKind::Press(btn),
                        1 => MouseEventKind::Release(btn),
                        2 => MouseEventKind::Wheel(match btn_i {
                            0 => WheelDir::Up,
                            1 => WheelDir::Down,
                            2 => WheelDir::Left,
                            _ => WheelDir::Right,
                        }),
                        _ => MouseEventKind::Motion {
                            held: (btn_i > 0).then_some(btn),
                        },
                    };
                    let mut mods = Modifiers::NONE;
                    if shift {
                        mods |= Modifiers::SHIFT_RIGHT;
                    }
                    if ctrl {
                        mods |= Modifiers::CTRL;
                    }

                    out.clear();
                    let encoded = enc
                        .encode_event(
                            &MouseEvent {
                                kind,
                                mods,
                                x: f32::from(x),
                                y: f32::from(y),
                            },
                            &mut out,
                        )
                        .unwrap();

                    if matches!(mode, MouseTrackingMode::None) || shift {
                        prop_assert!(!encoded);
                        prop_assert!(out.is_empty());
                    }
                    if shift
                        && let MouseEncoderState::Configured { any_button_pressed, .. } = enc.state()
                    {
                        prop_assert!(!any_button_pressed);
                    }
                }
            }

            /// ScrollRegionTracker never panics on arbitrary byte chunks and preserves region invariants.
            #[test]
            fn scroll_region_tracker_arbitrary_bytes_invariants(
                rows in 1u16..=60,
                chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..32), 1..16),
            ) {
                let mut tracker = ScrollRegionTracker::default();
                for chunk in chunks {
                    tracker.feed(&chunk, rows);
                    if let Some((top, bottom)) = tracker.region_tuple() {
                        prop_assert!(top < bottom);
                        prop_assert!(bottom < rows);
                        prop_assert!(!(top == 0 && bottom + 1 >= rows));
                    }
                }
            }
        }
    }
}
