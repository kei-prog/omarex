//! Streaming progressive `GHOSTSNP` v1 snapshot decoder (`snapshot.h`).
//!
//! Decodes incoming `/api/data` chunks incrementally:
//! 1. Validates the 10-byte `"GHOSTSNP"` v1 envelope and frames CRC-protected records in `O(1)`.
//!    A malformed `FINISH` record arriving before `READY` immediately poisons the decoder
//!    rather than stalling forever.
//! 2. Returns `SnapshotFeedStatus::Ready(Terminal)` immediately when the `READY` record
//!    arrives (<5ms first paint!), with `COMPRESS_HISTORY = true` and `KITTY_IMAGE_STORAGE_LIMIT`
//!    configured before decode. If terminal setup fails after C `ready()` succeeds, the C
//!    decoder handle is freed BEFORE the raw terminal handle (`snapshot.h:616-620`) and the
//!    decoder transitions to `Poisoned`.
//! 3. Loads older scrollback pages and Kitty image pixels in bounded time slices via
//!    [`SnapshotDecoder::step_background`] while the UI thread renders concurrently.
//! 4. Preserves all trailing post-`FINISH` bytes (Rex `rex1;` APCs + live VT stream) verbatim,
//!    immediately releasing the C decoder and terminal `Arc` once `Finished`.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::{Terminal, TerminalConfig, TerminalInner, VtError, ffi, init_sys};

const GHOSTSNP_MAGIC: &[u8; 8] = b"GHOSTSNP";
const ENVELOPE_LEN: usize = 10;
const RECORD_HEADER_LEN: usize = 10;

const RECORD_TAG_HISTORY: u16 = 4;
const RECORD_TAG_READY: u16 = 5;
const RECORD_TAG_FINISH: u16 = 6;

/// Result returned by [`SnapshotDecoder::feed`].
pub enum SnapshotFeedStatus {
    /// Still accumulating the prefix before the `READY` marker.
    NeedMoreData,
    /// `READY` record decoded! The returned [`Terminal`] is immediately renderable.
    /// Continue feeding remaining snapshot bytes and calling [`SnapshotDecoder::step_background`].
    Ready(Terminal),
    /// Decoder was already past `READY`; newly fed bytes are queued for `step_background()`
    /// (or trailing live VT bytes if `FINISH` was already reached).
    Buffered,
}

/// Result returned by [`SnapshotDecoder::step_background`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundStep {
    /// Waiting on more network bytes from `/api/data` before the next complete record can be read.
    NeedMoreData,
    /// Decoded one or more history pages / Kitty image payloads within the time budget.
    Progress {
        pages_decoded: usize,
        rows_prepended: usize,
        images_decoded: usize,
        image_bytes: usize,
        more_buffered: bool,
    },
    /// Reached `FINISH`: snapshot decode is 100% complete!
    ///
    /// `consumed_bytes` is the exact `GHOSTSNP` byte count (`SOURCE_OFFSET`).
    /// `trailing_bytes` holds any bytes already fed after `FINISH` (e.g. Rex `rex1;` APCs)
    /// that must be fed immediately to `terminal.write(&trailing_bytes)`.
    Finished {
        consumed_bytes: usize,
        trailing_bytes: Vec<u8>,
        pages_decoded: usize,
        rows_prepended: usize,
        images_decoded: usize,
        image_bytes: usize,
    },
}

/// Pinned byte buffer backing the `GhosttyReader` callback.
///
/// Enforces the invariant `read_pos <= read_limit <= buf.len()`.
struct StreamCursor {
    buf: Vec<u8>,
    read_pos: usize,
    /// Hard read limit for the active FFI call (`ready()` stops at `ready_end`, `next()` at
    /// `finish_end` or `scan_pos`).
    read_limit: usize,
}

