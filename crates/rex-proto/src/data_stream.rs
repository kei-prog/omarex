//! Rex Data WebSocket protocol (`/api/data`, `rex.data.terminal.v1` & `rex.data.bytes.v1`).
//!
//! Implements:
//! - Exact little-endian binary handshake frames (`HELLO` 17B, `RESUME` 25B, `WELCOME` 32B, `REJECT` 2B)
//! - RFC 4648 unpadded base64url ticket decoding
//! - Close-code classification (`1000`, `1001`, `1008`, `1011`, `1013`, `4000`)
//! - Strict `O(N)` streaming `ESC _ rex1;<channel_nonce>;<json> ESC \` APC extractor with
//!   `channel_nonce` verification (passing Kitty Graphics `ESC _ G ...` APCs through untouched)
//! - [`TerminalDataStream`] with exact consumed-byte counting and automatic `RESUME` / re-ticket recovery
//! - [`BytesDataStream`] for bidirectional `rex.data.bytes.v1` streams

use std::fmt;
use std::num::NonZeroU8;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use serde::Deserialize;
use serde_json::Value;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

use crate::ProtoError;
use crate::control::ControlClient;
use crate::endpoint::{ApiPath, RexEndpoint};
use crate::transport::{RexWsStream, dial_websocket_path};
use crate::types::{
    DATA_BYTES_SUBPROTOCOL, DATA_TERMINAL_SUBPROTOCOL, DataConnectRequest, ThemeScheme,
};

const DATA_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REX_APC_BYTES: usize = 1024 * 1024;
const REX_APC_PREFIX: &[u8] = b"\x1b_rex1;";

pub const FRAME_TAG_HELLO: u8 = 0x01;
pub const FRAME_TAG_RESUME: u8 = 0x02;
pub const FRAME_TAG_WELCOME: u8 = 0x81;
pub const FRAME_TAG_REJECT: u8 = 0x82;

pub const HELLO_FRAME_LEN: usize = 17;
pub const RESUME_FRAME_LEN: usize = 25;
pub const WELCOME_FRAME_LEN: usize = 32;
pub const REJECT_FRAME_LEN: usize = 2;

/// Redacted 16-byte data reconnect token (never printed in `Debug` logs).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DataReconnectToken([u8; 16]);

impl DataReconnectToken {
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn expose_bytes(&self) -> [u8; 16] {
        self.0
    }
}

impl fmt::Debug for DataReconnectToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataReconnectToken([REDACTED])")
    }
}

/// Decoded 32-byte server `WELCOME` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataWelcome {
    pub reconnect_token: DataReconnectToken,
    pub resume_ttl_ms: u32,
    pub channel_nonce: u64,
}

/// Server `REJECT` reason code byte (`0x01..=0x07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataRejectReason {
    InvalidOrExpiredTicket,
    DuplicateStream,
    StreamUnavailableOrCountTooLow,
    LimitExceeded,
    MalformedOrCountTooHigh,
    ServerError,
    SubprotocolMismatch,
    Unknown(u8),
}

impl DataRejectReason {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0x01 => Self::InvalidOrExpiredTicket,
            0x02 => Self::DuplicateStream,
            0x03 => Self::StreamUnavailableOrCountTooLow,
            0x04 => Self::LimitExceeded,
            0x05 => Self::MalformedOrCountTooHigh,
            0x06 => Self::ServerError,
            0x07 => Self::SubprotocolMismatch,
            other => Self::Unknown(other),
        }
    }

    pub fn to_byte(self) -> u8 {
        match self {
            Self::InvalidOrExpiredTicket => 0x01,
            Self::DuplicateStream => 0x02,
            Self::StreamUnavailableOrCountTooLow => 0x03,
            Self::LimitExceeded => 0x04,
            Self::MalformedOrCountTooHigh => 0x05,
            Self::ServerError => 0x06,
            Self::SubprotocolMismatch => 0x07,
            Self::Unknown(b) => b,
        }
    }
}

impl fmt::Display for DataRejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} (0x{:02x})", self.to_byte())
    }
}

/// Action to take when a `/api/data` WebSocket closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataCloseAction {
    /// Clean stream end (`1000`). Do not resume.
    StreamEnded,
    /// Missed keepalive pings or transient drop (`1001 keepalive timeout` / EOF). Attempt `RESUME`.
    Resume { reason: String },
    /// Server stopped provider (`1001 data provider canceled`). Re-ticket once control is live.
    ProviderCanceled,
    /// Output overflowed resume window (`1013 data reconnect required`). Fetch new ticket + `HELLO`.
    ReconnectFreshSnapshot,
    /// Provider failed (`1011`). Retry with new ticket & backoff.
    ProviderFailed,
    /// Block does not expose this data ref / subprotocol (`1008`). Fatal.
    ProviderUnavailable,
    /// Block closed permanently (`4000 block closed`). Tear down terminal; never reconnect.
    BlockClosed,
    /// Handshake rejected (preceded by `REJECT` frame).
    HandshakeRejected { code: u16, reason: String },
}

/// Classify a `/api/data` WebSocket close frame according to the Rex protocol spec.
pub fn classify_data_close(code: u16, reason: &str) -> DataCloseAction {
    match (code, reason) {
        (1000, _) => DataCloseAction::StreamEnded,
        (4000, _) => DataCloseAction::BlockClosed,
        (1001, "keepalive timeout") => DataCloseAction::Resume {
            reason: reason.to_string(),
        },
        (1001, "data provider canceled") => DataCloseAction::ProviderCanceled,
        (1001, _) => DataCloseAction::Resume {
            reason: reason.to_string(),
        },
        (1008, "data provider unavailable") => DataCloseAction::ProviderUnavailable,
        (1011, "data provider failed") => DataCloseAction::ProviderFailed,
        (1013, "data reconnect required") => DataCloseAction::ReconnectFreshSnapshot,
        (_, "data handshake rejected") => DataCloseAction::HandshakeRejected {
            code,
            reason: reason.to_string(),
        },
        (1013, _) => DataCloseAction::ReconnectFreshSnapshot,
        _ => DataCloseAction::Resume {
            reason: format!("close {code}: {reason}"),
        },
    }
}

/// Decode a 22-char unpadded base64url ticket into its exact 16 raw bytes.
pub fn decode_ticket_16(ticket: &str) -> Result<[u8; 16], ProtoError> {
    let raw = decode_base64url(ticket)?;
    raw.try_into().map_err(|v: Vec<u8>| {
        ProtoError::Protocol(format!(
            "data ticket decoded to {} bytes (expected 16)",
            v.len()
        ))
    })
}

/// Encode 16 raw ticket bytes into unpadded RFC 4648 base64url (22 chars).
pub fn encode_ticket_16(bytes: &[u8; 16]) -> String {
    encode_base64url(bytes)
}

/// Encode a 17-byte `HELLO` binary frame: `[0x01][16-byte ticket]`.
pub fn encode_hello(ticket: [u8; 16]) -> [u8; HELLO_FRAME_LEN] {
    let mut buf = [0u8; HELLO_FRAME_LEN];
    buf[0] = FRAME_TAG_HELLO;
    buf[1..17].copy_from_slice(&ticket);
    buf
}

/// Encode a 25-byte `RESUME` binary frame: `[0x02][16-byte token][u64 LE bytes_received]`.
pub fn encode_resume(token: DataReconnectToken, bytes_received: u64) -> [u8; RESUME_FRAME_LEN] {
    let mut buf = [0u8; RESUME_FRAME_LEN];
    buf[0] = FRAME_TAG_RESUME;
    buf[1..17].copy_from_slice(&token.expose_bytes());
    buf[17..25].copy_from_slice(&bytes_received.to_le_bytes());
    buf
}

/// Decode a 32-byte `WELCOME` frame or 2-byte `REJECT` frame.
pub fn decode_server_handshake(frame: &[u8]) -> Result<DataWelcome, ProtoError> {
    if frame.is_empty() {
        return Err(ProtoError::Protocol("empty data handshake frame".into()));
    }
    match frame[0] {
        FRAME_TAG_WELCOME => {
            if frame.len() != WELCOME_FRAME_LEN {
                return Err(ProtoError::Protocol(format!(
                    "WELCOME frame must be {WELCOME_FRAME_LEN} bytes, got {}",
                    frame.len()
                )));
            }
            let mut token = [0u8; 16];
            token.copy_from_slice(&frame[1..17]);
            let resume_ttl_ms = u32::from_le_bytes([frame[20], frame[21], frame[22], frame[23]]);
            let channel_nonce = u64::from_le_bytes([
                frame[24], frame[25], frame[26], frame[27], frame[28], frame[29], frame[30],
                frame[31],
            ]);
            if channel_nonce == 0 {
                return Err(ProtoError::Protocol(
                    "WELCOME channel_nonce must be non-zero".into(),
                ));
            }
            Ok(DataWelcome {
                reconnect_token: DataReconnectToken::from_bytes(token),
                resume_ttl_ms,
                channel_nonce,
            })
        }
        FRAME_TAG_REJECT => {
            if frame.len() < REJECT_FRAME_LEN {
                return Err(ProtoError::Protocol(
                    "truncated REJECT handshake frame".into(),
                ));
            }
            Err(ProtoError::DataRejected(DataRejectReason::from_byte(
                frame[1],
            )))
        }
        other => Err(ProtoError::Protocol(format!(
            "unexpected data handshake tag 0x{other:02x}"
        ))),
    }
}

