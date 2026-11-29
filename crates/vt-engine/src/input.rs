//! Safe wrappers for `libghostty-vt` key, mouse, paste, focus, and color-scheme encoders.
//!
//! Uses W3C physical scancodes (`PhysicalKey`), logical UTF-8 text, unshifted Unicode
//! codepoints, consumed modifiers (critical for AltGr on German/international layouts),
//! and Kitty Keyboard Protocol flags.

use std::ffi::{c_char, c_void};
use std::ptr;

use crate::{ColorScheme, Terminal, VtError, ffi};

// ---------------------------------------------------------------------------
// Modifiers & Kitty keyboard flags
// ---------------------------------------------------------------------------

/// Keyboard modifier bitmask matching `GhosttyMods` (`key/event.h`).
///
/// Inner bits are encapsulated so side-indicator bits (`*_SIDE`) can never be orphaned
/// without their corresponding primary modifier bit.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Hash)]
pub struct Modifiers(u16);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(ffi::GHOSTTY_MODS_SHIFT);
    pub const CTRL: Self = Self(ffi::GHOSTTY_MODS_CTRL);
    pub const ALT: Self = Self(ffi::GHOSTTY_MODS_ALT);
    pub const SUPER: Self = Self(ffi::GHOSTTY_MODS_SUPER);
    pub const CAPS_LOCK: Self = Self(ffi::GHOSTTY_MODS_CAPS_LOCK);
    pub const NUM_LOCK: Self = Self(ffi::GHOSTTY_MODS_NUM_LOCK);
    pub const SHIFT_RIGHT: Self = Self(ffi::GHOSTTY_MODS_SHIFT | ffi::GHOSTTY_MODS_SHIFT_SIDE);
    pub const CTRL_RIGHT: Self = Self(ffi::GHOSTTY_MODS_CTRL | ffi::GHOSTTY_MODS_CTRL_SIDE);
    pub const ALT_RIGHT: Self = Self(ffi::GHOSTTY_MODS_ALT | ffi::GHOSTTY_MODS_ALT_SIDE);
    pub const SUPER_RIGHT: Self = Self(ffi::GHOSTTY_MODS_SUPER | ffi::GHOSTTY_MODS_SUPER_SIDE);

    const ALL_VALID_MASK: u16 = ffi::GHOSTTY_MODS_SHIFT
        | ffi::GHOSTTY_MODS_CTRL
        | ffi::GHOSTTY_MODS_ALT
        | ffi::GHOSTTY_MODS_SUPER
        | ffi::GHOSTTY_MODS_CAPS_LOCK
        | ffi::GHOSTTY_MODS_NUM_LOCK
        | ffi::GHOSTTY_MODS_SHIFT_SIDE
        | ffi::GHOSTTY_MODS_CTRL_SIDE
        | ffi::GHOSTTY_MODS_ALT_SIDE
        | ffi::GHOSTTY_MODS_SUPER_SIDE;

    /// Constructs sanitized [`Modifiers`], stripping unknown bits and any orphaned side bit
    /// whose primary modifier bit is unset.
    #[inline]
    pub const fn from_bits(raw: u16) -> Self {
        let mut bits = raw & Self::ALL_VALID_MASK;
        if (bits & ffi::GHOSTTY_MODS_SHIFT) == 0 {
            bits &= !ffi::GHOSTTY_MODS_SHIFT_SIDE;
        }
        if (bits & ffi::GHOSTTY_MODS_CTRL) == 0 {
            bits &= !ffi::GHOSTTY_MODS_CTRL_SIDE;
        }
        if (bits & ffi::GHOSTTY_MODS_ALT) == 0 {
            bits &= !ffi::GHOSTTY_MODS_ALT_SIDE;
        }
        if (bits & ffi::GHOSTTY_MODS_SUPER) == 0 {
            bits &= !ffi::GHOSTTY_MODS_SUPER_SIDE;
        }
        Self(bits)
    }

    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn with(self, other: Self) -> Self {
        Self::from_bits(self.0 | other.0)
    }

    /// Clears all modifier bits present in `other`, also clearing any associated `*_SIDE` bit
    /// when its base modifier bit is removed (e.g. `SHIFT_RIGHT.without(SHIFT) == NONE`).
    #[inline]
    pub const fn without(self, other: Self) -> Self {
        let mut mask = other.0;
        if (mask & ffi::GHOSTTY_MODS_SHIFT) != 0 {
            mask |= ffi::GHOSTTY_MODS_SHIFT_SIDE;
        }
        if (mask & ffi::GHOSTTY_MODS_CTRL) != 0 {
            mask |= ffi::GHOSTTY_MODS_CTRL_SIDE;
        }
        if (mask & ffi::GHOSTTY_MODS_ALT) != 0 {
            mask |= ffi::GHOSTTY_MODS_ALT_SIDE;
        }
        if (mask & ffi::GHOSTTY_MODS_SUPER) != 0 {
            mask |= ffi::GHOSTTY_MODS_SUPER_SIDE;
        }
        Self::from_bits(self.0 & !mask)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self::from_bits(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Modifiers {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        *self = Self::from_bits(self.0 | rhs.0);
    }
}

/// Kitty keyboard protocol flags (`key/encoder.h`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Hash)]
pub struct KittyKeyboardFlags(pub u8);

impl KittyKeyboardFlags {
    pub const DISABLED: Self = Self(ffi::GHOSTTY_KITTY_KEY_DISABLED);
    pub const DISAMBIGUATE: Self = Self(ffi::GHOSTTY_KITTY_KEY_DISAMBIGUATE);
    pub const REPORT_EVENTS: Self = Self(ffi::GHOSTTY_KITTY_KEY_REPORT_EVENTS);
    pub const REPORT_ALTERNATES: Self = Self(ffi::GHOSTTY_KITTY_KEY_REPORT_ALTERNATES);
    pub const REPORT_ALL: Self = Self(ffi::GHOSTTY_KITTY_KEY_REPORT_ALL);
    pub const REPORT_ASSOCIATED: Self = Self(ffi::GHOSTTY_KITTY_KEY_REPORT_ASSOCIATED);
    pub const ALL: Self = Self(
        ffi::GHOSTTY_KITTY_KEY_DISAMBIGUATE
            | ffi::GHOSTTY_KITTY_KEY_REPORT_EVENTS
            | ffi::GHOSTTY_KITTY_KEY_REPORT_ALTERNATES
            | ffi::GHOSTTY_KITTY_KEY_REPORT_ALL
            | ffi::GHOSTTY_KITTY_KEY_REPORT_ASSOCIATED,
    );

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl std::ops::BitOr for KittyKeyboardFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Key event action matching `GhosttyKeyAction`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(i32)]
pub enum KeyAction {
    Release = ffi::GHOSTTY_KEY_ACTION_RELEASE,
    Press = ffi::GHOSTTY_KEY_ACTION_PRESS,
    Repeat = ffi::GHOSTTY_KEY_ACTION_REPEAT,
}

/// Option-as-Alt behavior (`GhosttyOptionAsAlt`).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(i32)]
pub enum OptionAsAlt {
    False = ffi::GHOSTTY_OPTION_AS_ALT_FALSE,
    True = ffi::GHOSTTY_OPTION_AS_ALT_TRUE,
    Left = ffi::GHOSTTY_OPTION_AS_ALT_LEFT,
    Right = ffi::GHOSTTY_OPTION_AS_ALT_RIGHT,
}

/// Layout-independent physical key codes matching `GhosttyKey` (`key/event.h`) 1:1.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum PhysicalKey {
    Unidentified = 0,

    // Writing System Keys (W3C § 3.1.1)
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    IntlBackslash,
    IntlRo,
    IntlYen,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,

    // Functional Keys (W3C § 3.1.2)
    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Enter,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Space,
    Tab,
    Convert,
    KanaMode,
    NonConvert,

    // Control Pad Section (W3C § 3.2)
    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,

    // Arrow Pad Section (W3C § 3.3)
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,

    // Numpad Section (W3C § 3.4)
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadBackspace,
    NumpadClear,
    NumpadClearEntry,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMemoryAdd,
    NumpadMemoryClear,
    NumpadMemoryRecall,
    NumpadMemoryStore,
    NumpadMemorySubtract,
    NumpadMultiply,
    NumpadParenLeft,
    NumpadParenRight,
    NumpadSubtract,
    NumpadSeparator,
    NumpadUp,
    NumpadDown,
    NumpadRight,
    NumpadLeft,
    NumpadBegin,
    NumpadHome,
    NumpadEnd,
    NumpadInsert,
    NumpadDelete,
    NumpadPageUp,
    NumpadPageDown,

    // Function Section (W3C § 3.5)
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    Fn,
    FnLock,
    PrintScreen,
    ScrollLock,
    Pause,

    // Media Keys (W3C § 3.6)
    BrowserBack,
    BrowserFavorites,
    BrowserForward,
    BrowserHome,
    BrowserRefresh,
    BrowserSearch,
    BrowserStop,
    Eject,
    LaunchApp1,
    LaunchApp2,
    LaunchMail,
    MediaPlayPause,
    MediaSelect,
    MediaStop,
    MediaTrackNext,
    MediaTrackPrevious,
    Power,
    Sleep,
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    WakeUp,

    // Legacy, Non-standard, and Special Keys (W3C § 3.7)
    Copy,
    Cut,
    Paste,
}