impl StreamCursor {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64 * 1024),
            read_pos: 0,
            read_limit: 0,
        }
    }

    fn extend(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    fn set_read_limit(&mut self, limit: usize) {
        self.read_limit = limit.clamp(self.read_pos, self.buf.len());
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    fn read_pos(&self) -> usize {
        self.read_pos
    }

    fn trailing_from(&self, offset: usize) -> Vec<u8> {
        if offset < self.buf.len() {
            self.buf[offset..].to_vec()
        } else {
            Vec::new()
        }
    }
}

unsafe extern "C" fn cursor_read_cb(
    userdata: *mut c_void,
    buffer: *mut u8,
    capacity: usize,
    out_read: *mut usize,
) -> bool {
    if userdata.is_null() || buffer.is_null() || out_read.is_null() {
        return false;
    }
    // SAFETY: `userdata` is a heap-allocated `StreamCursor` owned by `LiveDecoder` that
    // is freed strictly AFTER `ghostty_snapshot_decoder_free`.
    let cursor = unsafe { &mut *userdata.cast::<StreamCursor>() };
    let effective_limit = cursor.read_limit.min(cursor.buf.len());
    let available = effective_limit.saturating_sub(cursor.read_pos);
    let to_copy = available.min(capacity);
    if to_copy > 0 {
        // SAFETY: `cursor.read_pos + to_copy <= cursor.buf.len()` and `buffer` has `capacity`.
        unsafe {
            ptr::copy_nonoverlapping(cursor.buf.as_ptr().add(cursor.read_pos), buffer, to_copy);
        }
        cursor.read_pos += to_copy;
    }
    // SAFETY: `out_read` is verified non-null above.
    unsafe {
        *out_read = to_copy;
    }
    true
}

/// Owns the C `GhosttySnapshotDecoder` and its backing `StreamCursor`, guaranteeing in `Drop`
/// that `ghostty_snapshot_decoder_free` runs strictly BEFORE `StreamCursor` is deallocated.
struct LiveDecoder {
    raw: NonNull<ffi::GhosttySnapshotDecoderImpl>,
    cursor: *mut StreamCursor,
}

// SAFETY: `LiveDecoder` owns both `raw` and `cursor` exclusively.
unsafe impl Send for LiveDecoder {}

impl LiveDecoder {
    fn new(config: &TerminalConfig) -> Result<Self, VtError> {
        let cursor = Box::into_raw(Box::new(StreamCursor::new()));
        let reader = ffi::GhosttyReader {
            read: cursor_read_cb,
            userdata: cursor.cast::<c_void>(),
        };

        let mut raw: ffi::GhosttySnapshotDecoder = ptr::null_mut();
        // SAFETY: `cursor` is heap-allocated and stays at a stable address until `Drop`.
        let rc = unsafe { ffi::ghostty_snapshot_decoder_new(ptr::null(), &raw mut raw, reader) };
        if rc != ffi::GHOSTTY_SUCCESS {
            // SAFETY: Decoder was not created; free `cursor` cleanly.
            unsafe { drop(Box::from_raw(cursor)) };
            return Err(VtError::Ffi(rc));
        }
        let Some(raw_nn) = NonNull::new(raw) else {
            unsafe { drop(Box::from_raw(cursor)) };
            return Err(VtError::Ffi(ffi::GHOSTTY_OUT_OF_MEMORY));
        };

        let dec = Self {
            raw: raw_nn,
            cursor,
        };

        let compress_history = config.compress_history;
        let kitty_limit = config.kitty_image_storage_limit;
        // SAFETY: Options are set before decoding starts (`snapshot.h:147-149`).
        let rc_comp = unsafe {
            ffi::ghostty_snapshot_decoder_set(
                dec.raw.as_ptr(),
                ffi::GHOSTTY_SNAPSHOT_DECODER_OPT_COMPRESS_HISTORY,
                (&raw const compress_history).cast(),
            )
        };
        if rc_comp != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc_comp));
        }
        let rc_kitty = unsafe {
            ffi::ghostty_snapshot_decoder_set(
                dec.raw.as_ptr(),
                ffi::GHOSTTY_SNAPSHOT_DECODER_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                (&raw const kitty_limit).cast(),
            )
        };
        if rc_kitty != ffi::GHOSTTY_SUCCESS {
            return Err(VtError::Ffi(rc_kitty));
        }

        Ok(dec)
    }

    fn cursor(&self) -> &StreamCursor {
        // SAFETY: `self.cursor` is exclusively owned by `self` and valid while `self` is alive.
        // Never held across C callbacks.
        unsafe { &*self.cursor }
    }

    fn cursor_mut(&mut self) -> &mut StreamCursor {
        // SAFETY: Exclusive `&mut self` borrow; never held across C callbacks.
        unsafe { &mut *self.cursor }
    }

    fn query_history_rows_primary(&self) -> Option<u64> {
        let mut rows: u64 = 0;
        // SAFETY: Valid post-READY data query.
        let rc = unsafe {
            ffi::ghostty_snapshot_decoder_get(
                self.raw.as_ptr(),
                ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_HISTORY_ROWS_PRIMARY,
                (&raw mut rows).cast(),
            )
        };
        (rc == ffi::GHOSTTY_SUCCESS).then_some(rows)
    }

    fn query_kitty_pending_bytes_primary(&self) -> Option<u64> {
        let mut bytes: u64 = 0;
        // SAFETY: Valid post-READY data query.
        let rc = unsafe {
            ffi::ghostty_snapshot_decoder_get(
                self.raw.as_ptr(),
                ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_KITTY_PENDING_BYTES_PRIMARY,
                (&raw mut bytes).cast(),
            )
        };
        (rc == ffi::GHOSTTY_SUCCESS).then_some(bytes)
    }
}