// ============================================================================
// Strict O(N) Streaming `rex1;<channel_nonce>;<json>` APC Framer
// ============================================================================

/// Authenticated in-band Rex control message extracted from `ESC _ rex1;<nonce>;<json> ESC \`.
#[derive(Debug, Clone, PartialEq)]
pub enum RexControlMessage {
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
        scheme: Option<ThemeScheme>,
    },
    ChildExited {
        exit_code: i32,
    },
    Unknown {
        msg_type: String,
        raw: Value,
    },
}

impl RexControlMessage {
    pub fn parse_json(json_str: &str) -> Result<Self, serde_json::Error> {
        let raw: Value = serde_json::from_str(json_str)?;
        let msg_type = raw
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match msg_type.as_str() {
            "resize" => {
                #[derive(Deserialize)]
                struct ResizeMsg {
                    cols: u16,
                    rows: u16,
                    #[serde(default)]
                    cell_width_px: u32,
                    #[serde(default)]
                    cell_height_px: u32,
                    #[serde(default)]
                    owner: Option<String>,
                }
                let r: ResizeMsg = serde_json::from_value(raw)?;
                Ok(Self::Resize {
                    cols: r.cols,
                    rows: r.rows,
                    cell_width_px: r.cell_width_px,
                    cell_height_px: r.cell_height_px,
                    owner: r.owner,
                })
            }
            "theme" => {
                #[derive(Deserialize)]
                struct ThemeMsg {
                    #[serde(default)]
                    foreground: Option<String>,
                    #[serde(default)]
                    background: Option<String>,
                    #[serde(default)]
                    cursor: Option<String>,
                    #[serde(default, deserialize_with = "crate::types::deserialize_null_default")]
                    palette: Vec<String>,
                    #[serde(default)]
                    scheme: Option<ThemeScheme>,
                }
                let t: ThemeMsg = serde_json::from_value(raw)?;
                Ok(Self::Theme {
                    foreground: t.foreground,
                    background: t.background,
                    cursor: t.cursor,
                    palette: t.palette,
                    scheme: t.scheme,
                })
            }
            "child_exited" => {
                #[derive(Deserialize)]
                struct ExitMsg {
                    exit_code: i32,
                }
                let e: ExitMsg = serde_json::from_value(raw)?;
                Ok(Self::ChildExited {
                    exit_code: e.exit_code,
                })
            }
            _ => Ok(Self::Unknown { msg_type, raw }),
        }
    }
}

/// Output items produced in exact stream order by [`RexApcFramer`].
#[derive(Debug, Clone, PartialEq)]
pub enum FramedChunk {
    /// Raw VT bytes (including Kitty Graphics `ESC _ G ...`, OSCs, CSI, text) to feed into `libghostty-vt`.
    VtBytes(Bytes),
    /// Nonce-authenticated Rex control APC message.
    Control(RexControlMessage),
}

/// Bounded matched prefix length in `1..REX_APC_PREFIX.len()` (makes 0 and out-of-bounds
/// indices into `REX_APC_PREFIX` unrepresentable at compile time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrefixMatchLen(NonZeroU8);

impl PrefixMatchLen {
    const ONE: Self = Self(NonZeroU8::MIN);

    #[inline]
    fn as_usize(self) -> usize {
        usize::from(self.0.get())
    }