/// Platform-normalized key event input for [`KeyEncoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEventInput<'a> {
    pub action: KeyAction,
    pub key: PhysicalKey,
    pub mods: Modifiers,
    /// Modifiers consumed by the keyboard layout to produce `utf8` (e.g. `Modifiers::ALT` for
    /// AltGr `@` on German QWERTZ, or `Modifiers::SHIFT` for uppercase/symbols).
    pub consumed_mods: Modifiers,
    /// Unmodified UTF-8 text from the layout (omit C0 controls `0x00..=0x1F` / `0x7F`).
    pub utf8: Option<&'a str>,
    /// Unicode scalar value produced by this physical key without Shift/Ctrl modifiers.
    pub unshifted_codepoint: Option<char>,
    pub composing: bool,
}

/// RAII guard ensuring `GhosttyKeyEvent`'s borrowed UTF-8 slice pointer is always cleared
/// before returning or unwinding from [`KeyEncoder::encode`].
struct KeyEventUtf8ClearGuard(ffi::GhosttyKeyEvent);

impl Drop for KeyEventUtf8ClearGuard {
    fn drop(&mut self) {
        // SAFETY: Clears borrowed `utf8` pointer so `KeyEncoder::event` never retains a
        // dangling reference even if `out.extend_from_slice` / `out.resize` panics.
        unsafe {
            let _ = ffi::ghostty_key_event_set_utf8(
                self.0,
                ffi::GhosttyString {
                    ptr: ptr::null(),
                    len: 0,
                },
            );
        }
    }
}