impl Drop for LiveDecoder {
    fn drop(&mut self) {
        // SAFETY: Free `GhosttySnapshotDecoder` strictly BEFORE freeing `StreamCursor`.
        unsafe {
            ffi::ghostty_snapshot_decoder_free(self.raw.as_ptr());
            drop(Box::from_raw(self.cursor));
        }
    }
}

/// Framing scanner state before `READY` has been decoded.
///
/// Making `SawFinish` require `ready_end: usize` makes it impossible to represent
/// `FINISH`-before-`READY` without poisoning the decoder.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum PreReadyScan {
    NeedEnvelope,
    Scanning {
        scan_pos: usize,
        ready_end: Option<usize>,
    },
    SawFinish {
        ready_end: usize,
        finish_end: usize,
    },
}

/// Framing scanner state after `READY` has been decoded.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum PostReadyScan {
    Scanning { scan_pos: usize },
    SawFinish { finish_end: usize },
}

/// Explicit FSM state of [`SnapshotDecoder`].
enum DecoderState {
    BeforeReady {
        dec: LiveDecoder,
        config: TerminalConfig,
        scan: PreReadyScan,
    },
    BackgroundHistory {
        // Field drop order is significant: `dec` MUST drop before `terminal` (`snapshot.h:616-620`).
        dec: LiveDecoder,
        terminal: Arc<Mutex<TerminalInner>>,
        scan: PostReadyScan,
    },
    Finished {
        consumed_bytes: usize,
        history_rows_primary: Option<u64>,
        kitty_pending_bytes_primary: Option<u64>,
        trailing: Vec<u8>,
    },
    Poisoned,
}

/// Streaming progressive `GHOSTSNP` decoder with `COMPRESS_HISTORY = true`.
pub struct SnapshotDecoder {
    state: DecoderState,
}

// SAFETY: Every variant of `DecoderState` is `Send`.
unsafe impl Send for SnapshotDecoder {}