    /// Advances by 1 byte, returning `None` when the full prefix (`REX_APC_PREFIX.len()`) is matched.
    #[inline]
    fn advance(self) -> Option<Self> {
        let next = self.0.get().saturating_add(1);
        if usize::from(next) < REX_APC_PREFIX.len() {
            NonZeroU8::new(next).map(Self)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
enum FramerState {
    /// Normal scanning state; emits bytes until `0x1b`.
    Ground,
    /// Matched `1..REX_APC_PREFIX.len()` bytes of `b"\x1b_rex1;"`.
    MatchingPrefix(PrefixMatchLen),
    /// Inside `rex1;` APC body; accumulating bytes until `ESC \`.
    InPayload(Vec<u8>),
    /// Saw `0x1b` inside `InPayload`; if next byte is `b'\\'`, APC terminates;
    /// if next byte is `0x1b`, pushes the prior `0x1b` and stays in `InPayloadEsc`.
    InPayloadEsc(Vec<u8>),
    /// Oversized untrusted `rex1;` APC: discarding payload bytes until `ESC \` terminator.
    DiscardingOversized,
    /// Saw `0x1b` inside `DiscardingOversized`; `b'\\'` returns cleanly to `Ground`.
    DiscardingOversizedEsc,
}

/// Strict `O(N)` linear-time streaming framer that extracts nonce-verified
/// `ESC _ rex1;<channel_nonce>;<json> ESC \` control APCs across arbitrary chunk boundaries.
///
/// Security & compatibility invariants:
/// - **Constant-work per byte**: zero quadratic rescans or `remove(0)` memmoves.
/// - **Kitty Graphics safe**: `ESC _ G ...` diverges at byte 2 (`'G' != 'r'`) and is flushed
///   verbatim into [`FramedChunk::VtBytes`].
/// - **Nonce verification**: Any `rex1;` APC whose decimal nonce does not equal
///   `expected_channel_nonce` (e.g., spoofed by an untrusted PTY program) is **rejected** and
///   never emitted as [`FramedChunk::Control`].
#[derive(Debug, Clone)]
pub struct RexApcFramer {
    expected_nonce: u64,
    state: FramerState,
    spoofed_count: u64,
}

impl RexApcFramer {
    pub fn new(expected_channel_nonce: u64) -> Self {
        Self {
            expected_nonce: expected_channel_nonce,
            state: FramerState::Ground,
            spoofed_count: 0,
        }
    }

    /// Number of spoofed/unauthenticated `rex1;` APCs ignored so far.
    pub fn spoofed_apc_count(&self) -> u64 {
        self.spoofed_count
    }

    /// Returns the expected channel nonce this framer authenticates against.
    pub fn expected_nonce(&self) -> u64 {
        self.expected_nonce
    }

    /// Process a chunk of post-snapshot stream bytes in strict `O(N)` time.
    pub fn feed(&mut self, input: &[u8]) -> Vec<FramedChunk> {
        let mut out = Vec::new();
        let mut vt_buf = BytesMut::new();
        let mut i = 0usize;

        while i < input.len() {
            match &mut self.state {
                FramerState::Ground => {
                    // Fast SIMD-friendly slice scan for next ESC (`0x1b`).
                    if let Some(rel) = input[i..].iter().position(|&b| b == 0x1b) {
                        if rel > 0 {
                            vt_buf.extend_from_slice(&input[i..i + rel]);
                        }
                        i += rel + 1;
                        self.state = FramerState::MatchingPrefix(PrefixMatchLen::ONE);
                    } else {
                        vt_buf.extend_from_slice(&input[i..]);
                        i = input.len();
                    }
                }
                FramerState::MatchingPrefix(matched) => {
                    let b = input[i];
                    let idx = matched.as_usize();
                    if b == REX_APC_PREFIX[idx] {
                        i += 1;
                        if let Some(next_len) = matched.advance() {
                            *matched = next_len;
                        } else {
                            if !vt_buf.is_empty() {
                                out.push(FramedChunk::VtBytes(vt_buf.split().freeze()));
                            }
                            self.state = FramerState::InPayload(Vec::with_capacity(128));
                        }
                    } else {
                        // Prefix diverged (e.g., Kitty Graphics `ESC _ G`, CSI `ESC [`, OSC `ESC ]`).
                        vt_buf.extend_from_slice(&REX_APC_PREFIX[..idx]);
                        self.state = FramerState::Ground;
                        // Re-process byte `b` in Ground state (in case `b == 0x1b`).
                    }
                }
                FramerState::InPayload(buf) => {
                    if let Some(rel) = input[i..].iter().position(|&b| b == 0x1b) {
                        let end = i + rel;
                        if buf.len() + rel <= MAX_REX_APC_BYTES {
                            buf.extend_from_slice(&input[i..end]);
                            let owned = std::mem::take(buf);
                            self.state = FramerState::InPayloadEsc(owned);
                        } else {
                            // Oversized untrusted APC — discard remaining bytes up to ST (`ESC \`).
                            tracing::warn!("ignoring oversized rex1 APC (> {MAX_REX_APC_BYTES} B)");
                            self.spoofed_count += 1;
                            self.state = FramerState::DiscardingOversizedEsc;
                        }
                        i = end + 1;
                    } else {
                        let rem = input.len() - i;
                        if buf.len() + rem <= MAX_REX_APC_BYTES {
                            buf.extend_from_slice(&input[i..]);
                        } else {
                            tracing::warn!("ignoring oversized rex1 APC (> {MAX_REX_APC_BYTES} B)");
                            self.spoofed_count += 1;
                            self.state = FramerState::DiscardingOversized;
                        }
                        i = input.len();
                    }
                }
                FramerState::InPayloadEsc(buf) => {
                    let b = input[i];
                    i += 1;
                    if b == b'\\' {
                        // Complete ST (`ESC \`) reached! Validate nonce & parse JSON.
                        let payload = std::mem::take(buf);
                        self.state = FramerState::Ground;
                        if let Some(ctrl) = self.verify_and_parse(&payload) {
                            out.push(FramedChunk::Control(ctrl));
                        }
                    } else if b == 0x1b {
                        // Repeated ESC (`... ESC ESC \`): record prior ESC and STAY in InPayloadEsc
                        // so a following `\` still terminates the APC cleanly!
                        if buf.len() < MAX_REX_APC_BYTES {
                            buf.push(0x1b);
                        } else {
                            tracing::warn!("ignoring oversized rex1 APC (> {MAX_REX_APC_BYTES} B)");
                            self.spoofed_count += 1;
                            self.state = FramerState::DiscardingOversizedEsc;
                        }
                    } else if buf.len() + 2 <= MAX_REX_APC_BYTES {
                        buf.push(0x1b);
                        buf.push(b);
                        let owned = std::mem::take(buf);
                        self.state = FramerState::InPayload(owned);
                    } else {
                        tracing::warn!("ignoring oversized rex1 APC (> {MAX_REX_APC_BYTES} B)");
                        self.spoofed_count += 1;
                        self.state = FramerState::DiscardingOversized;
                    }
                }
                FramerState::DiscardingOversized => {
                    if let Some(rel) = input[i..].iter().position(|&b| b == 0x1b) {
                        i += rel + 1;
                        self.state = FramerState::DiscardingOversizedEsc;
                    } else {
                        i = input.len();
                    }
                }
                FramerState::DiscardingOversizedEsc => {
                    let b = input[i];
                    i += 1;
                    if b == b'\\' {
                        self.state = FramerState::Ground;
                    } else if b != 0x1b {
                        self.state = FramerState::DiscardingOversized;
                    }
                }
            }
        }

        if !vt_buf.is_empty() {
            out.push(FramedChunk::VtBytes(vt_buf.freeze()));
        }
        out
    }

    /// Flush any pending partial prefix bytes at EOF and reset to `Ground`.
    pub fn finish(&mut self) -> Vec<FramedChunk> {
        let mut out = Vec::new();
        if let FramerState::MatchingPrefix(matched) = self.state {
            out.push(FramedChunk::VtBytes(Bytes::copy_from_slice(
                &REX_APC_PREFIX[..matched.as_usize()],
            )));
        }
        self.state = FramerState::Ground;
        out
    }

    fn verify_and_parse(&mut self, payload: &[u8]) -> Option<RexControlMessage> {
        let text = std::str::from_utf8(payload).ok()?;
        let (nonce_str, json_str) = text.split_once(';')?;
        let parsed_nonce = nonce_str.parse::<u64>().ok();
        if parsed_nonce != Some(self.expected_nonce) {
            self.spoofed_count += 1;
            tracing::warn!(
                expected = self.expected_nonce,
                got = ?parsed_nonce,
                "rejected spoofed/unauthenticated rex1 APC"
            );
            return None;
        }
        match RexControlMessage::parse_json(json_str) {
            Ok(msg) => Some(msg),
            Err(err) => {
                tracing::warn!(error = %err, "failed to parse authenticated rex1 APC JSON");
                None
            }
        }
    }
}

// ============================================================================
// Live Terminal & Bidirectional Bytes Data Streams
// ============================================================================

/// Events produced by [`TerminalDataStream::next_chunk`].
#[derive(Debug, Clone)]
pub enum TerminalStreamChunk {
    /// Raw stream bytes (Phase 1 `GHOSTSNP` snapshot bytes, followed by Phase 2 VT + `rex1;` APC bytes).
    /// Total consumed bytes is updated atomically when yielded.
    Bytes(Bytes),
    /// Stream seamlessly resumed after a transient disconnect (`channel_nonce` unchanged).
    Resumed {
        bytes_received: u64,
        welcome: DataWelcome,
    },
    /// Stream closed and cannot resume automatically.
    Closed(DataCloseAction),
}

/// Permanent terminal stream close reason (stream must never resume or reopen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalCloseReason {
    StreamEnded,
    BlockClosed,
    ProviderUnavailable,
    ClientClosed,
}

impl TerminalCloseReason {
    pub fn to_close_action(self) -> DataCloseAction {
        match self {
            Self::StreamEnded | Self::ClientClosed => DataCloseAction::StreamEnded,
            Self::BlockClosed => DataCloseAction::BlockClosed,
            Self::ProviderUnavailable => DataCloseAction::ProviderUnavailable,
        }
    }
}

/// Observable lifecycle phase of [`TerminalDataStream`] (`DataStreamLifecycle.tla`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStreamPhase {
    Live,
    DisconnectedCanResume,
    DisconnectedNeedsReopen,
    Closed(TerminalCloseReason),
}

enum DisconnectRecovery {
    CanResume {
        welcome: DataWelcome,
        bytes_received: u64,
        reason: String,
    },
    NeedsFreshTicket {
        welcome: DataWelcome,
        bytes_received: u64,
        action: DataCloseAction,
    },
}

enum TerminalStreamState {
    Live {
        ws: RexWsStream,
        welcome: DataWelcome,
        bytes_received: u64,
    },
    Disconnected(DisconnectRecovery),
    Closed {
        welcome: DataWelcome,
        bytes_received: u64,
        reason: TerminalCloseReason,
    },
}

impl TerminalStreamState {
    fn welcome(&self) -> DataWelcome {
        match self {
            Self::Live { welcome, .. }
            | Self::Disconnected(
                DisconnectRecovery::CanResume { welcome, .. }
                | DisconnectRecovery::NeedsFreshTicket { welcome, .. },
            )
            | Self::Closed { welcome, .. } => *welcome,
        }
    }

    fn bytes_received(&self) -> u64 {
        match self {
            Self::Live { bytes_received, .. }
            | Self::Disconnected(
                DisconnectRecovery::CanResume { bytes_received, .. }
                | DisconnectRecovery::NeedsFreshTicket { bytes_received, .. },
            )
            | Self::Closed { bytes_received, .. } => *bytes_received,
        }
    }

    fn phase(&self) -> TerminalStreamPhase {
        match self {
            Self::Live { .. } => TerminalStreamPhase::Live,
            Self::Disconnected(DisconnectRecovery::CanResume { .. }) => {
                TerminalStreamPhase::DisconnectedCanResume
            }
            Self::Disconnected(DisconnectRecovery::NeedsFreshTicket { .. }) => {
                TerminalStreamPhase::DisconnectedNeedsReopen
            }
            Self::Closed { reason, .. } => TerminalStreamPhase::Closed(*reason),
        }
    }
}

/// Active `rex.data.terminal.v1` WebSocket stream tracking exact consumed bytes and explicit
/// connection/disconnect/closed lifecycle state for seamless `RESUME` (`DataStreamLifecycle.tla`).
pub struct TerminalDataStream {
    endpoint: RexEndpoint,
    session_id: String,
    block_id: String,
    data_ref_id: String,
    state: TerminalStreamState,
}

impl TerminalDataStream {
    /// Open a new terminal stream using a single-use 22-char base64url ticket from `data.connect`
    /// or `session.bootstrap`.
    pub async fn connect_with_ticket(
        endpoint: RexEndpoint,
        session_id: impl Into<String>,
        block_id: impl Into<String>,
        data_ref_id: impl Into<String>,
        ticket: &str,
    ) -> Result<Self, ProtoError> {
        let ticket_bytes = decode_ticket_16(ticket)?;
        let mut ws =
            dial_websocket_path(&endpoint, ApiPath::Data, DATA_TERMINAL_SUBPROTOCOL).await?;
        let hello = encode_hello(ticket_bytes);
        ws.send_message(Message::Binary(hello.to_vec().into()))
            .await?;
        let welcome = recv_data_handshake(&mut ws).await?;

        Ok(Self {
            endpoint,
            session_id: session_id.into(),
            block_id: block_id.into(),
            data_ref_id: data_ref_id.into(),
            state: TerminalStreamState::Live {
                ws,
                welcome,
                bytes_received: 0,
            },
        })
    }

    /// Wrap an already-handshaken terminal WebSocket stream (used by tests).
    #[cfg(test)]
    pub(crate) fn from_raw_for_test(
        endpoint: RexEndpoint,
        session_id: impl Into<String>,
        block_id: impl Into<String>,
        ws: RexWsStream,
        welcome: DataWelcome,
    ) -> Self {
        Self {
            endpoint,
            session_id: session_id.into(),
            block_id: block_id.into(),
            data_ref_id: "terminal".into(),
            state: TerminalStreamState::Live {
                ws,
                welcome,
                bytes_received: 0,
            },
        }
    }