/// Safe RAII wrapper around `GhosttyKeyEncoder` + reusable `GhosttyKeyEvent`.
pub struct KeyEncoder {
    encoder: ffi::GhosttyKeyEncoder,
    event: ffi::GhosttyKeyEvent,
}

// SAFETY: `KeyEncoder` owns both opaque C handles exclusively; no shared interior state.
unsafe impl Send for KeyEncoder {}

impl KeyEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder: ffi::GhosttyKeyEncoder = ptr::null_mut();
        // SAFETY: Passing NULL allocator uses libghostty's default allocator.
        let rc = unsafe { ffi::ghostty_key_encoder_new(ptr::null(), &raw mut encoder) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }

        let mut event: ffi::GhosttyKeyEvent = ptr::null_mut();
        // SAFETY: Passing NULL allocator uses libghostty's default allocator.
        let rc = unsafe { ffi::ghostty_key_event_new(ptr::null(), &raw mut event) };
        if rc != ffi::GHOSTTY_SUCCESS {
            // SAFETY: `encoder` was allocated above and has not been freed.
            unsafe { ffi::ghostty_key_encoder_free(encoder) };
            return Err(VtError::Ffi(rc));
        }

        Ok(Self { encoder, event })
    }

    /// Synchronizes cursor-key, keypad, alt-esc, modifyOtherKeys, and Kitty flags from `terminal`.
    pub fn sync_from_terminal(&mut self, terminal: &Terminal) {
        let guard = terminal.inner.lock();
        // SAFETY: Both handles are valid and `terminal` is locked for the duration of this call.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set_from_terminal(self.encoder, guard.raw);
        }
    }

    pub fn set_kitty_flags(&mut self, flags: KittyKeyboardFlags) {
        let raw = flags.0;
        // SAFETY: `raw` is a `GhosttyKittyKeyFlags` (`u8`) matching `OPT_KITTY_FLAGS`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS,
                (&raw const raw).cast::<c_void>(),
            );
        }
    }

    pub fn set_cursor_key_application(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_CURSOR_KEY_APPLICATION`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_CURSOR_KEY_APPLICATION,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn set_keypad_key_application(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_KEYPAD_KEY_APPLICATION`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_KEYPAD_KEY_APPLICATION,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn set_alt_esc_prefix(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_ALT_ESC_PREFIX`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_ALT_ESC_PREFIX,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn set_modify_other_keys(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_MODIFY_OTHER_KEYS_STATE_2`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_MODIFY_OTHER_KEYS_STATE_2,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn set_backarrow_key_mode(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_BACKARROW_KEY_MODE`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_BACKARROW_KEY_MODE,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn set_option_as_alt(&mut self, mode: OptionAsAlt) {
        let raw = mode as ffi::GhosttyOptionAsAlt;
        // SAFETY: `raw` is a `GhosttyOptionAsAlt` matching `OPT_MACOS_OPTION_AS_ALT`.
        unsafe {
            let _ = ffi::ghostty_key_encoder_set(
                self.encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&raw const raw).cast::<c_void>(),
            );
        }
    }

    /// Encodes `input` into VT escape bytes, appending them to `out`.
    pub fn encode(&mut self, input: &KeyEventInput<'_>, out: &mut Vec<u8>) -> Result<(), VtError> {
        let filtered_utf8 = input
            .utf8
            .filter(|s| !s.is_empty() && !s.bytes().all(|b| b < 0x20 || b == 0x7F));
        let utf8_str = match filtered_utf8 {
            Some(s) => ffi::GhosttyString {
                ptr: s.as_ptr(),
                len: s.len(),
            },
            None => ffi::GhosttyString {
                ptr: ptr::null(),
                len: 0,
            },
        };
        let sanitized_consumed = Modifiers::from_bits(input.consumed_mods.0 & input.mods.0);
        let composing = input.composing && input.action != KeyAction::Release;

        // RAII guard ensures `utf8` is ALWAYS cleared before return or panic unwind.
        let _utf8_guard = KeyEventUtf8ClearGuard(self.event);

        // SAFETY: `self.event` and `self.encoder` are valid handles; `utf8` slice lives across
        // `encode` and `_utf8_guard` clears it before returning or unwinding.
        unsafe {
            for rc in [
                ffi::ghostty_key_event_set_action(
                    self.event,
                    input.action as ffi::GhosttyKeyAction,
                ),
                ffi::ghostty_key_event_set_key(self.event, input.key as ffi::GhosttyKey),
                ffi::ghostty_key_event_set_mods(self.event, input.mods.0),
                ffi::ghostty_key_event_set_consumed_mods(self.event, sanitized_consumed.0),
                ffi::ghostty_key_event_set_composing(self.event, composing),
                ffi::ghostty_key_event_set_unshifted_codepoint(
                    self.event,
                    input.unshifted_codepoint.map_or(0, |c| c as u32),
                ),
                ffi::ghostty_key_event_set_utf8(self.event, utf8_str),
            ] {
                if rc != ffi::GHOSTTY_SUCCESS {
                    return Err(VtError::Ffi(rc));
                }
            }

            let mut stack_buf = [0u8; 128];
            let mut written: usize = 0;
            let rc = ffi::ghostty_key_encoder_encode(
                self.encoder,
                self.event,
                stack_buf.as_mut_ptr(),
                stack_buf.len(),
                &raw mut written,
            );
            match rc {
                ffi::GHOSTTY_SUCCESS => {
                    out.extend_from_slice(&stack_buf[..written]);
                    Ok(())
                }
                ffi::GHOSTTY_OUT_OF_SPACE => {
                    let start = out.len();
                    out.resize(start + written, 0);
                    let mut actual: usize = 0;
                    let rc2 = ffi::ghostty_key_encoder_encode(
                        self.encoder,
                        self.event,
                        out[start..].as_mut_ptr(),
                        written,
                        &raw mut actual,
                    );
                    if rc2 != ffi::GHOSTTY_SUCCESS {
                        out.truncate(start);
                        Err(VtError::Ffi(rc2))
                    } else {
                        out.truncate(start + actual);
                        Ok(())
                    }
                }
                other => Err(VtError::Ffi(other)),
            }
        }
    }
}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        // SAFETY: Both handles were created by `*_new` and are freed exactly once.
        unsafe {
            ffi::ghostty_key_event_free(self.event);
            ffi::ghostty_key_encoder_free(self.encoder);
        }
    }
}

// ---------------------------------------------------------------------------
// Mouse encoder
// ---------------------------------------------------------------------------

/// Terminal mouse tracking mode (`GhosttyMouseTrackingMode`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum MouseTrackingMode {
    #[default]
    None = ffi::GHOSTTY_MOUSE_TRACKING_NONE,
    X10 = ffi::GHOSTTY_MOUSE_TRACKING_X10,
    Normal = ffi::GHOSTTY_MOUSE_TRACKING_NORMAL,
    Button = ffi::GHOSTTY_MOUSE_TRACKING_BUTTON,
    Any = ffi::GHOSTTY_MOUSE_TRACKING_ANY,
}

/// Terminal mouse wire format (`GhosttyMouseFormat`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum MouseFormat {
    #[default]
    X10 = ffi::GHOSTTY_MOUSE_FORMAT_X10,
    Utf8 = ffi::GHOSTTY_MOUSE_FORMAT_UTF8,
    Sgr = ffi::GHOSTTY_MOUSE_FORMAT_SGR,
    Urxvt = ffi::GHOSTTY_MOUSE_FORMAT_URXVT,
    SgrPixels = ffi::GHOSTTY_MOUSE_FORMAT_SGR_PIXELS,
}

/// Mouse action (`GhosttyMouseAction`).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(i32)]
pub enum MouseAction {
    Press = ffi::GHOSTTY_MOUSE_ACTION_PRESS,
    Release = ffi::GHOSTTY_MOUSE_ACTION_RELEASE,
    Motion = ffi::GHOSTTY_MOUSE_ACTION_MOTION,
}

/// Mouse button (`GhosttyMouseButton`). Wheel events use `WheelUp` (`Four`), `WheelDown`
/// (`Five`), `WheelLeft` (`Six`), and `WheelRight` (`Seven`) with [`MouseAction::Press`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(i32)]
pub enum MouseButton {
    Unknown = ffi::GHOSTTY_MOUSE_BUTTON_UNKNOWN,
    Left = ffi::GHOSTTY_MOUSE_BUTTON_LEFT,
    Right = ffi::GHOSTTY_MOUSE_BUTTON_RIGHT,
    Middle = ffi::GHOSTTY_MOUSE_BUTTON_MIDDLE,
    WheelUp = ffi::GHOSTTY_MOUSE_BUTTON_FOUR,
    WheelDown = ffi::GHOSTTY_MOUSE_BUTTON_FIVE,
    WheelLeft = ffi::GHOSTTY_MOUSE_BUTTON_SIX,
    WheelRight = ffi::GHOSTTY_MOUSE_BUTTON_SEVEN,
    Eight = ffi::GHOSTTY_MOUSE_BUTTON_EIGHT,
    Nine = ffi::GHOSTTY_MOUSE_BUTTON_NINE,
    Ten = ffi::GHOSTTY_MOUSE_BUTTON_TEN,
    Eleven = ffi::GHOSTTY_MOUSE_BUTTON_ELEVEN,
}

impl MouseButton {
    /// Returns `true` for scroll-wheel pseudo-buttons (`WheelUp`/`Down`/`Left`/`Right`).
    #[inline]
    pub const fn is_wheel(self) -> bool {
        matches!(
            self,
            Self::WheelUp | Self::WheelDown | Self::WheelLeft | Self::WheelRight
        )
    }
}

/// Scroll-wheel direction for [`MouseEventKind::Wheel`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum WheelDir {
    Up,
    Down,
    Left,
    Right,
}

impl WheelDir {
    #[inline]
    pub const fn to_button(self) -> MouseButton {
        match self {
            Self::Up => MouseButton::WheelUp,
            Self::Down => MouseButton::WheelDown,
            Self::Left => MouseButton::WheelLeft,
            Self::Right => MouseButton::WheelRight,
        }
    }
}

/// Validated mouse event kind making illegal `(action, button)` combinations such as
/// `Press + None` or `Release + WheelUp` unrepresentable at compile time.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MouseEventKind {
    Press(MouseButton),
    Release(MouseButton),
    Wheel(WheelDir),
    Motion { held: Option<MouseButton> },
}

impl MouseEventKind {
    /// Maps this validated kind into C `(MouseAction, Option<MouseButton>)`.
    pub const fn to_action_and_button(self) -> (MouseAction, Option<MouseButton>) {
        match self {
            Self::Press(btn) => (MouseAction::Press, Some(btn)),
            Self::Release(btn) => (MouseAction::Release, Some(btn)),
            Self::Wheel(dir) => (MouseAction::Press, Some(dir.to_button())),
            Self::Motion { held } => (MouseAction::Motion, held),
        }
    }
}

/// Validated pointer input event for [`MouseEncoder::encode_event`].
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct MouseEvent {
    pub kind: MouseEventKind,
    pub mods: Modifiers,
    pub x: f32,
    pub y: f32,
}

/// Surface/cell pixel geometry required by [`MouseEncoder`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct MouseGeometry {
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub padding_top: u32,
    pub padding_bottom: u32,
    pub padding_right: u32,
    pub padding_left: u32,
}

/// Normalized pointer input event for [`MouseEncoder`].
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct MouseEventInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub mods: Modifiers,
    pub x: f32,
    pub y: f32,
}

impl MouseEventInput {
    /// Converts a legacy [`MouseEventInput`] into a validated [`MouseEvent`], rejecting
    /// invalid combinations like `Press` with `button: None` or `Release`/`Motion` with a
    /// scroll-wheel button.
    pub fn into_validated(self) -> Option<MouseEvent> {
        let kind = match (self.action, self.button) {
            (MouseAction::Press, Some(MouseButton::WheelUp)) => MouseEventKind::Wheel(WheelDir::Up),
            (MouseAction::Press, Some(MouseButton::WheelDown)) => {
                MouseEventKind::Wheel(WheelDir::Down)
            }
            (MouseAction::Press, Some(MouseButton::WheelLeft)) => {
                MouseEventKind::Wheel(WheelDir::Left)
            }
            (MouseAction::Press, Some(MouseButton::WheelRight)) => {
                MouseEventKind::Wheel(WheelDir::Right)
            }
            (MouseAction::Press, Some(btn)) => MouseEventKind::Press(btn),
            (MouseAction::Press, None) => return None,
            (MouseAction::Release, Some(btn)) if !btn.is_wheel() => MouseEventKind::Release(btn),
            (MouseAction::Release, _) => return None,
            (MouseAction::Motion, Some(btn)) if btn.is_wheel() => return None,
            (MouseAction::Motion, held) => MouseEventKind::Motion { held },
        };
        Some(MouseEvent {
            kind,
            mods: self.mods,
            x: self.x,
            y: self.y,
        })
    }
}

/// Returns `true` if Shift-bypass should override app mouse reporting so the user can
/// perform native text selection / context menus even inside mouse-tracking TUIs.
#[inline]
pub const fn should_bypass_mouse_reporting(mods: Modifiers, mode: MouseTrackingMode) -> bool {
    !matches!(mode, MouseTrackingMode::None) && mods.contains(Modifiers::SHIFT)
}

/// Explicit configuration state of [`MouseEncoder`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MouseEncoderState {
    /// No tracking mode or geometry has been configured yet.
    Unconfigured,
    /// Tracking mode, format, and optional viewport geometry are synchronized with the C encoder.
    Configured {
        mode: MouseTrackingMode,
        format: MouseFormat,
        geom: Option<MouseGeometry>,
        any_button_pressed: bool,
    },
}

/// Safe RAII wrapper around `GhosttyMouseEncoder` + reusable `GhosttyMouseEvent`.
pub struct MouseEncoder {
    encoder: ffi::GhosttyMouseEncoder,
    event: ffi::GhosttyMouseEvent,
    state: MouseEncoderState,
}

// SAFETY: `MouseEncoder` exclusively owns both opaque C handles.
unsafe impl Send for MouseEncoder {}

impl MouseEncoder {
    pub fn new() -> Result<Self, VtError> {
        let mut encoder: ffi::GhosttyMouseEncoder = ptr::null_mut();
        // SAFETY: NULL allocator selects default allocator.
        let rc = unsafe { ffi::ghostty_mouse_encoder_new(ptr::null(), &raw mut encoder) };
        if rc != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc));
        }

        let mut event: ffi::GhosttyMouseEvent = ptr::null_mut();
        // SAFETY: NULL allocator selects default allocator.
        let rc = unsafe { ffi::ghostty_mouse_event_new(ptr::null(), &raw mut event) };
        if rc != ffi::GHOSTTY_SUCCESS {
            // SAFETY: `encoder` was allocated above.
            unsafe { ffi::ghostty_mouse_encoder_free(encoder) };
            return Err(VtError::Ffi(rc));
        }

        Ok(Self {
            encoder,
            event,
            state: MouseEncoderState::Unconfigured,
        })
    }

    /// Returns the explicit configuration state tracked by this encoder.
    pub const fn state(&self) -> MouseEncoderState {
        self.state
    }

    /// Returns the currently configured [`MouseTrackingMode`] (`None` when unconfigured).
    pub const fn tracking_mode(&self) -> MouseTrackingMode {
        match self.state {
            MouseEncoderState::Unconfigured => MouseTrackingMode::None,
            MouseEncoderState::Configured { mode, .. } => mode,
        }
    }

    fn clear_any_button_pressed_if_disabled(
        &mut self,
        mode: MouseTrackingMode,
        prev_pressed: bool,
    ) -> bool {
        if matches!(mode, MouseTrackingMode::None) {
            if prev_pressed {
                let pressed = false;
                // SAFETY: `pressed` is a `bool` matching `OPT_ANY_BUTTON_PRESSED`.
                unsafe {
                    let _ = ffi::ghostty_mouse_encoder_set(
                        self.encoder,
                        ffi::GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                        (&raw const pressed).cast::<c_void>(),
                    );
                }
            }
            false
        } else {
            prev_pressed
        }
    }

    /// Syncs mouse tracking mode and output format atomically from `terminal`.
    pub fn sync_from_terminal(&mut self, terminal: &Terminal) {
        let (mode, format) = {
            let guard = terminal.inner.lock();
            // SAFETY: Both handles are valid while `terminal` is locked.
            unsafe {
                let _ = ffi::ghostty_mouse_encoder_set_from_terminal(self.encoder, guard.raw);
            }
            let mode = crate::query_mouse_tracking_mode_locked(guard.raw)
                .unwrap_or(MouseTrackingMode::None);
            let format = crate::query_mouse_format_locked(guard.raw).unwrap_or(MouseFormat::X10);
            (mode, format)
        };
        let (geom, prev_pressed) = match self.state {
            MouseEncoderState::Unconfigured => (None, false),
            MouseEncoderState::Configured {
                geom,
                any_button_pressed,
                ..
            } => (geom, any_button_pressed),
        };
        let any_button_pressed = self.clear_any_button_pressed_if_disabled(mode, prev_pressed);
        self.state = MouseEncoderState::Configured {
            mode,
            format,
            geom,
            any_button_pressed,
        };
    }

    pub fn set_tracking_mode(&mut self, mode: MouseTrackingMode) {
        let raw = mode as ffi::GhosttyMouseTrackingMode;
        // SAFETY: `raw` matches `GHOSTTY_MOUSE_ENCODER_OPT_EVENT`.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_set(
                self.encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_EVENT,
                (&raw const raw).cast::<c_void>(),
            );
        }
        let (format, geom, prev_pressed) = match self.state {
            MouseEncoderState::Unconfigured => (MouseFormat::X10, None, false),
            MouseEncoderState::Configured {
                format,
                geom,
                any_button_pressed,
                ..
            } => (format, geom, any_button_pressed),
        };
        let any_button_pressed = self.clear_any_button_pressed_if_disabled(mode, prev_pressed);
        self.state = MouseEncoderState::Configured {
            mode,
            format,
            geom,
            any_button_pressed,
        };
    }

    pub fn set_format(&mut self, format: MouseFormat) {
        let raw = format as ffi::GhosttyMouseFormat;
        // SAFETY: `raw` matches `GHOSTTY_MOUSE_ENCODER_OPT_FORMAT`.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_set(
                self.encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_FORMAT,
                (&raw const raw).cast::<c_void>(),
            );
        }
        let (mode, geom, any_button_pressed) = match self.state {
            MouseEncoderState::Unconfigured => (MouseTrackingMode::None, None, false),
            MouseEncoderState::Configured {
                mode,
                geom,
                any_button_pressed,
                ..
            } => (mode, geom, any_button_pressed),
        };
        self.state = MouseEncoderState::Configured {
            mode,
            format,
            geom,
            any_button_pressed,
        };
    }

    pub fn set_geometry(&mut self, geom: MouseGeometry) {
        let raw = ffi::GhosttyMouseEncoderSize {
            size: std::mem::size_of::<ffi::GhosttyMouseEncoderSize>(),
            screen_width: geom.screen_width,
            screen_height: geom.screen_height,
            cell_width: geom.cell_width.max(1),
            cell_height: geom.cell_height.max(1),
            padding_top: geom.padding_top,
            padding_bottom: geom.padding_bottom,
            padding_right: geom.padding_right,
            padding_left: geom.padding_left,
        };
        // SAFETY: `raw` is a properly sized `GhosttyMouseEncoderSize`.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_set(
                self.encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&raw const raw).cast::<c_void>(),
            );
        }
        let (mode, format, any_button_pressed) = match self.state {
            MouseEncoderState::Unconfigured => (MouseTrackingMode::None, MouseFormat::X10, false),
            MouseEncoderState::Configured {
                mode,
                format,
                any_button_pressed,
                ..
            } => (mode, format, any_button_pressed),
        };
        self.state = MouseEncoderState::Configured {
            mode,
            format,
            geom: Some(geom),
            any_button_pressed,
        };
    }

    pub fn set_any_button_pressed(&mut self, pressed: bool) {
        // SAFETY: `pressed` is a `bool` matching `OPT_ANY_BUTTON_PRESSED`.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_set(
                self.encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&raw const pressed).cast::<c_void>(),
            );
        }
        if let MouseEncoderState::Configured {
            any_button_pressed, ..
        } = &mut self.state
        {
            *any_button_pressed = pressed;
        }
    }

    pub fn set_track_last_cell(&mut self, enabled: bool) {
        // SAFETY: `enabled` is a `bool` matching `OPT_TRACK_LAST_CELL`.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_set(
                self.encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                (&raw const enabled).cast::<c_void>(),
            );
        }
    }

    pub fn reset(&mut self) {
        // SAFETY: `self.encoder` is valid.
        unsafe {
            let _ = ffi::ghostty_mouse_encoder_reset(self.encoder);
        }
        if let MouseEncoderState::Configured {
            any_button_pressed, ..
        } = &mut self.state
        {
            *any_button_pressed = false;
        }
    }

    /// Encodes a validated [`MouseEvent`] using the encoder's own configured tracking mode and
    /// Shift-bypass state.
    ///
    /// Returns `Ok(false)` when unconfigured, missing geometry, tracking is `None`, or Shift-bypass
    /// is active (clearing `any_button_pressed` cleanly so motion tracking never wedges).
    pub fn encode_event(&mut self, event: &MouseEvent, out: &mut Vec<u8>) -> Result<bool, VtError> {
        let MouseEncoderState::Configured {
            mode,
            geom: Some(_),
            ..
        } = self.state
        else {
            return Ok(false);
        };
        if matches!(mode, MouseTrackingMode::None) {
            return Ok(false);
        }
        if should_bypass_mouse_reporting(event.mods, mode) {
            // Reset button tracking on bypass so a bypassed press/release never wedges C state.
            self.set_any_button_pressed(false);
            return Ok(false);
        }

        match event.kind {
            MouseEventKind::Press(_) => self.set_any_button_pressed(true),
            MouseEventKind::Release(_) => self.set_any_button_pressed(false),
            MouseEventKind::Wheel(_) | MouseEventKind::Motion { .. } => {}
        }

        let (action, button) = event.kind.to_action_and_button();
        let before = out.len();
        self.encode_raw(action, button, event.mods, event.x, event.y, out)?;
        Ok(out.len() > before)
    }

    /// Encodes `input` into terminal mouse escape bytes, appending them to `out`.
    pub fn encode(&mut self, input: &MouseEventInput, out: &mut Vec<u8>) -> Result<(), VtError> {
        self.encode_raw(
            input.action,
            input.button,
            input.mods,
            input.x,
            input.y,
            out,
        )
    }

    fn encode_raw(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: Modifiers,
        x: f32,
        y: f32,
        out: &mut Vec<u8>,
    ) -> Result<(), VtError> {
        // SAFETY: `self.event` and `self.encoder` are valid exclusive handles.
        unsafe {
            let rc_action =
                ffi::ghostty_mouse_event_set_action(self.event, action as ffi::GhosttyMouseAction);
            let rc_button = match button {
                Some(btn) => {
                    ffi::ghostty_mouse_event_set_button(self.event, btn as ffi::GhosttyMouseButton)
                }
                None => ffi::ghostty_mouse_event_clear_button(self.event),
            };
            let rc_mods = ffi::ghostty_mouse_event_set_mods(self.event, mods.0);
            let rc_pos = ffi::ghostty_mouse_event_set_position(
                self.event,
                ffi::GhosttyMousePosition { x, y },
            );
            for rc in [rc_action, rc_button, rc_mods, rc_pos] {
                if rc != ffi::GHOSTTY_SUCCESS {
                    return Err(VtError::Ffi(rc));
                }
            }

            let mut stack_buf = [0u8; 64];
            let mut written: usize = 0;
            let rc = ffi::ghostty_mouse_encoder_encode(
                self.encoder,
                self.event,
                stack_buf.as_mut_ptr(),
                stack_buf.len(),
                &raw mut written,
            );
            match rc {
                ffi::GHOSTTY_SUCCESS => {
                    out.extend_from_slice(&stack_buf[..written]);
                    Ok(())
                }
                ffi::GHOSTTY_OUT_OF_SPACE => {
                    let start = out.len();
                    out.resize(start + written, 0);
                    let mut actual: usize = 0;
                    let rc2 = ffi::ghostty_mouse_encoder_encode(
                        self.encoder,
                        self.event,
                        out[start..].as_mut_ptr(),
                        written,
                        &raw mut actual,
                    );
                    if rc2 != ffi::GHOSTTY_SUCCESS {
                        out.truncate(start);
                        Err(VtError::Ffi(rc2))
                    } else {
                        out.truncate(start + actual);
                        Ok(())
                    }
                }
                other => Err(VtError::Ffi(other)),
            }
        }
    }
}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        // SAFETY: Both handles were created in `new` and freed once here.
        unsafe {
            ffi::ghostty_mouse_event_free(self.event);
            ffi::ghostty_mouse_encoder_free(self.encoder);
        }
    }
}

// ---------------------------------------------------------------------------
// Paste, Focus (Mode 1004), and Color Scheme (Mode 2031) encoders
// ---------------------------------------------------------------------------

/// Checks conservatively whether `data` is safe to paste without user confirmation
/// (contains no `\n`, `\r`, or bracketed paste end `\x1b[201~`).
pub fn is_paste_safe(data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    // SAFETY: `data` is a valid non-null byte slice of length `data.len()`.
    unsafe { ffi::ghostty_paste_is_safe(data.as_ptr().cast::<c_char>(), data.len()) }
}

/// Encodes paste data for PTY writing, stripping unsafe control bytes and wrapping with
/// bracketed paste sequences (`\x1b[200~...\x1b[201~`) when `bracketed` is `true`.
pub fn encode_paste(data: &[u8], bracketed: bool) -> Result<Vec<u8>, VtError> {
    let mut mutable = data.to_vec();
    let data_ptr = if mutable.is_empty() {
        ptr::null_mut()
    } else {
        mutable.as_mut_ptr().cast::<c_char>()
    };

    let mut required: usize = 0;
    // SAFETY: Passing NULL `buf` queries exact required capacity in `required`.
    let rc = unsafe {
        ffi::ghostty_paste_encode(
            data_ptr,
            mutable.len(),
            bracketed,
            ptr::null_mut(),
            0,
            &raw mut required,
        )
    };
    if rc != ffi::GHOSTTY_SUCCESS && rc != ffi::GHOSTTY_OUT_OF_SPACE {
        return Err(VtError::Ffi(rc));
    }

    let mut out = vec![0u8; required];
    let mut written: usize = 0;
    // SAFETY: `mutable` and `out` have exact valid lengths.
    let rc2 = unsafe {
        ffi::ghostty_paste_encode(
            data_ptr,
            mutable.len(),
            bracketed,
            out.as_mut_ptr(),
            out.len(),
            &raw mut written,
        )
    };
    if rc2 != ffi::GHOSTTY_SUCCESS {
        return Err(VtError::Ffi(rc2));
    }
    out.truncate(written);
    Ok(out)
}

/// Encodes a Mode 1004 focus in (`CSI I`) or focus out (`CSI O`) escape sequence.
pub fn encode_focus(gained: bool) -> Result<Vec<u8>, VtError> {
    let ev = if gained {
        ffi::GHOSTTY_FOCUS_GAINED
    } else {
        ffi::GHOSTTY_FOCUS_LOST
    };
    let mut buf = [0u8; 8];
    let mut written: usize = 0;
    // SAFETY: 8-byte buffer always fits `CSI I` / `CSI O` (3 bytes).
    let rc =
        unsafe { ffi::ghostty_focus_encode(ev, buf.as_mut_ptr(), buf.len(), &raw mut written) };
    if rc != ffi::GHOSTTY_SUCCESS {
        return Err(VtError::Ffi(rc));
    }
    Ok(buf[..written].to_vec())
}

/// Encodes a Mode 2031 color scheme report (`CSI ? 997 ; 1 n` for dark, `2 n` for light).
pub fn encode_color_scheme_report(scheme: ColorScheme) -> Result<Vec<u8>, VtError> {
    let mut buf = [0u8; 16];
    let mut written: usize = 0;
    // SAFETY: 16-byte buffer fits `\x1b[?997;1n` (9 bytes).
    let rc = unsafe {
        ffi::ghostty_color_scheme_report_encode(
            scheme.to_ffi(),
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut written,
        )
    };
    if rc != ffi::GHOSTTY_SUCCESS {
        return Err(VtError::Ffi(rc));
    }
    Ok(buf[..written].to_vec())
}