impl SnapshotDecoder {
    /// Creates a new streaming `GHOSTSNP` decoder configured with `COMPRESS_HISTORY = true`
    /// and `config.kitty_image_storage_limit`.
    pub fn new(config: TerminalConfig) -> Result<Self, VtError> {
        init_sys();
        let dec = LiveDecoder::new(&config)?;
        Ok(Self {
            state: DecoderState::BeforeReady {
                dec,
                config,
                scan: PreReadyScan::NeedEnvelope,
            },
        })
    }

    /// Feeds the next chunk of raw bytes from `/api/data` into the streaming decoder.
    ///
    /// As soon as the `READY` record arrives, this decodes the renderable active state
    /// immediately and returns `SnapshotFeedStatus::Ready(terminal)`.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<SnapshotFeedStatus, VtError> {
        self.feed_inner(chunk, |raw_term, config| {
            Terminal::configure_raw(raw_term, config)
        })
    }

    /// Testable entry point allowing fault injection on `Terminal::configure_raw` after C
    /// `ghostty_snapshot_decoder_ready` succeeds (verifies `PoisonOnFromRawFail`).
    #[cfg(test)]
    pub(crate) fn feed_with_terminal_builder<F>(
        &mut self,
        chunk: &[u8],
        build_terminal: F,
    ) -> Result<SnapshotFeedStatus, VtError>
    where
        F: FnOnce(ffi::GhosttyTerminal, TerminalConfig) -> Result<Terminal, VtError>,
    {
        self.feed_inner(chunk, build_terminal)
    }

    fn feed_inner<F>(
        &mut self,
        chunk: &[u8],
        build_terminal: F,
    ) -> Result<SnapshotFeedStatus, VtError>
    where
        F: FnOnce(ffi::GhosttyTerminal, TerminalConfig) -> Result<Terminal, VtError>,
    {
        match &mut self.state {
            DecoderState::Poisoned => {
                return Err(VtError::InvalidSnapshot(
                    "decoder is poisoned after prior error",
                ));
            }
            DecoderState::Finished { trailing, .. } => {
                if !chunk.is_empty() {
                    trailing.extend_from_slice(chunk);
                }
                return Ok(SnapshotFeedStatus::Buffered);
            }
            DecoderState::BackgroundHistory { dec, scan, .. } => {
                if !chunk.is_empty() {
                    dec.cursor_mut().extend(chunk);
                    if let Err(err) = advance_post_ready_scanner(dec.cursor().as_slice(), scan) {
                        self.state = DecoderState::Poisoned;
                        return Err(err);
                    }
                }
                return Ok(SnapshotFeedStatus::Buffered);
            }
            DecoderState::BeforeReady { dec, scan, .. } => {
                if !chunk.is_empty() {
                    dec.cursor_mut().extend(chunk);
                    if let Err(err) = advance_pre_ready_scanner(dec.cursor().as_slice(), scan) {
                        self.state = DecoderState::Poisoned;
                        return Err(err);
                    }
                }
                let ready_end = match *scan {
                    PreReadyScan::NeedEnvelope => None,
                    PreReadyScan::Scanning { ready_end, .. } => ready_end,
                    PreReadyScan::SawFinish { ready_end, .. } => Some(ready_end),
                };
                if ready_end.is_none() {
                    return Ok(SnapshotFeedStatus::NeedMoreData);
                }
            }
        }

        // Transition out of `BeforeReady` atomically: if anything fails below, `self.state`
        // remains `Poisoned` and teardown order strictly frees `dec` BEFORE `raw_term`.
        let prev = std::mem::replace(&mut self.state, DecoderState::Poisoned);
        let DecoderState::BeforeReady {
            mut dec,
            config,
            scan,
        } = prev
        else {
            return Err(VtError::InvalidSnapshot("unexpected decoder state"));
        };

        let (ready_end, post_scan) = match scan {
            PreReadyScan::Scanning {
                scan_pos,
                ready_end: Some(re),
            } => (re, PostReadyScan::Scanning { scan_pos }),
            PreReadyScan::SawFinish {
                ready_end,
                finish_end,
            } => (ready_end, PostReadyScan::SawFinish { finish_end }),
            PreReadyScan::NeedEnvelope
            | PreReadyScan::Scanning {
                ready_end: None, ..
            } => {
                return Err(VtError::InvalidSnapshot("missing READY boundary"));
            }
        };

        dec.cursor_mut().set_read_limit(ready_end);
        let mut raw_term: ffi::GhosttyTerminal = ptr::null_mut();
        // SAFETY: `ready_end` guarantees the complete prefix through `READY` is buffered.
        let rc =
            unsafe { ffi::ghostty_snapshot_decoder_ready(dec.raw.as_ptr(), &raw mut raw_term) };
        if rc != ffi::GHOSTTY_SUCCESS {
            // `dec` drops here while `self.state` is already `Poisoned`.
            return Err(VtError::Ffi(rc));
        }

        match build_terminal(raw_term, config) {
            Ok(terminal) => {
                let terminal_arc = Arc::clone(&terminal.inner);
                self.state = DecoderState::BackgroundHistory {
                    dec,
                    terminal: terminal_arc,
                    scan: post_scan,
                };
                Ok(SnapshotFeedStatus::Ready(terminal))
            }
            Err(err) => {
                // SAFETY: Per `snapshot.h:616-620`, free the decoder FIRST while `raw_term` is
                // still alive, THEN free `raw_term`. `self.state` stays `Poisoned`.
                drop(dec);
                if !raw_term.is_null() {
                    unsafe { ffi::ghostty_terminal_free(raw_term) };
                }
                Err(err)
            }
        }
    }

    /// Progressively decodes buffered history pages and Kitty image payloads for up to `budget`.
    ///
    /// Each individual record locks the restored [`Terminal`] briefly and releases it between
    /// records so the UI thread stays responsive at 120–300 Hz.
    pub fn step_background(&mut self, budget: Duration) -> Result<BackgroundStep, VtError> {
        match &mut self.state {
            DecoderState::BeforeReady { .. } => return Ok(BackgroundStep::NeedMoreData),
            DecoderState::Poisoned => {
                return Err(VtError::InvalidSnapshot(
                    "decoder is poisoned after prior error",
                ));
            }
            DecoderState::Finished {
                consumed_bytes,
                trailing,
                ..
            } => {
                let trailing_bytes = std::mem::take(trailing);
                return Ok(BackgroundStep::Finished {
                    consumed_bytes: *consumed_bytes,
                    trailing_bytes,
                    pages_decoded: 0,
                    rows_prepended: 0,
                    images_decoded: 0,
                    image_bytes: 0,
                });
            }
            DecoderState::BackgroundHistory { .. } => {}
        }

        let deadline = Instant::now() + budget;
        let mut pages_decoded = 0usize;
        let mut rows_prepended = 0usize;
        let mut images_decoded = 0usize;
        let mut image_bytes = 0usize;

        loop {
            let DecoderState::BackgroundHistory {
                dec,
                terminal,
                scan,
            } = &mut self.state
            else {
                return Err(VtError::InvalidSnapshot("unexpected decoder state"));
            };

            if !has_safe_next_step(dec.cursor(), *scan) {
                if pages_decoded > 0 || images_decoded > 0 {
                    return Ok(BackgroundStep::Progress {
                        pages_decoded,
                        rows_prepended,
                        images_decoded,
                        image_bytes,
                        more_buffered: false,
                    });
                }
                return Ok(BackgroundStep::NeedMoreData);
            }

            let limit = match *scan {
                PostReadyScan::SawFinish { finish_end } => finish_end,
                PostReadyScan::Scanning { scan_pos } => scan_pos,
            };
            dec.cursor_mut().set_read_limit(limit);

            let rc = {
                // Hold terminal lock strictly for one `next()` step (one page or one image).
                let _guard = terminal.lock();
                // SAFETY: `dec.raw` is in post-READY state and `_guard` serializes mutation.
                unsafe { ffi::ghostty_snapshot_decoder_next(dec.raw.as_ptr()) }
            };

            match rc {
                ffi::GHOSTTY_SUCCESS => {
                    let mut kind: ffi::GhosttySnapshotDecoderProgressKind =
                        ffi::GHOSTTY_SNAPSHOT_DECODER_PROGRESS_KIND_PAGE;
                    // SAFETY: Progress metadata is valid right after `next() == SUCCESS`.
                    let _ = unsafe {
                        ffi::ghostty_snapshot_decoder_get(
                            dec.raw.as_ptr(),
                            ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_PROGRESS_KIND,
                            (&raw mut kind).cast(),
                        )
                    };
                    if kind == ffi::GHOSTTY_SNAPSHOT_DECODER_PROGRESS_KIND_IMAGE {
                        let mut bytes: usize = 0;
                        let _ = unsafe {
                            ffi::ghostty_snapshot_decoder_get(
                                dec.raw.as_ptr(),
                                ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_PROGRESS_IMAGE_BYTES,
                                (&raw mut bytes).cast(),
                            )
                        };
                        images_decoded += 1;
                        image_bytes += bytes;
                    } else {
                        let mut rows: usize = 0;
                        let _ = unsafe {
                            ffi::ghostty_snapshot_decoder_get(
                                dec.raw.as_ptr(),
                                ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_PROGRESS_ROWS,
                                (&raw mut rows).cast(),
                            )
                        };
                        pages_decoded += 1;
                        rows_prepended += rows;
                    }

                    if Instant::now() >= deadline {
                        let more_buffered = has_safe_next_step(dec.cursor(), *scan);
                        return Ok(BackgroundStep::Progress {
                            pages_decoded,
                            rows_prepended,
                            images_decoded,
                            image_bytes,
                            more_buffered,
                        });
                    }
                }
                ffi::GHOSTTY_NO_VALUE => {
                    let mut offset: usize = dec.cursor().read_pos();
                    // SAFETY: `SOURCE_OFFSET` is exact at FINISH (`snapshot.h:285-288`).
                    let _ = unsafe {
                        ffi::ghostty_snapshot_decoder_get(
                            dec.raw.as_ptr(),
                            ffi::GHOSTTY_SNAPSHOT_DECODER_DATA_SOURCE_OFFSET,
                            (&raw mut offset).cast(),
                        )
                    };
                    let history_rows_primary = dec.query_history_rows_primary();
                    let kitty_pending_bytes_primary = dec.query_kitty_pending_bytes_primary();
                    let trailing_bytes = dec.cursor().trailing_from(offset);

                    // Release C decoder + terminal Arc immediately on transition to `Finished`.
                    self.state = DecoderState::Finished {
                        consumed_bytes: offset,
                        history_rows_primary,
                        kitty_pending_bytes_primary,
                        trailing: Vec::new(),
                    };

                    return Ok(BackgroundStep::Finished {
                        consumed_bytes: offset,
                        trailing_bytes,
                        pages_decoded,
                        rows_prepended,
                        images_decoded,
                        image_bytes,
                    });
                }
                other => {
                    self.state = DecoderState::Poisoned;
                    return Err(VtError::Ffi(other));
                }
            }
        }
    }

    /// Convenience one-shot decode of an in-memory `GHOSTSNP` slice (with optional trailing bytes).
    ///
    /// Returns `(Terminal, consumed_snapshot_bytes)`.
    pub fn decode_slice(data: &[u8], config: TerminalConfig) -> Result<(Terminal, usize), VtError> {
        let mut decoder = Self::new(config)?;
        let term = match decoder.feed(data)? {
            SnapshotFeedStatus::Ready(t) => t,
            SnapshotFeedStatus::NeedMoreData => {
                return Err(VtError::InvalidSnapshot("truncated GHOSTSNP before READY"));
            }
            SnapshotFeedStatus::Buffered => {
                return Err(VtError::InvalidSnapshot("unexpected decoder phase"));
            }
        };
        loop {
            match decoder.step_background(Duration::from_secs(10))? {
                BackgroundStep::Finished { consumed_bytes, .. } => {
                    return Ok((term, consumed_bytes));
                }
                BackgroundStep::Progress { .. } => continue,
                BackgroundStep::NeedMoreData => {
                    return Err(VtError::InvalidSnapshot("truncated GHOSTSNP before FINISH"));
                }
            }
        }
    }

    /// Advisory primary screen history row count (available once `READY` has decoded).
    pub fn history_rows_primary(&self) -> Option<u64> {
        match &self.state {
            DecoderState::BackgroundHistory { dec, .. } => dec.query_history_rows_primary(),
            DecoderState::Finished {
                history_rows_primary,
                ..
            } => *history_rows_primary,
            DecoderState::BeforeReady { .. } | DecoderState::Poisoned => None,
        }
    }

    /// Pending Kitty graphics pixel bytes reported at `READY` for the primary screen.
    pub fn kitty_pending_bytes_primary(&self) -> Option<u64> {
        match &self.state {
            DecoderState::BackgroundHistory { dec, .. } => dec.query_kitty_pending_bytes_primary(),
            DecoderState::Finished {
                kitty_pending_bytes_primary,
                ..
            } => *kitty_pending_bytes_primary,
            DecoderState::BeforeReady { .. } | DecoderState::Poisoned => None,
        }
    }

    /// Returns `true` once `FINISH` has been validated.
    pub fn is_finished(&self) -> bool {
        matches!(self.state, DecoderState::Finished { .. })
    }

    /// Returns `true` if the decoder has been poisoned by a fatal framing or FFI error.
    pub fn is_poisoned(&self) -> bool {
        matches!(self.state, DecoderState::Poisoned)
    }

    /// Canonical phase name matching `formal/app/VtSnapshotRenderLifecycle.tla`.
    #[cfg(test)]
    pub(crate) fn phase_name(&self) -> &'static str {
        match &self.state {
            DecoderState::BeforeReady { .. } => "BeforeReady",
            DecoderState::BackgroundHistory { .. } => "BackgroundHistory",
            DecoderState::Finished { .. } => "Finished",
            DecoderState::Poisoned => "Poisoned",
        }
    }

    /// Drains any trailing post-`FINISH` bytes accumulated in the decoder.
    pub fn drain_trailing_bytes(&mut self) -> Vec<u8> {
        match &mut self.state {
            DecoderState::Finished { trailing, .. } => std::mem::take(trailing),
            _ => Vec::new(),
        }
    }
}