    /// Fetch a fresh ticket via `control.data_connect` and open the terminal data stream.
    pub async fn connect(
        control: &ControlClient,
        session_id: impl Into<String>,
        block_id: impl Into<String>,
    ) -> Result<Self, ProtoError> {
        let session_id = session_id.into();
        let block_id = block_id.into();
        let (ticket_res, _) = control
            .data_connect(&DataConnectRequest {
                session_id: session_id.clone(),
                block_id: block_id.clone(),
                data_ref_id: "terminal".into(),
                subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.into()),
            })
            .await?;
        Self::connect_with_ticket(
            control.endpoint().clone(),
            session_id,
            block_id,
            "terminal",
            &ticket_res.ticket,
        )
        .await
    }

    pub fn phase(&self) -> TerminalStreamPhase {
        self.state.phase()
    }

    pub fn welcome(&self) -> DataWelcome {
        self.state.welcome()
    }

    pub fn channel_nonce(&self) -> u64 {
        self.state.welcome().channel_nonce
    }

    /// Exact count of post-`WELCOME` stream bytes yielded to the caller across all connections.
    pub fn bytes_received(&self) -> u64 {
        self.state.bytes_received()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn block_id(&self) -> &str {
        &self.block_id
    }

    /// Transition `Live` -> `Disconnected` / `Closed` based on a classified close action,
    /// immediately dropping the underlying WebSocket so the server releases the old stream
    /// before any subsequent `RESUME` dial (preventing `0x02 DuplicateStream`).
    fn apply_close_action(&mut self, action: DataCloseAction) -> DataCloseAction {
        let welcome = self.state.welcome();
        let bytes_received = self.state.bytes_received();
        match &action {
            DataCloseAction::StreamEnded => {
                self.state = TerminalStreamState::Closed {
                    welcome,
                    bytes_received,
                    reason: TerminalCloseReason::StreamEnded,
                };
            }
            DataCloseAction::BlockClosed => {
                self.state = TerminalStreamState::Closed {
                    welcome,
                    bytes_received,
                    reason: TerminalCloseReason::BlockClosed,
                };
            }
            DataCloseAction::ProviderUnavailable => {
                self.state = TerminalStreamState::Closed {
                    welcome,
                    bytes_received,
                    reason: TerminalCloseReason::ProviderUnavailable,
                };
            }
            DataCloseAction::Resume { reason } => {
                self.state = TerminalStreamState::Disconnected(DisconnectRecovery::CanResume {
                    welcome,
                    bytes_received,
                    reason: reason.clone(),
                });
            }
            DataCloseAction::ReconnectFreshSnapshot
            | DataCloseAction::ProviderCanceled
            | DataCloseAction::ProviderFailed
            | DataCloseAction::HandshakeRejected { .. } => {
                self.state =
                    TerminalStreamState::Disconnected(DisconnectRecovery::NeedsFreshTicket {
                        welcome,
                        bytes_received,
                        action: action.clone(),
                    });
            }
        }
        action
    }

    /// Read the next stream chunk. Automatically handles WebSocket keepalive pings.
    ///
    /// Does **not** automatically reconnect; call [`Self::resume`] on [`DataCloseAction::Resume`]
    /// or [`Self::recover_or_reopen`] on transient / overflow closes. Terminal closes
    /// (`BlockClosed`, `StreamEnded`, `ProviderUnavailable`, `close_clean`) stay permanently closed.
    pub async fn next_chunk(&mut self) -> Result<TerminalStreamChunk, ProtoError> {
        loop {
            let next_event = match &mut self.state {
                TerminalStreamState::Closed { reason, .. } => {
                    return Ok(TerminalStreamChunk::Closed(reason.to_close_action()));
                }
                TerminalStreamState::Disconnected(DisconnectRecovery::CanResume {
                    reason, ..
                }) => {
                    return Ok(TerminalStreamChunk::Closed(DataCloseAction::Resume {
                        reason: reason.clone(),
                    }));
                }
                TerminalStreamState::Disconnected(DisconnectRecovery::NeedsFreshTicket {
                    action,
                    ..
                }) => {
                    return Ok(TerminalStreamChunk::Closed(action.clone()));
                }
                TerminalStreamState::Live {
                    ws, bytes_received, ..
                } => match ws.next_message().await {
                    Some(Ok(Message::Binary(data))) => {
                        *bytes_received = bytes_received
                            .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
                        return Ok(TerminalStreamChunk::Bytes(data));
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws.send_message(Message::Pong(payload)).await {
                            Some(DataCloseAction::Resume {
                                reason: format!("failed to send pong: {err}"),
                            })
                        } else {
                            None
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Text(_)))
                    | Some(Ok(Message::Frame(_))) => None,
                    Some(Ok(Message::Close(cf))) => {
                        let (code, reason) = cf
                            .as_ref()
                            .map(|c| (u16::from(c.code), c.reason.as_str()))
                            .unwrap_or((1006, "unexpected close"));
                        Some(classify_data_close(code, reason))
                    }
                    Some(Err(err)) => Some(DataCloseAction::Resume {
                        reason: err.to_string(),
                    }),
                    None => Some(DataCloseAction::Resume {
                        reason: "data socket EOF".into(),
                    }),
                },
            };

            if let Some(action) = next_event {
                let recorded = self.apply_close_action(action);
                return Ok(TerminalStreamChunk::Closed(recorded));
            }
        }
    }

    /// Attempt to seamlessly resume this stream on a brand-new WebSocket using the latest
    /// `reconnect_token` and exact `bytes_received` count (requires no control connection).
    ///
    /// Guarantees:
    /// - Refuses to resume a permanently closed stream (`BlockClosed`, `StreamEnded`, etc.).
    /// - Drops any previous WebSocket handle **before** dialing the new socket (preventing `DuplicateStream`).
    /// - Verifies `channel_nonce` continuity so `RexApcFramer` never silently desyncs.
    pub async fn resume(&mut self) -> Result<DataWelcome, ProtoError> {
        let (prev_welcome, bytes_received) = match &self.state {
            TerminalStreamState::Closed { reason, .. } => {
                return Err(ProtoError::Closed(format!(
                    "cannot resume permanently closed terminal stream ({reason:?})"
                )));
            }
            TerminalStreamState::Live {
                welcome,
                bytes_received,
                ..
            } => {
                let w = *welcome;
                let b = *bytes_received;
                // Drop old WebSocket BEFORE dialing new_ws to avoid 0x02 DuplicateStream.
                self.state = TerminalStreamState::Disconnected(DisconnectRecovery::CanResume {
                    welcome: w,
                    bytes_received: b,
                    reason: "proactive resume".into(),
                });
                (w, b)
            }
            TerminalStreamState::Disconnected(
                DisconnectRecovery::CanResume {
                    welcome,
                    bytes_received,
                    ..
                }
                | DisconnectRecovery::NeedsFreshTicket {
                    welcome,
                    bytes_received,
                    ..
                },
            ) => (*welcome, *bytes_received),
        };

        let mut new_ws =
            dial_websocket_path(&self.endpoint, ApiPath::Data, DATA_TERMINAL_SUBPROTOCOL).await?;
        let resume_frame = encode_resume(prev_welcome.reconnect_token, bytes_received);
        new_ws
            .send_message(Message::Binary(resume_frame.to_vec().into()))
            .await?;
        let new_welcome = recv_data_handshake(&mut new_ws).await?;
        if new_welcome.channel_nonce != prev_welcome.channel_nonce {
            return Err(ProtoError::Protocol(format!(
                "data stream RESUME rotated channel_nonce (expected {}, got {})",
                prev_welcome.channel_nonce, new_welcome.channel_nonce
            )));
        }

        self.state = TerminalStreamState::Live {
            ws: new_ws,
            welcome: new_welcome,
            bytes_received,
        };
        Ok(new_welcome)
    }

    /// Recover this stream respecting the classified close state:
    /// - Permanently closed streams (`BlockClosed`, `StreamEnded`, `ProviderUnavailable`) return `Err(Closed)`.
    /// - `ReconnectFreshSnapshot` (1013) / `ProviderCanceled` / `ProviderFailed` skip `RESUME` and
    ///   immediately request a fresh ticket via `control.data_connect`.
    /// - Transient drops attempt [`Self::resume`] first and fall back to a fresh ticket if declined
    ///   (except fatal `SubprotocolMismatch`).
    pub async fn recover_or_reopen(
        &mut self,
        control: &ControlClient,
    ) -> Result<RecoveryOutcome, ProtoError> {
        match &self.state {
            TerminalStreamState::Closed { reason, .. } => {
                return Err(ProtoError::Closed(format!(
                    "cannot recover permanently closed terminal stream ({reason:?})"
                )));
            }
            TerminalStreamState::Disconnected(DisconnectRecovery::NeedsFreshTicket {
                action,
                ..
            }) => {
                tracing::info!(
                    block_id = %self.block_id,
                    close_action = ?action,
                    "skipping RESUME per close code; requesting fresh ticket"
                );
                return self.reopen_fresh(control).await;
            }
            TerminalStreamState::Live { .. }
            | TerminalStreamState::Disconnected(DisconnectRecovery::CanResume { .. }) => {}
        }

        match self.resume().await {
            Ok(welcome) => Ok(RecoveryOutcome::ResumedInPlace {
                bytes_received: self.bytes_received(),
                welcome,
            }),
            Err(ProtoError::DataRejected(DataRejectReason::SubprotocolMismatch)) => Err(
                ProtoError::DataRejected(DataRejectReason::SubprotocolMismatch),
            ),
            Err(err) => {
                tracing::info!(
                    block_id = %self.block_id,
                    error = %err,
                    "data stream RESUME declined; requesting fresh ticket"
                );
                self.reopen_fresh(control).await
            }
        }
    }

    async fn reopen_fresh(
        &mut self,
        control: &ControlClient,
    ) -> Result<RecoveryOutcome, ProtoError> {
        let (ticket_res, _) = control
            .data_connect(&DataConnectRequest {
                session_id: self.session_id.clone(),
                block_id: self.block_id.clone(),
                data_ref_id: self.data_ref_id.clone(),
                subprotocol: Some(DATA_TERMINAL_SUBPROTOCOL.into()),
            })
            .await?;
        let reopened = Self::connect_with_ticket(
            self.endpoint.clone(),
            self.session_id.clone(),
            self.block_id.clone(),
            self.data_ref_id.clone(),
            &ticket_res.ticket,
        )
        .await?;
        let welcome = reopened.welcome();
        self.state = reopened.state;
        Ok(RecoveryOutcome::ReopenedFreshSnapshot { welcome })
    }

    /// Close the WebSocket cleanly with status `1000` and transition permanently to `Closed`.
    pub async fn close_clean(&mut self) -> Result<(), ProtoError> {
        let welcome = self.state.welcome();
        let bytes_received = self.state.bytes_received();
        let prev = std::mem::replace(
            &mut self.state,
            TerminalStreamState::Closed {
                welcome,
                bytes_received,
                reason: TerminalCloseReason::ClientClosed,
            },
        );
        if let TerminalStreamState::Live { mut ws, .. } = prev {
            ws.close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }))
            .await?;
        }
        Ok(())
    }
}

/// Result of [`TerminalDataStream::recover_or_reopen`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// Stream resumed seamlessly at the exact byte offset (no new snapshot).
    ResumedInPlace {
        bytes_received: u64,
        welcome: DataWelcome,
    },
    /// Stream reopened with a brand-new ticket (starts with a new `GHOSTSNP` snapshot and nonce).
    ReopenedFreshSnapshot { welcome: DataWelcome },
}

/// Observable half-close lifecycle phase of [`BytesDataStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BytesStreamPhase {
    Open,
    WriteHalfClosed,
    ReadHalfClosed,
    BothHalfClosed,
    Closed { clean: bool },
}

enum BytesStreamState {
    Open {
        ws: RexWsStream,
        welcome: DataWelcome,
        bytes_received: u64,
    },
    WriteHalfClosed {
        ws: RexWsStream,
        welcome: DataWelcome,
        bytes_received: u64,
    },
    ReadHalfClosed {
        ws: RexWsStream,
        welcome: DataWelcome,
        bytes_received: u64,
    },
    BothHalfClosed {
        ws: RexWsStream,
        welcome: DataWelcome,
        bytes_received: u64,
    },
    Closed {
        welcome: DataWelcome,
        bytes_received: u64,
        clean: bool,
    },
}

impl BytesStreamState {
    fn welcome(&self) -> DataWelcome {
        match self {
            Self::Open { welcome, .. }
            | Self::WriteHalfClosed { welcome, .. }
            | Self::ReadHalfClosed { welcome, .. }
            | Self::BothHalfClosed { welcome, .. }
            | Self::Closed { welcome, .. } => *welcome,
        }
    }

    fn bytes_received(&self) -> u64 {
        match self {
            Self::Open { bytes_received, .. }
            | Self::WriteHalfClosed { bytes_received, .. }
            | Self::ReadHalfClosed { bytes_received, .. }
            | Self::BothHalfClosed { bytes_received, .. }
            | Self::Closed { bytes_received, .. } => *bytes_received,
        }
    }

    fn phase(&self) -> BytesStreamPhase {
        match self {
            Self::Open { .. } => BytesStreamPhase::Open,
            Self::WriteHalfClosed { .. } => BytesStreamPhase::WriteHalfClosed,
            Self::ReadHalfClosed { .. } => BytesStreamPhase::ReadHalfClosed,
            Self::BothHalfClosed { .. } => BytesStreamPhase::BothHalfClosed,
            Self::Closed { clean, .. } => BytesStreamPhase::Closed { clean: *clean },
        }
    }
}

/// Bidirectional `rex.data.bytes.v1` data stream (used for file uploads, downloads, fs, tunnels)
/// with explicit half-close state tracking and strict clean-EOF validation.
pub struct BytesDataStream {
    state: BytesStreamState,
}

impl BytesDataStream {
    /// Connect to `/api/data` with subprotocol `rex.data.bytes.v1` and complete the `HELLO`/`WELCOME` handshake.
    pub async fn connect_with_ticket(
        endpoint: &RexEndpoint,
        ticket: &str,
    ) -> Result<Self, ProtoError> {
        let ticket_bytes = decode_ticket_16(ticket)?;
        let mut ws = dial_websocket_path(endpoint, ApiPath::Data, DATA_BYTES_SUBPROTOCOL).await?;
        let hello = encode_hello(ticket_bytes);
        ws.send_message(Message::Binary(hello.to_vec().into()))
            .await?;
        let welcome = recv_data_handshake(&mut ws).await?;
        Ok(Self {
            state: BytesStreamState::Open {
                ws,
                welcome,
                bytes_received: 0,
            },
        })
    }

    pub fn phase(&self) -> BytesStreamPhase {
        self.state.phase()
    }

    pub fn welcome(&self) -> DataWelcome {
        self.state.welcome()
    }

    pub fn bytes_received(&self) -> u64 {
        self.state.bytes_received()
    }

    fn mark_closed(&mut self, clean: bool) {
        let welcome = self.state.welcome();
        let bytes_received = self.state.bytes_received();
        self.state = BytesStreamState::Closed {
            welcome,
            bytes_received,
            clean,
        };
    }