/// Incremental O(1)-per-record framing scanner before `READY`.
fn advance_pre_ready_scanner(buf: &[u8], scan: &mut PreReadyScan) -> Result<(), VtError> {
    let (mut scan_pos, mut ready_end) = match *scan {
        PreReadyScan::SawFinish { .. } => return Ok(()),
        PreReadyScan::NeedEnvelope => {
            if buf.len() < ENVELOPE_LEN {
                return Ok(());
            }
            if &buf[..8] != GHOSTSNP_MAGIC {
                return Err(VtError::InvalidSnapshot("bad GHOSTSNP magic"));
            }
            (ENVELOPE_LEN, None)
        }
        PreReadyScan::Scanning {
            scan_pos,
            ready_end,
        } => (scan_pos, ready_end),
    };

    while buf.len().saturating_sub(scan_pos) >= RECORD_HEADER_LEN {
        let hdr = &buf[scan_pos..scan_pos + RECORD_HEADER_LEN];
        let tag = u16::from_le_bytes([hdr[0], hdr[1]]);
        let payload_len = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
        let Some(rec_end) = scan_pos
            .checked_add(RECORD_HEADER_LEN)
            .and_then(|v| v.checked_add(payload_len))
        else {
            return Err(VtError::InvalidSnapshot("record length overflow"));
        };
        if buf.len() < rec_end {
            break;
        }
        scan_pos = rec_end;
        if tag == RECORD_TAG_READY && ready_end.is_none() {
            ready_end = Some(rec_end);
        } else if tag == RECORD_TAG_FINISH {
            let Some(re) = ready_end else {
                return Err(VtError::InvalidSnapshot(
                    "FINISH record encountered before READY",
                ));
            };
            *scan = PreReadyScan::SawFinish {
                ready_end: re,
                finish_end: rec_end,
            };
            return Ok(());
        }
    }

    *scan = PreReadyScan::Scanning {
        scan_pos,
        ready_end,
    };
    Ok(())
}