    /// Send one non-empty binary chunk (backpressure-aware: flushes per chunk).
    ///
    /// Rejects writes after [`Self::half_close`] or stream closure.
    pub async fn send_chunk(&mut self, chunk: Bytes) -> Result<(), ProtoError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let ws = match &mut self.state {
            BytesStreamState::Open { ws, .. } | BytesStreamState::ReadHalfClosed { ws, .. } => ws,
            BytesStreamState::WriteHalfClosed { .. } | BytesStreamState::BothHalfClosed { .. } => {
                return Err(ProtoError::Protocol(
                    "cannot send_chunk after write half-close".into(),
                ));
            }
            BytesStreamState::Closed { .. } => {
                return Err(ProtoError::Closed("bytes stream is already closed".into()));
            }
        };
        ws.send_message(Message::Binary(chunk)).await
    }

    /// Signals client-to-server EOF (`CloseWrite`) on `rex.data.bytes.v1` by sending a
    /// zero-length binary WebSocket message without closing the connection, allowing the server
    /// to finish processing (e.g. a multi-file upload batch) and reply with its final close status.
    pub async fn half_close(&mut self) -> Result<(), ProtoError> {
        match &mut self.state {
            BytesStreamState::Open { ws, .. } | BytesStreamState::ReadHalfClosed { ws, .. } => {
                ws.send_message(Message::Binary(Bytes::new())).await?;
            }
            BytesStreamState::WriteHalfClosed { .. } | BytesStreamState::BothHalfClosed { .. } => {
                return Err(ProtoError::Protocol(
                    "bytes stream write half already closed".into(),
                ));
            }
            BytesStreamState::Closed { .. } => {
                return Err(ProtoError::Closed("bytes stream is already closed".into()));
            }
        }
        let welcome = self.state.welcome();
        let bytes_received = self.state.bytes_received();
        let prev = std::mem::replace(
            &mut self.state,
            BytesStreamState::Closed {
                welcome,
                bytes_received,
                clean: false,
            },
        );
        self.state = match prev {
            BytesStreamState::Open {
                ws,
                welcome,
                bytes_received,
            } => BytesStreamState::WriteHalfClosed {
                ws,
                welcome,
                bytes_received,
            },
            BytesStreamState::ReadHalfClosed {
                ws,
                welcome,
                bytes_received,
            } => BytesStreamState::BothHalfClosed {
                ws,
                welcome,
                bytes_received,
            },
            other => other,
        };
        Ok(())
    }

    /// Waits for the server to close this `rex.data.bytes.v1` stream after `half_close()`,
    /// answering WebSocket pings along the way.
    ///
    /// Strictly returns `Ok(())` **only** when the server sends an explicit WebSocket `Close(1000)`
    /// frame (abrupt socket EOF `None` and `Close(None)` return `Err(ProtoError::Closed)`).
    pub async fn wait_for_server_close(&mut self) -> Result<(), ProtoError> {
        loop {
            let msg = match &mut self.state {
                BytesStreamState::Closed { clean: true, .. } => return Ok(()),
                BytesStreamState::Closed { clean: false, .. } => {
                    return Err(ProtoError::Closed("bytes stream closed abnormally".into()));
                }
                BytesStreamState::Open { ws, .. }
                | BytesStreamState::WriteHalfClosed { ws, .. }
                | BytesStreamState::ReadHalfClosed { ws, .. }
                | BytesStreamState::BothHalfClosed { ws, .. } => ws.next_message().await,
            };

            match msg {
                Some(Ok(Message::Ping(payload))) => {
                    let send_res = match &mut self.state {
                        BytesStreamState::Open { ws, .. }
                        | BytesStreamState::WriteHalfClosed { ws, .. }
                        | BytesStreamState::ReadHalfClosed { ws, .. }
                        | BytesStreamState::BothHalfClosed { ws, .. } => {
                            ws.send_message(Message::Pong(payload)).await
                        }
                        BytesStreamState::Closed { .. } => Ok(()),
                    };
                    if let Err(err) = send_res {
                        self.mark_closed(false);
                        return Err(err);
                    }
                }
                Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(Some(cf)))) => {
                    let code = u16::from(cf.code);
                    if code == 1000 {
                        self.mark_closed(true);
                        return Ok(());
                    }
                    let reason = cf.reason.to_string();
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(format!(
                        "bytes stream rejected by server ({code}): {reason}"
                    )));
                }
                Some(Ok(Message::Close(None))) => {
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(
                        "bytes stream closed without status code".into(),
                    ));
                }
                Some(Ok(_)) => continue,
                Some(Err(err)) => {
                    self.mark_closed(false);
                    return Err(ProtoError::Transport(err.to_string()));
                }
                None => {
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(
                        "bytes stream ended abruptly before server close 1000".into(),
                    ));
                }
            }
        }
    }

    /// Receive the next binary chunk, returning `Ok(None)` **only** on an explicit zero-length
    /// half-close EOF frame or an explicit WebSocket `Close(1000)` frame.
    ///
    /// Abrupt socket EOF (`None`) or `Close(None)` prior to clean EOF returns `Err(ProtoError::Closed)`
    /// so truncated transfers can never be mistaken for complete downloads.
    pub async fn recv_chunk(&mut self) -> Result<Option<Bytes>, ProtoError> {
        loop {
            let msg = match &mut self.state {
                BytesStreamState::ReadHalfClosed { .. }
                | BytesStreamState::BothHalfClosed { .. }
                | BytesStreamState::Closed { clean: true, .. } => return Ok(None),
                BytesStreamState::Closed { clean: false, .. } => {
                    return Err(ProtoError::Closed(
                        "bytes stream already closed abnormally".into(),
                    ));
                }
                BytesStreamState::Open { ws, .. }
                | BytesStreamState::WriteHalfClosed { ws, .. } => ws.next_message().await,
            };

            match msg {
                Some(Ok(Message::Binary(data))) => {
                    if data.is_empty() {
                        // Explicit server-to-client half-close EOF!
                        let welcome = self.state.welcome();
                        let bytes_received = self.state.bytes_received();
                        let prev = std::mem::replace(
                            &mut self.state,
                            BytesStreamState::Closed {
                                welcome,
                                bytes_received,
                                clean: true,
                            },
                        );
                        self.state = match prev {
                            BytesStreamState::Open {
                                ws,
                                welcome,
                                bytes_received,
                            } => BytesStreamState::ReadHalfClosed {
                                ws,
                                welcome,
                                bytes_received,
                            },
                            BytesStreamState::WriteHalfClosed {
                                ws,
                                welcome,
                                bytes_received,
                            } => BytesStreamState::BothHalfClosed {
                                ws,
                                welcome,
                                bytes_received,
                            },
                            other => other,
                        };
                        return Ok(None);
                    }
                    let delta = u64::try_from(data.len()).unwrap_or(u64::MAX);
                    if let BytesStreamState::Open { bytes_received, .. }
                    | BytesStreamState::WriteHalfClosed { bytes_received, .. } = &mut self.state
                    {
                        *bytes_received = bytes_received.saturating_add(delta);
                    }
                    return Ok(Some(data));
                }
                Some(Ok(Message::Ping(payload))) => {
                    let send_res = match &mut self.state {
                        BytesStreamState::Open { ws, .. }
                        | BytesStreamState::WriteHalfClosed { ws, .. } => {
                            ws.send_message(Message::Pong(payload)).await
                        }
                        _ => Ok(()),
                    };
                    if let Err(err) = send_res {
                        self.mark_closed(false);
                        return Err(err);
                    }
                }
                Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(Some(cf)))) => {
                    let code = u16::from(cf.code);
                    if code == 1000 {
                        self.mark_closed(true);
                        return Ok(None);
                    }
                    let reason = cf.reason.to_string();
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(format!(
                        "bytes stream closed abnormally ({code}): {reason}"
                    )));
                }
                Some(Ok(Message::Close(None))) => {
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(
                        "bytes stream closed without status code".into(),
                    ));
                }
                Some(Ok(_)) => continue,
                Some(Err(err)) => {
                    self.mark_closed(false);
                    return Err(ProtoError::Transport(err.to_string()));
                }
                None => {
                    self.mark_closed(false);
                    return Err(ProtoError::Closed(
                        "bytes stream disconnected abruptly before EOF".into(),
                    ));
                }
            }
        }
    }

    /// Wrap an already-handshaken WebSocket stream (used by tests).
    pub fn from_raw_for_test(ws: RexWsStream, welcome: DataWelcome) -> Self {
        Self {
            state: BytesStreamState::Open {
                ws,
                welcome,
                bytes_received: 0,
            },
        }
    }

    /// Cleanly terminate the stream with WebSocket status `1000`.
    pub async fn close_clean(&mut self) -> Result<(), ProtoError> {
        self.close_with_frame(
            CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            },
            true,
        )
        .await
    }

    /// Abort the `rex.data.bytes.v1` stream with a non-1000 (`1011 Error`) close frame so the
    /// peer never mistakes a truncated/aborted upload or download for a clean EOF.
    pub async fn close_abort(&mut self, reason: &str) -> Result<(), ProtoError> {
        // RFC 6455 close reason payloads must be <= 123 bytes (UTF-8 boundary safe).
        let mut end = reason.len().min(120);
        while end > 0 && !reason.is_char_boundary(end) {
            end -= 1;
        }
        self.close_with_frame(
            CloseFrame {
                code: CloseCode::Error,
                reason: reason[..end].to_string().into(),
            },
            false,
        )
        .await
    }

    async fn close_with_frame(&mut self, frame: CloseFrame, clean: bool) -> Result<(), ProtoError> {
        let welcome = self.state.welcome();
        let bytes_received = self.state.bytes_received();
        let prev = std::mem::replace(
            &mut self.state,
            BytesStreamState::Closed {
                welcome,
                bytes_received,
                clean,
            },
        );
        let ws = match prev {
            BytesStreamState::Open { ws, .. }
            | BytesStreamState::WriteHalfClosed { ws, .. }
            | BytesStreamState::ReadHalfClosed { ws, .. }
            | BytesStreamState::BothHalfClosed { ws, .. } => Some(ws),
            BytesStreamState::Closed { .. } => None,
        };
        if let Some(mut ws) = ws {
            ws.close(Some(frame)).await?;
        }
        Ok(())
    }

    /// Relays full-duplex bytes between this `rex.data.bytes.v1` stream and an arbitrary
    /// `AsyncRead + AsyncWrite` stream (such as a local `TcpStream` or `DuplexStream`),
    /// propagating half-close EOFs in both directions and handling WebSocket pings on a
    /// non-blocking control lane (`BytesBridgeIo.tla`).
    pub async fn bridge_io<S>(
        self,
        io: S,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), ProtoError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum DuplexPhase {
            BothOpen,
            LocalHalfClosed,
            ServerHalfClosed,
            DrainingClose,
        }

        let (mut ws_sink, mut ws_stream) = match self.state {
            BytesStreamState::Open { ws, .. } => ws.split(),
            BytesStreamState::WriteHalfClosed { .. }
            | BytesStreamState::ReadHalfClosed { .. }
            | BytesStreamState::BothHalfClosed { .. } => {
                return Err(ProtoError::Protocol(
                    "bridge_io requires an Open BytesDataStream".into(),
                ));
            }
            BytesStreamState::Closed { .. } => {
                return Err(ProtoError::Closed("bytes stream is already closed".into()));
            }
        };

        #[derive(Debug)]
        enum WriterCtrl {
            Pong(Bytes),
            CloseImmediate(CloseFrame),
            CloseAfterDrain(CloseFrame),
        }

        let (mut io_read, mut io_write) = tokio::io::split(io);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::channel::<Bytes>(64);
        // Unbounded priority control lane for Pong & Close frames so keepalive responses NEVER
        // deadlock behind a full bounded data queue, while CloseAfterDrain preserves data order.
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<WriterCtrl>();

        let mut writer_task = tokio::spawn(async move {
            let mut writer_res: Result<(), ProtoError> = Ok(());
            let mut pending_drain_close: Option<CloseFrame> = None;
            loop {
                tokio::select! {
                    biased;
                    ctrl = ctrl_rx.recv() => {
                        match ctrl {
                            Some(WriterCtrl::Pong(payload)) => {
                                if let Err(err) = ws_sink.send_message(Message::Pong(payload)).await {
                                    writer_res = Err(err);
                                    break;
                                }
                            }
                            Some(WriterCtrl::CloseImmediate(cf)) => {
                                if let Err(err) = ws_sink.send_message(Message::Close(Some(cf))).await {
                                    writer_res = Err(err);
                                }
                                break;
                            }
                            Some(WriterCtrl::CloseAfterDrain(cf)) => {
                                pending_drain_close = Some(cf);
                            }
                            None => {
                                while let Ok(chunk) = data_rx.try_recv() {
                                    if let Err(err) = ws_sink.send_message(Message::Binary(chunk)).await {
                                        writer_res = Err(err);
                                        break;
                                    }
                                }
                                if writer_res.is_ok()
                                    && let Some(cf) = pending_drain_close.take()
                                    && let Err(err) = ws_sink.send_message(Message::Close(Some(cf))).await
                                {
                                    writer_res = Err(err);
                                }
                                break;
                            }
                        }
                    }
                    data = data_rx.recv() => {
                        match data {
                            Some(chunk) => {
                                if let Err(err) = ws_sink.send_message(Message::Binary(chunk)).await {
                                    writer_res = Err(err);
                                    break;
                                }
                            }
                            None => {
                                while let Ok(ctrl) = ctrl_rx.try_recv() {
                                    match ctrl {
                                        WriterCtrl::Pong(p) => {
                                            let _ = ws_sink.send_message(Message::Pong(p)).await;
                                        }
                                        WriterCtrl::CloseImmediate(cf) | WriterCtrl::CloseAfterDrain(cf) => {
                                            pending_drain_close = Some(cf);
                                        }
                                    }
                                }
                                if let Some(cf) = pending_drain_close.take()
                                    && let Err(err) = ws_sink.send_message(Message::Close(Some(cf))).await
                                {
                                    writer_res = Err(err);
                                }
                                break;
                            }
                        }
                    }
                }
            }
            let _ = ws_sink.close().await;
            writer_res
        });

        let mut buf = vec![0u8; 32 * 1024];
        let mut phase = DuplexPhase::BothOpen;
        let mut outcome: Result<(), ProtoError> = Ok(());
        let mut cancelled = false;
        let mut send_permit: Option<tokio::sync::mpsc::OwnedPermit<Bytes>> = None;

        // Check pre-cancelled watch state BEFORE entering loop so an already-true signal never hangs.
        if *cancel.borrow() {
            cancelled = true;
            let _ = ctrl_tx.send(WriterCtrl::CloseImmediate(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }));
        }

        while !cancelled {
            if phase == DuplexPhase::DrainingClose {
                let _ = ctrl_tx.send(WriterCtrl::CloseAfterDrain(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                }));
                break;
            }

            let read_local_open =
                matches!(phase, DuplexPhase::BothOpen | DuplexPhase::ServerHalfClosed);
            let need_permit = read_local_open && send_permit.is_none();
            let can_read_local = read_local_open && send_permit.is_some();

            tokio::select! {
                biased;
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        cancelled = true;
                        let _ = ctrl_tx.send(WriterCtrl::CloseImmediate(CloseFrame {
                            code: CloseCode::Normal,
                            reason: "".into(),
                        }));
                        break;
                    }
                }
                ws_msg = ws_stream.next_message() => {
                    match ws_msg {
                        Some(Ok(Message::Binary(data))) => {
                            if data.is_empty() {
                                match phase {
                                    DuplexPhase::BothOpen => {
                                        phase = DuplexPhase::ServerHalfClosed;
                                        let _ = io_write.shutdown().await;
                                    }
                                    DuplexPhase::LocalHalfClosed => {
                                        phase = DuplexPhase::DrainingClose;
                                        let _ = io_write.shutdown().await;
                                    }
                                    DuplexPhase::ServerHalfClosed | DuplexPhase::DrainingClose => {
                                        // Duplicate empty EOF frame; already shut down.
                                    }
                                }
                            } else if matches!(phase, DuplexPhase::ServerHalfClosed | DuplexPhase::DrainingClose) {
                                // Never write to io_write after it was shut down on server half-close.
                                outcome = Err(ProtoError::Protocol(
                                    "received binary data after server half-close".into(),
                                ));
                                break;
                            } else if let Err(err) = io_write.write_all(&data).await {
                                outcome = Err(ProtoError::Transport(err.to_string()));
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            // Non-blocking priority control lane prevents full-duplex ping deadlock!
                            let _ = ctrl_tx.send(WriterCtrl::Pong(payload));
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(Some(cf)))) => {
                            let code = u16::from(cf.code);
                            let _ = io_write.shutdown().await;
                            if code != 1000 {
                                outcome = Err(ProtoError::Closed(format!(
                                    "bytes stream closed abnormally ({code}): {}",
                                    cf.reason
                                )));
                            }
                            break;
                        }
                        Some(Ok(Message::Close(None))) => {
                            let _ = io_write.shutdown().await;
                            outcome = Err(ProtoError::Closed(
                                "bytes stream closed without status code".into(),
                            ));
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            let _ = io_write.shutdown().await;
                            outcome = Err(ProtoError::Transport(err.to_string()));
                            break;
                        }
                        None => {
                            let _ = io_write.shutdown().await;
                            if phase != DuplexPhase::DrainingClose {
                                outcome = Err(ProtoError::Closed(
                                    "bytes stream disconnected abruptly before clean close".into(),
                                ));
                            }
                            break;
                        }
                    }
                }
                // Reserve bounded data_tx capacity INSIDE select! so a full data queue NEVER
                // blocks WS Ping handling or cancel notifications (`BytesBridgeIo.tla`:
                // `NoPingBackpressureDeadlock` & `CancelEventuallyExits`).
                permit_res = data_tx.clone().reserve_owned(), if need_permit => {
                    match permit_res {
                        Ok(permit) => {
                            send_permit = Some(permit);
                        }
                        Err(_) => {
                            outcome = Err(ProtoError::Closed("data writer closed".into()));
                            break;
                        }
                    }
                }
                read_res = io_read.read(&mut buf), if can_read_local => {
                    let Some(permit) = send_permit.take() else {
                        continue;
                    };
                    match read_res {
                        Ok(0) => {
                            phase = match phase {
                                DuplexPhase::BothOpen => DuplexPhase::LocalHalfClosed,
                                DuplexPhase::ServerHalfClosed => DuplexPhase::DrainingClose,
                                other => other,
                            };
                            permit.send(Bytes::new());
                        }
                        Ok(n) => {
                            let chunk = Bytes::copy_from_slice(&buf[..n]);
                            permit.send(chunk);
                        }
                        Err(err) => {
                            drop(permit);
                            outcome = Err(ProtoError::Transport(err.to_string()));
                            break;
                        }
                    }
                }
            }
        }

        // Release any unused permit before closing `data_tx` so `writer_task` sees `data_rx` close.
        drop(send_permit);
        drop(data_tx);
        drop(ctrl_tx);

        if cancelled {
            // Give writer_task a bounded window to flush CloseImmediate; if the remote TCP window
            // is completely stalled, abort so cancellation always exits promptly.
            if tokio::time::timeout(Duration::from_millis(250), &mut writer_task)
                .await
                .is_err()
            {
                writer_task.abort();
                let _ = writer_task.await;
            }
            return Ok(());
        }

        let writer_res = writer_task
            .await
            .map_err(|err| ProtoError::Transport(format!("data writer task failed: {err}")))?;
        outcome?;
        writer_res
    }
}

async fn recv_data_handshake(ws: &mut RexWsStream) -> Result<DataWelcome, ProtoError> {
    tokio::time::timeout(DATA_HANDSHAKE_TIMEOUT, async {
        loop {
            match ws.next_message().await {
                Some(Ok(Message::Binary(data))) => return decode_server_handshake(&data),
                Some(Ok(Message::Ping(p))) => {
                    ws.send_message(Message::Pong(p)).await?;
                }
                Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(cf))) => {
                    return Err(ProtoError::Closed(format!(
                        "data WS closed during handshake: {cf:?}"
                    )));
                }
                Some(Ok(other)) => {
                    return Err(ProtoError::Protocol(format!(
                        "unexpected non-binary frame during data handshake: {other:?}"
                    )));
                }
                Some(Err(err)) => return Err(ProtoError::Transport(err.to_string())),
                None => {
                    return Err(ProtoError::Closed("data WS EOF during handshake".into()));
                }
            }
        }
    })
    .await
    .map_err(|_| ProtoError::Timeout("timed out waiting for data WELCOME".into()))?
}

// ============================================================================
// Zero-Dependency RFC 4648 Unpadded Base64url Codec
// ============================================================================

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_base64url(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[(n & 0x3f) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

fn decode_base64url(input: &str) -> Result<Vec<u8>, ProtoError> {
    let trimmed = input.trim_end_matches('=');
    let bytes = trimmed.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(ProtoError::Protocol("invalid base64url length".into()));
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut val = 0u32;
    let mut bits = 0u8;
    for &b in bytes {
        let sextet = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => {
                return Err(ProtoError::Protocol(format!(
                    "invalid base64url character 0x{b:02x}"
                )));
            }
        };
        val = (val << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((val >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Helper struct for testing serialization of rex1 control payloads.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg(test)]
struct TestResizePayload {
    #[serde(rename = "type")]
    msg_type: &'static str,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    owner: Option<&'static str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_handshake_frame_layouts_are_byte_exact() {
        let ticket = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let encoded_ticket = encode_ticket_16(&ticket);
        assert_eq!(encoded_ticket.len(), 22);
        assert_eq!(decode_ticket_16(&encoded_ticket).unwrap(), ticket);

        // HELLO: 17 bytes = [0x01][16-byte ticket]
        let hello = encode_hello(ticket);
        assert_eq!(hello.len(), 17);
        assert_eq!(hello[0], 0x01);
        assert_eq!(&hello[1..17], &ticket);

        // RESUME: 25 bytes = [0x02][16-byte token][u64 LE bytes_received]
        let tok = DataReconnectToken::from_bytes(ticket);
        assert!(!format!("{tok:?}").contains("0x11"));
        let resume = encode_resume(tok, 0x0102_0304_0506_0708);
        assert_eq!(resume.len(), 25);
        assert_eq!(resume[0], 0x02);
        assert_eq!(&resume[1..17], &ticket);
        assert_eq!(
            &resume[17..25],
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );

        // WELCOME: 32 bytes = [0x81][16-byte token][0,0,0][u32 LE ttl][u64 LE nonce]
        let mut welcome_raw = [0u8; 32];
        welcome_raw[0] = 0x81;
        welcome_raw[1..17].copy_from_slice(&ticket);
        welcome_raw[20..24].copy_from_slice(&60_000u32.to_le_bytes());
        welcome_raw[24..32].copy_from_slice(&0xdead_beef_cafe_babe_u64.to_le_bytes());
        let welcome = decode_server_handshake(&welcome_raw).unwrap();
        assert_eq!(welcome.reconnect_token.expose_bytes(), ticket);
        assert_eq!(welcome.resume_ttl_ms, 60_000);
        assert_eq!(welcome.channel_nonce, 0xdead_beef_cafe_babe);

        // Zero nonce must be rejected
        let mut zero_nonce = welcome_raw;
        zero_nonce[24..32].fill(0);
        assert!(decode_server_handshake(&zero_nonce).is_err());

        // REJECT: 2 bytes = [0x82][reason]
        for (byte, expected) in [
            (0x01, DataRejectReason::InvalidOrExpiredTicket),
            (0x02, DataRejectReason::DuplicateStream),
            (0x03, DataRejectReason::StreamUnavailableOrCountTooLow),
            (0x04, DataRejectReason::LimitExceeded),
            (0x05, DataRejectReason::MalformedOrCountTooHigh),
            (0x06, DataRejectReason::ServerError),
            (0x07, DataRejectReason::SubprotocolMismatch),
            (0xfe, DataRejectReason::Unknown(0xfe)),
        ] {
            match decode_server_handshake(&[0x82, byte]) {
                Err(ProtoError::DataRejected(r)) => assert_eq!(r, expected),
                other => panic!("unexpected result: {other:?}"),
            }
        }
    }

    #[test]
    fn close_code_classifier_matches_spec() {
        assert_eq!(classify_data_close(1000, ""), DataCloseAction::StreamEnded);
        assert_eq!(
            classify_data_close(4000, "block closed"),
            DataCloseAction::BlockClosed
        );
        assert!(matches!(
            classify_data_close(1001, "keepalive timeout"),
            DataCloseAction::Resume { .. }
        ));
        assert_eq!(
            classify_data_close(1001, "data provider canceled"),
            DataCloseAction::ProviderCanceled
        );
        assert_eq!(
            classify_data_close(1013, "data reconnect required"),
            DataCloseAction::ReconnectFreshSnapshot
        );
        assert_eq!(
            classify_data_close(1008, "data provider unavailable"),
            DataCloseAction::ProviderUnavailable
        );
        assert_eq!(
            classify_data_close(1011, "data provider failed"),
            DataCloseAction::ProviderFailed
        );
    }

    #[test]
    fn rex1_apc_framer_handles_arbitrary_chunk_boundaries_and_rejects_spoofs() {
        let nonce = 123_456_789_012_345_u64;
        let resize_json = serde_json::to_string(&TestResizePayload {
            msg_type: "resize",
            cols: 98,
            rows: 32,
            cell_width_px: 8,
            cell_height_px: 16,
            owner: None,
        })
        .unwrap();

        let kitty_img = b"\x1b_Gf=100,t=d;iVBORw0KGgo=\x1b\\";
        let valid_resize = format!("\x1b_rex1;{nonce};{resize_json}\x1b\\");
        let spoofed_exit = "\x1b_rex1;999999;{\"type\":\"child_exited\",\"exit_code\":42}\x1b\\";
        let valid_theme = format!(
            "\x1b_rex1;{nonce};{{\"type\":\"theme\",\"foreground\":\"#ffffff\",\"background\":\"#121212\",\"scheme\":\"dark\"}}\x1b\\"
        );

        let mut stream = Vec::new();
        stream.extend_from_slice(b"hello ");
        stream.extend_from_slice(kitty_img);
        stream.extend_from_slice(valid_resize.as_bytes());
        stream.extend_from_slice(b"world");
        stream.extend_from_slice(spoofed_exit.as_bytes());
        stream.extend_from_slice(valid_theme.as_bytes());
        stream.extend_from_slice(b"!");

        // Test every chunk size from 1 byte (worst-case split) through full buffer.
        for chunk_size in [1usize, 2, 3, 5, 7, 13, 64, stream.len()] {
            let mut framer = RexApcFramer::new(nonce);
            let mut vt_collected = Vec::new();
            let mut controls = Vec::new();

            for chunk in stream.chunks(chunk_size) {
                for item in framer.feed(chunk) {
                    match item {
                        FramedChunk::VtBytes(b) => vt_collected.extend_from_slice(&b),
                        FramedChunk::Control(c) => controls.push(c),
                    }
                }
            }
            for item in framer.finish() {
                if let FramedChunk::VtBytes(b) = item {
                    vt_collected.extend_from_slice(&b);
                }
            }

            // Kitty Graphics APC and plain text must pass through untouched!
            let mut expected_vt = Vec::new();
            expected_vt.extend_from_slice(b"hello ");
            expected_vt.extend_from_slice(kitty_img);
            expected_vt.extend_from_slice(b"world!");
            assert_eq!(vt_collected, expected_vt, "chunk_size={chunk_size}");

            // Only the two nonce-authenticated control messages should appear!
            assert_eq!(controls.len(), 2, "chunk_size={chunk_size}");
            assert_eq!(
                controls[0],
                RexControlMessage::Resize {
                    cols: 98,
                    rows: 32,
                    cell_width_px: 8,
                    cell_height_px: 16,
                    owner: None,
                }
            );
            assert_eq!(
                controls[1],
                RexControlMessage::Theme {
                    foreground: Some("#ffffff".into()),
                    background: Some("#121212".into()),
                    cursor: None,
                    palette: vec![],
                    scheme: Some(ThemeScheme::Dark),
                }
            );
            assert_eq!(framer.spoofed_apc_count(), 1, "chunk_size={chunk_size}");
        }
    }

    #[tokio::test]
    async fn bytes_data_stream_bridge_io_full_duplex_and_half_close() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (ws_client_io, ws_server_io) = tokio::io::duplex(64 * 1024);
        let ws_client =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_client_io, Role::Client, None)
                .await;
        let mut ws_server =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_server_io, Role::Server, None)
                .await;

        let welcome = DataWelcome {
            reconnect_token: DataReconnectToken([7u8; 16]),
            resume_ttl_ms: 60_000,
            channel_nonce: 42,
        };
        let stream =
            BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_client), welcome);

        let (local_peer, mut test_peer) = tokio::io::duplex(64 * 1024);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

        let bridge_handle = tokio::spawn(stream.bridge_io(local_peer, cancel_rx));

        // Send from local peer -> WS server, and concurrently from WS server -> local peer.
        test_peer
            .write_all(b"GET / HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        test_peer.shutdown().await.unwrap();

        let msg1 = ws_server.next().await.unwrap().unwrap();
        assert_eq!(
            msg1,
            Message::Binary(Bytes::from_static(b"GET / HTTP/1.1\r\n\r\n"))
        );

        // Local shutdown should have sent zero-length binary half-close frame.
        let msg2 = ws_server.next().await.unwrap().unwrap();
        assert_eq!(msg2, Message::Binary(Bytes::new()));

        // Server responds with payload + half-close + close 1000.
        ws_server
            .send(Message::Binary(Bytes::from_static(
                b"HTTP/1.1 200 OK\r\n\r\nok",
            )))
            .await
            .unwrap();
        ws_server.send(Message::Binary(Bytes::new())).await.unwrap();
        ws_server
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }))
            .await
            .unwrap();

        let mut resp = Vec::new();
        test_peer.read_to_end(&mut resp).await.unwrap();
        assert_eq!(resp, b"HTTP/1.1 200 OK\r\n\r\nok");

        bridge_handle.await.unwrap().unwrap();
    }
}