/// Incremental O(1)-per-record framing scanner after `READY`.
fn advance_post_ready_scanner(buf: &[u8], scan: &mut PostReadyScan) -> Result<(), VtError> {
    let mut scan_pos = match *scan {
        PostReadyScan::SawFinish { .. } => return Ok(()),
        PostReadyScan::Scanning { scan_pos } => scan_pos,
    };

    while buf.len().saturating_sub(scan_pos) >= RECORD_HEADER_LEN {
        let hdr = &buf[scan_pos..scan_pos + RECORD_HEADER_LEN];
        let tag = u16::from_le_bytes([hdr[0], hdr[1]]);
        let payload_len = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
        let Some(rec_end) = scan_pos
            .checked_add(RECORD_HEADER_LEN)
            .and_then(|v| v.checked_add(payload_len))
        else {
            return Err(VtError::InvalidSnapshot("record length overflow"));
        };
        if buf.len() < rec_end {
            break;
        }
        scan_pos = rec_end;
        if tag == RECORD_TAG_FINISH {
            *scan = PostReadyScan::SawFinish {
                finish_end: rec_end,
            };
            return Ok(());
        }
    }

    *scan = PostReadyScan::Scanning { scan_pos };
    Ok(())
}

/// Returns `true` when enough complete records are buffered after `cursor.read_pos` that
/// one call to `ghostty_snapshot_decoder_next()` is guaranteed not to hit premature EOF.
fn has_safe_next_step(cursor: &StreamCursor, scan: PostReadyScan) -> bool {
    let scan_pos = match scan {
        PostReadyScan::SawFinish { .. } => return true,
        PostReadyScan::Scanning { scan_pos } => scan_pos.min(cursor.len()),
    };

    // Walk complete records starting at `cursor.read_pos`:
    // - Skip any leading HISTORY manifest (tag 4), since `next()` consumes HISTORY + its
    //   first PAGE (or next record) together.
    // - Require at least one complete data record PLUS one following complete record (in case
    //   a PAGE is immediately followed by an optional KITTY_IMAGE_PAGE_PLACEMENTS record).
    let buf = cursor.as_slice();
    let mut pos = cursor.read_pos();
    let mut non_manifest_records = 0usize;
    while scan_pos.saturating_sub(pos) >= RECORD_HEADER_LEN {
        let hdr = &buf[pos..pos + RECORD_HEADER_LEN];
        let tag = u16::from_le_bytes([hdr[0], hdr[1]]);
        let payload_len = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
        let Some(next_pos) = pos
            .checked_add(RECORD_HEADER_LEN)
            .and_then(|v| v.checked_add(payload_len))
        else {
            return false;
        };
        if next_pos > scan_pos {
            break;
        }
        pos = next_pos;
        if tag == RECORD_TAG_FINISH {
            return true;
        }
        if tag != RECORD_TAG_HISTORY {
            non_manifest_records += 1;
            if non_manifest_records >= 2 {
                return true;
            }
        }
    }
    false
}
