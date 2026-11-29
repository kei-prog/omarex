//! Native Wayland drag-and-drop receiver (`wl_data_device` / `wl_data_offer`) attached directly
//! to `winit`'s shared `wl_display` and window `wl_surface`.
//!
//! `winit 0.30.x` does not implement `WindowEvent::DroppedFile` or `HoveredFile` on Wayland
//! (and does not bind `wl_data_device_manager`). This module binds `wl_data_device_manager` v3
//! on an isolated `wayland-client` `EventQueue` using `Backend::from_foreign_display`, avoiding
//! any conflict with `winit` or Vulkan WSI (`vkAcquireNextImageKHR`), while supporting:
//! - Local file drops (`text/uri-list`, `application/x-kde-urilist`, `x-special/gnome-copied-files`)
//! - Flatpak / XDG Desktop Portal drops (`application/vnd.portal.filetransfer` via `zbus`)
//! - Direct binary media & document drops from browsers/apps (`image/*`, `video/*`, `audio/*`,
//!   `application/pdf`, `application/zip`) streamed in bounded `64 KiB` chunks to temp files
//! - Plain-text drops (`text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::pipe::{PipeFlags, pipe_with};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

/// Maximum bytes accepted for text/URI-list DnD payloads (`4 MiB`).
const MAX_TEXT_DROP_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes accepted when streaming a direct binary media drop (e.g. browser video/image)
/// to a temporary file (`512 MiB`, streamed in bounded `64 KiB` chunks).
const MAX_BINARY_DROP_BYTES: u64 = 512 * 1024 * 1024;
/// Streaming buffer size (`64 KiB`).
const PIPE_CHUNK_BYTES: usize = 64 * 1024;

static DROP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Decoded payload from a completed Wayland drag-and-drop operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaylandDropPayload {
    /// One or more local filesystem paths (including temp files saved from direct binary drops).
    Files(Vec<PathBuf>),
    /// Dropped UTF-8 plain text (when no file URI or binary media was offered).
    Text(String),
}

/// High-level Wayland DnD lifecycle event delivered to `app.rs`.
#[derive(Debug, Clone, PartialEq)]
pub enum WaylandDndEvent {
    /// Drag entered or moved across our window at surface-local logical coordinates `(x, y)`.
    Hover { x: f32, y: f32, mime: String },
    /// Drag left our window without dropping.
    Leave,
    /// User released the drop at surface-local logical coordinates `(x, y)`.
    Drop {
        x: f32,
        y: f32,
        payload: WaylandDropPayload,
    },
}

/// Registry tracking all spawned `omarex-dnd-read` threads so [`WaylandDndHandle::drop`]
/// can guarantee zero active threads touch `WlDataOffer`/`Connection` after `wl_display` drops.
struct ReaderThreadRegistry {
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl ReaderThreadRegistry {
    fn new() -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
        }
    }

    fn register(&self, handle: JoinHandle<()>) {
        let mut finished = Vec::new();
        {
            let mut guard = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut idx = 0;
            while idx < guard.len() {
                if guard[idx].is_finished() {
                    finished.push(guard.swap_remove(idx));
                } else {
                    idx += 1;
                }
            }
            guard.push(handle);
        }
        for done in finished {
            let _ = done.join();
        }
    }

    fn join_all(&self) {
        loop {
            let batch: Vec<JoinHandle<()>> = {
                let mut guard = self
                    .handles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            if batch.is_empty() {
                break;
            }
            for handle in batch {
                let _ = handle.join();
            }
        }
    }
}

/// Owned handle keeping the native Wayland DnD thread alive until window shutdown.
pub struct WaylandDndHandle {
    shutdown: Arc<AtomicBool>,
    shutdown_tx: OwnedFd,
    current_drag_gen: Arc<AtomicU64>,
    readers: Arc<ReaderThreadRegistry>,
    thread: Option<JoinHandle<()>>,
}

impl WaylandDndHandle {
    /// Attaches a native Wayland `wl_data_device` DnD listener to a `winit` window.
    ///
    /// Returns `None` cleanly on X11 or if the compositor does not advertise
    /// `wl_data_device_manager`.
    pub fn attach<W, F>(window: &W, on_event: F) -> Option<Self>
    where
        W: HasDisplayHandle + HasWindowHandle,
        F: Fn(WaylandDndEvent) + Send + Sync + 'static,
    {
        let display_ptr = match window.display_handle().ok()?.as_raw() {
            RawDisplayHandle::Wayland(h) => h.display.as_ptr(),
            _ => return None,
        };
        let surface_ptr = match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Wayland(h) => h.surface.as_ptr() as usize,
            _ => return None,
        };

        // SAFETY: `display_ptr` comes from `winit`'s live Wayland display and remains valid until
        // after `WaylandDndHandle::drop` joins both `omarex-wl-dnd` AND all `omarex-dnd-read`
        // threads, dropping every `WlDataOffer` and `Connection` before `wl_display` is destroyed.
        let backend = unsafe { Backend::from_foreign_display(display_ptr.cast()) };
        let conn = Connection::from_backend(backend);
        let mut event_queue: EventQueue<DndState> = conn.new_event_queue();
        let qh = event_queue.handle();

        let shutdown = Arc::new(AtomicBool::new(false));
        let current_drag_gen = Arc::new(AtomicU64::new(0));
        let readers = Arc::new(ReaderThreadRegistry::new());
        let callback: Arc<dyn Fn(WaylandDndEvent) + Send + Sync> = Arc::new(on_event);
        let mut state = DndState::new(
            surface_ptr,
            conn.clone(),
            callback,
            Arc::clone(&shutdown),
            Arc::clone(&current_drag_gen),
            Arc::clone(&readers),
        );

        let registry = conn.display().get_registry(&qh, ());
        state.registry = Some(registry);

        // One-time synchronous roundtrip during `resumed()` (before the event loop polls) so
        // `wl_data_device_manager` and existing `wl_seat` globals are bound immediately.
        if let Err(err) = event_queue.roundtrip(&mut state) {
            tracing::warn!(error = %err, "Wayland DnD initial registry roundtrip failed");
            state.cleanup();
            return None;
        }
        if state.data_device_manager.is_none() {
            tracing::debug!("Wayland compositor does not advertise wl_data_device_manager");
            state.cleanup();
            return None;
        }
        state.bind_missing_data_devices(&qh);
        let _ = conn.flush();

        let (shutdown_rx, shutdown_tx) = match pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK) {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(error = %err, "failed to create Wayland DnD wakeup pipe");
                state.cleanup();
                return None;
            }
        };

        let shutdown_thread = Arc::clone(&shutdown);

        tracing::info!(
            seats = state.data_devices.len(),
            "attached native Wayland wl_data_device drag-and-drop listener"
        );

        let thread = thread::Builder::new()
            .name("omarex-wl-dnd".to_owned())
            .spawn(move || {
                run_dnd_loop(conn, event_queue, state, shutdown_rx, shutdown_thread);
            })
            .ok()?;

        Some(Self {
            shutdown,
            shutdown_tx,
            current_drag_gen,
            readers,
            thread: Some(thread),
        })
    }
}

impl Drop for WaylandDndHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.current_drag_gen.store(0, Ordering::Release);
        let _ = rustix::io::write(&self.shutdown_tx, &[1u8]);
        // Join the Wayland dispatch loop first so no new `omarex-dnd-read` thread can be spawned.
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        // Join ALL in-flight `omarex-dnd-read` workers BEFORE returning so no thread can ever
        // access `WlDataOffer` or `Connection` after `winit` destroys the foreign `wl_display`.
        self.readers.join_all();
    }
}

/// Runs the deadlock-free Wayland DnD event dispatcher loop.
///
/// Crucially, this thread **never** calls `prepare_read()` / `read_events()` on the shared
/// `wl_display` so it can never block `winit`'s `WaylandSource` or Vulkan WSI
/// (`vkAcquireNextImageKHR`). Instead, `winit` reads incoming Wayland packets into libwayland's
/// per-queue ring buffers, and this thread wakes via `poll(display_fd)` (0% idle CPU) to drain
/// our dedicated `wl_event_queue` via `dispatch_pending()`.
fn run_dnd_loop(
    conn: Connection,
    mut event_queue: EventQueue<DndState>,
    mut state: DndState,
    shutdown_rx: OwnedFd,
    shutdown: Arc<AtomicBool>,
) {
    let backend = conn.backend();
    let display_fd = backend.poll_fd();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Drain any events already routed into our queue before sleeping.
        match event_queue.dispatch_pending(&mut state) {
            Ok(n) if n > 0 => {
                let _ = conn.flush();
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "Wayland DnD queue dispatch failed");
                break;
            }
        }

        // Park in the kernel until either the Wayland socket receives data or shutdown fires.
        let mut fds = [
            PollFd::new(&display_fd, PollFlags::IN),
            PollFd::new(&shutdown_rx, PollFlags::IN),
        ];
        if let Err(err) = poll(&mut fds, None) {
            if err == rustix::io::Errno::INTR {
                continue;
            }
            tracing::warn!(error = %err, "Wayland DnD poll error");
            break;
        }

        if shutdown.load(Ordering::Acquire) || fds[1].revents().contains(PollFlags::IN) {
            break;
        }
        if fds[0].revents().intersects(PollFlags::ERR | PollFlags::HUP) {
            break;
        }

        // `winit`'s `WaylandSource` wakes simultaneously on `display_fd` and reads bytes into
        // libwayland's queues. Poll our own queue briefly until `display_fd` has been drained by
        // `winit` and all DnD events routed to our queue are dispatched.
        for attempt in 0..16 {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            match event_queue.dispatch_pending(&mut state) {
                Ok(n) if n > 0 => {
                    let _ = conn.flush();
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "Wayland DnD queue dispatch error");
                    state.cleanup();
                    return;
                }
            }

            // Check non-blocking if `display_fd` is still readable (meaning winit hasn't read it yet).
            let mut check = [PollFd::new(&display_fd, PollFlags::IN)];
            let zero = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let still_readable = poll(&mut check, Some(&zero))
                .is_ok_and(|_| check[0].revents().contains(PollFlags::IN));

            if !still_readable {
                // One short grace pass on the first check in case winit just finished reading into
                // our queue concurrently.
                if attempt == 0 {
                    thread::sleep(Duration::from_millis(1));
                    if let Ok(n) = event_queue.dispatch_pending(&mut state)
                        && n > 0
                    {
                        let _ = conn.flush();
                    }
                }
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    state.cleanup();
    let _ = conn.flush();
}

// ============================================================================
// Explicit Wayland DnD State Machine & `WaylandDnd.tla` Conformance Model
// ============================================================================

/// Pure explicit state machine and `WaylandDnd.tla` trace model shared by the live
/// `wayland-client` dispatcher and conformance tests.
pub mod dnd_fsm {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use wayland_client::protocol::wl_data_offer::WlDataOffer;

    /// Explicit lifecycle state of the active Wayland DnD offer hovering over our target surface.
    #[derive(Debug, Clone, PartialEq)]
    pub enum DndOfferState<O = WlDataOffer> {
        /// No offer is currently hovering over our target `wl_surface`.
        Idle,
        /// An offer entered our target surface, but no supported MIME has been accepted yet.
        HoveringUnaccepted {
            drag_id: u64,
            offer: O,
            serial: u32,
            x: f32,
            y: f32,
        },
        /// An offer entered our target surface and an accepted MIME was negotiated.
        HoveringAccepted {
            drag_id: u64,
            offer: O,
            serial: u32,
            x: f32,
            y: f32,
            mime: String,
        },
    }

    /// Parameters describing a compositor `wl_data_device::Event::Enter`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct EnterParams<O> {
        pub drag_id: u64,
        pub offer: Option<O>,
        pub is_target_surface: bool,
        pub serial: u32,
        pub x: f32,
        pub y: f32,
        pub best_mime: Option<String>,
    }

    /// Side effects produced by transitioning [`DndOfferState`] on `Enter`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct EnterOutcome<O> {
        /// Prior offer replaced by this `Enter` (must be destroyed).
        pub replaced_offer: Option<O>,
        /// Incoming offer targeting a different surface (must be destroyed).
        pub rejected_new_offer: Option<O>,
        /// Whether the replaced prior state was `HoveringAccepted`.
        pub prev_was_accepted: bool,
        /// Drag generation of the replaced `HoveringAccepted` offer, if any.
        pub prev_accepted_drag_id: Option<u64>,
        /// Whether the new offer entered our target surface.
        pub entered_target: bool,
        /// Accepted MIME for the new target offer, if any.
        pub accepted_mime: Option<String>,
    }

    /// Side effects produced by re-negotiating an active offer after late `wl_data_offer::Offer`.
    #[derive(Debug, Clone, PartialEq)]
    pub enum OfferNegotiateOutcome {
        Unchanged,
        Accepted {
            drag_id: u64,
            serial: u32,
            x: f32,
            y: f32,
            mime: String,
        },
        Unaccepted {
            drag_id: u64,
            serial: u32,
        },
    }

    /// Side effects produced by transitioning [`DndOfferState`] on `Leave`.
    #[derive(Debug, Clone, PartialEq)]
    pub enum LeaveOutcome<O> {
        /// Already `Idle` (e.g. another OS window's drag left) — suppress spurious `Leave`.
        Idle,
        /// Was `HoveringUnaccepted` — destroy offer without emitting UI `Leave`.
        Unaccepted { offer: O },
        /// Was `HoveringAccepted` — destroy offer and emit UI `Leave` for `drag_id`.
        Accepted { drag_id: u64, offer: O },
    }

    /// Side effects produced by transitioning [`DndOfferState`] on `Drop`.
    #[derive(Debug, Clone, PartialEq)]
    pub enum DropOutcome<O> {
        /// Already `Idle` — suppress spurious `Leave`.
        Idle,
        /// Was `HoveringUnaccepted` — destroy offer WITHOUT receiving or finishing!
        Unaccepted { offer: O },
        /// Was `HoveringAccepted` — receive the accepted MIME on an off-thread reader.
        Accepted {
            drag_id: u64,
            offer: O,
            x: f32,
            y: f32,
            mime: String,
        },
    }

    /// Decision computed atomically when an `omarex-dnd-read` worker completes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ReaderFinishDecision {
        /// Whether `wl_data_offer::finish()` is permitted (`has_payload && was_accepted`).
        pub should_call_finish: bool,
        /// Whether this reader cleared `active_hover_gen` (`drop_drag_id -> 0`).
        pub cleared_ui_hover: bool,
        /// Whether to invoke callback with `WaylandDndEvent::Drop`.
        pub should_emit_drop: bool,
        /// Whether to invoke callback with `WaylandDndEvent::Leave`.
        pub should_emit_leave: bool,
    }

    /// Computes exact protocol and callback actions when a drop reader thread finishes.
    #[must_use]
    pub fn reader_finish_decision(
        has_payload: bool,
        was_accepted: bool,
        drop_drag_id: u64,
        active_hover_gen: &AtomicU64,
        shutdown: &AtomicBool,
    ) -> ReaderFinishDecision {
        let should_call_finish = has_payload && was_accepted;
        let cleared_ui_hover = active_hover_gen
            .compare_exchange(drop_drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        let is_shutting_down = shutdown.load(Ordering::Acquire);
        ReaderFinishDecision {
            should_call_finish,
            cleared_ui_hover,
            should_emit_drop: has_payload && !is_shutting_down,
            should_emit_leave: !has_payload && !is_shutting_down && cleared_ui_hover,
        }
    }

    impl<O> DndOfferState<O> {
        #[must_use]
        pub fn is_idle(&self) -> bool {
            matches!(self, Self::Idle)
        }

        #[must_use]
        pub fn is_accepted(&self) -> bool {
            matches!(self, Self::HoveringAccepted { .. })
        }

        #[must_use]
        pub fn drag_id(&self) -> Option<u64> {
            match self {
                Self::Idle => None,
                Self::HoveringUnaccepted { drag_id, .. }
                | Self::HoveringAccepted { drag_id, .. } => Some(*drag_id),
            }
        }

        #[must_use]
        pub fn offer(&self) -> Option<&O> {
            match self {
                Self::Idle => None,
                Self::HoveringUnaccepted { offer, .. } | Self::HoveringAccepted { offer, .. } => {
                    Some(offer)
                }
            }
        }

        #[must_use]
        pub fn accepted_mime(&self) -> Option<&str> {
            match self {
                Self::HoveringAccepted { mime, .. } => Some(mime.as_str()),
                Self::Idle | Self::HoveringUnaccepted { .. } => None,
            }
        }

        pub fn on_enter(&mut self, params: EnterParams<O>) -> EnterOutcome<O> {
            let prev = std::mem::replace(self, Self::Idle);
            let (replaced_offer, prev_was_accepted, prev_accepted_drag_id) = match prev {
                Self::Idle => (None, false, None),
                Self::HoveringUnaccepted { offer, .. } => (Some(offer), false, None),
                Self::HoveringAccepted { drag_id, offer, .. } => (Some(offer), true, Some(drag_id)),
            };

            let Some(offer) = params.offer else {
                return EnterOutcome {
                    replaced_offer,
                    rejected_new_offer: None,
                    prev_was_accepted,
                    prev_accepted_drag_id,
                    entered_target: false,
                    accepted_mime: None,
                };
            };

            if !params.is_target_surface {
                return EnterOutcome {
                    replaced_offer,
                    rejected_new_offer: Some(offer),
                    prev_was_accepted,
                    prev_accepted_drag_id,
                    entered_target: false,
                    accepted_mime: None,
                };
            }

            match params.best_mime {
                Some(mime) => {
                    *self = Self::HoveringAccepted {
                        drag_id: params.drag_id,
                        offer,
                        serial: params.serial,
                        x: params.x,
                        y: params.y,
                        mime: mime.clone(),
                    };
                    EnterOutcome {
                        replaced_offer,
                        rejected_new_offer: None,
                        prev_was_accepted,
                        prev_accepted_drag_id,
                        entered_target: true,
                        accepted_mime: Some(mime),
                    }
                }
                None => {
                    *self = Self::HoveringUnaccepted {
                        drag_id: params.drag_id,
                        offer,
                        serial: params.serial,
                        x: params.x,
                        y: params.y,
                    };
                    EnterOutcome {
                        replaced_offer,
                        rejected_new_offer: None,
                        prev_was_accepted,
                        prev_accepted_drag_id,
                        entered_target: true,
                        accepted_mime: None,
                    }
                }
            }
        }

        pub fn on_offer_negotiate(&mut self, best_mime: Option<String>) -> OfferNegotiateOutcome {
            match std::mem::replace(self, Self::Idle) {
                Self::Idle => OfferNegotiateOutcome::Unchanged,
                Self::HoveringUnaccepted {
                    drag_id,
                    offer,
                    serial,
                    x,
                    y,
                } => match best_mime {
                    Some(mime) => {
                        *self = Self::HoveringAccepted {
                            drag_id,
                            offer,
                            serial,
                            x,
                            y,
                            mime: mime.clone(),
                        };
                        OfferNegotiateOutcome::Accepted {
                            drag_id,
                            serial,
                            x,
                            y,
                            mime,
                        }
                    }
                    None => {
                        *self = Self::HoveringUnaccepted {
                            drag_id,
                            offer,
                            serial,
                            x,
                            y,
                        };
                        OfferNegotiateOutcome::Unchanged
                    }
                },
                Self::HoveringAccepted {
                    drag_id,
                    offer,
                    serial,
                    x,
                    y,
                    mime: prev_mime,
                } => {
                    if best_mime.as_deref() == Some(prev_mime.as_str()) {
                        *self = Self::HoveringAccepted {
                            drag_id,
                            offer,
                            serial,
                            x,
                            y,
                            mime: prev_mime,
                        };
                        OfferNegotiateOutcome::Unchanged
                    } else if let Some(new_mime) = best_mime {
                        *self = Self::HoveringAccepted {
                            drag_id,
                            offer,
                            serial,
                            x,
                            y,
                            mime: new_mime.clone(),
                        };
                        OfferNegotiateOutcome::Accepted {
                            drag_id,
                            serial,
                            x,
                            y,
                            mime: new_mime,
                        }
                    } else {
                        *self = Self::HoveringUnaccepted {
                            drag_id,
                            offer,
                            serial,
                            x,
                            y,
                        };
                        OfferNegotiateOutcome::Unaccepted { drag_id, serial }
                    }
                }
            }
        }

        pub fn on_motion(&mut self, x: f32, y: f32) -> Option<(f32, f32, String)> {
            match self {
                Self::Idle => None,
                Self::HoveringUnaccepted { x: ox, y: oy, .. } => {
                    *ox = x;
                    *oy = y;
                    None
                }
                Self::HoveringAccepted {
                    x: ox, y: oy, mime, ..
                } => {
                    *ox = x;
                    *oy = y;
                    Some((x, y, mime.clone()))
                }
            }
        }

        pub fn on_leave(&mut self) -> LeaveOutcome<O> {
            match std::mem::replace(self, Self::Idle) {
                Self::Idle => LeaveOutcome::Idle,
                Self::HoveringUnaccepted { offer, .. } => LeaveOutcome::Unaccepted { offer },
                Self::HoveringAccepted { drag_id, offer, .. } => {
                    LeaveOutcome::Accepted { drag_id, offer }
                }
            }
        }

        pub fn on_drop(&mut self) -> DropOutcome<O> {
            match std::mem::replace(self, Self::Idle) {
                Self::Idle => DropOutcome::Idle,
                Self::HoveringUnaccepted { offer, .. } => DropOutcome::Unaccepted { offer },
                Self::HoveringAccepted {
                    drag_id,
                    offer,
                    x,
                    y,
                    mime,
                    ..
                } => DropOutcome::Accepted {
                    drag_id,
                    offer,
                    x,
                    y,
                    mime,
                },
            }
        }
    }

    /// Lifecycle state of [`super::WaylandDndHandle`] matching `WaylandDnd.tla`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HandleLifecycle {
        Attached,
        Dropping,
        Dropped,
    }

    impl HandleLifecycle {
        #[must_use]
        pub const fn as_tla_str(self) -> &'static str {
            match self {
                Self::Attached => "Attached",
                Self::Dropping => "Dropping",
                Self::Dropped => "Dropped",
            }
        }
    }

    /// Observable protocol & UI events emitted by [`DndProtocolModel`].
    #[derive(Debug, Clone, PartialEq)]
    pub enum ModelDndEvent {
        Hover {
            drag_id: u64,
            x: f32,
            y: f32,
            mime: String,
        },
        Leave,
        Drop {
            drag_id: u64,
            x: f32,
            y: f32,
        },
        OfferFinish {
            drag_id: u64,
        },
        OfferDestroy {
            offer_id: u64,
        },
    }

    /// Pure deterministic driver over [`DndOfferState`] and [`reader_finish_decision`]
    /// with optional JSONL trace recording for `everystate conform` against `WaylandDnd.tla`.
    pub struct DndProtocolModel {
        next_drag_id: u64,
        display_alive: bool,
        handle_state: HandleLifecycle,
        offer_state: DndOfferState<u64>,
        active_has_mime: bool,
        active_hover_gen: AtomicU64,
        shutdown: AtomicBool,
        readers: Vec<(u64, bool)>,
        uaf_occurred: bool,
        invalid_finish_occurred: bool,
        stale_leave_clobbered: bool,
        stuck_hover_on_reenter: bool,
        emitted_events: Vec<ModelDndEvent>,
        trace: Option<Vec<serde_json::Value>>,
    }

    impl Default for DndProtocolModel {
        fn default() -> Self {
            Self::new()
        }
    }

    impl DndProtocolModel {
        #[must_use]
        pub fn new() -> Self {
            Self {
                next_drag_id: 1,
                display_alive: true,
                handle_state: HandleLifecycle::Attached,
                offer_state: DndOfferState::Idle,
                active_has_mime: false,
                active_hover_gen: AtomicU64::new(0),
                shutdown: AtomicBool::new(false),
                readers: Vec::new(),
                uaf_occurred: false,
                invalid_finish_occurred: false,
                stale_leave_clobbered: false,
                stuck_hover_on_reenter: false,
                emitted_events: Vec::new(),
                trace: None,
            }
        }

        /// Creates a new model with JSONL trace recording enabled and logs the initial state.
        #[must_use]
        pub fn new_with_trace() -> Self {
            let mut model = Self::new();
            model.enable_trace();
            model
        }

        /// Enables JSONL trace recording, emitting the current state as the initial observation.
        pub fn enable_trace(&mut self) {
            let init = serde_json::json!({ "state": self.snapshot_json() });
            self.trace = Some(vec![init]);
        }

        fn snapshot_json(&self) -> serde_json::Value {
            let readers_json: Vec<serde_json::Value> = self
                .readers
                .iter()
                .map(|&(id, acc)| serde_json::json!([id, acc]))
                .collect();
            serde_json::json!({
                "nextDragId": self.next_drag_id,
                "displayAlive": self.display_alive,
                "handleState": self.handle_state.as_tla_str(),
                "activeDragId": self.offer_state.drag_id().unwrap_or(0),
                "activeAccepted": self.offer_state.is_accepted(),
                "activeHasMime": self.active_has_mime,
                "uiHoverDrag": self.active_hover_gen.load(Ordering::Acquire),
                "readers": readers_json,
                "uafOccurred": self.uaf_occurred,
                "invalidFinishOccurred": self.invalid_finish_occurred,
                "staleLeaveClobbered": self.stale_leave_clobbered,
                "stuckHoverOnReenter": self.stuck_hover_on_reenter,
            })
        }

        fn record_action(&mut self, action: &str) {
            if self.trace.is_none() {
                return;
            }
            let state = self.snapshot_json();
            if let Some(ref mut trace) = self.trace {
                trace.push(serde_json::json!({
                    "action": action,
                    "state": state,
                }));
            }
        }

        /// Records an observation for a `\E`-quantified parameterized action in `WaylandDnd.tla`
        /// (`ReaderFinishOk(r)` / `ReaderFinishFail(r)`). `everystate conform` checks quantified
        /// actions via `Next` against the full `state` snapshot when `"action"` is omitted.
        fn record_quantified_step(&mut self, label: &str, args: serde_json::Value) {
            if self.trace.is_none() {
                return;
            }
            let state = self.snapshot_json();
            if let Some(ref mut trace) = self.trace {
                trace.push(serde_json::json!({
                    "label": label,
                    "args": args,
                    "state": state,
                }));
            }
        }

        /// `WaylandDnd.tla` action `CompositorEnterWithMime`.
        pub fn compositor_enter_with_mime(&mut self, mime: &str) -> bool {
            if self.handle_state != HandleLifecycle::Attached {
                return false;
            }
            let drag_id = self.next_drag_id;
            self.next_drag_id = self.next_drag_id.saturating_add(1);
            let outcome = self.offer_state.on_enter(EnterParams {
                drag_id,
                offer: Some(drag_id),
                is_target_surface: true,
                serial: drag_id as u32,
                x: 10.0,
                y: 20.0,
                best_mime: Some(mime.to_owned()),
            });
            if let Some(prev_id) = outcome.replaced_offer {
                self.emitted_events
                    .push(ModelDndEvent::OfferDestroy { offer_id: prev_id });
            }
            self.active_has_mime = true;
            if let Some(accepted) = outcome.accepted_mime {
                self.active_hover_gen.store(drag_id, Ordering::Release);
                if !self.shutdown.load(Ordering::Acquire) {
                    self.emitted_events.push(ModelDndEvent::Hover {
                        drag_id,
                        x: 10.0,
                        y: 20.0,
                        mime: accepted,
                    });
                }
            }
            self.record_action("CompositorEnterWithMime");
            true
        }

        /// `WaylandDnd.tla` action `CompositorEnterWithoutMime`.
        pub fn compositor_enter_without_mime(&mut self) -> bool {
            if self.handle_state != HandleLifecycle::Attached {
                return false;
            }
            let drag_id = self.next_drag_id;
            self.next_drag_id = self.next_drag_id.saturating_add(1);
            let outcome = self.offer_state.on_enter(EnterParams {
                drag_id,
                offer: Some(drag_id),
                is_target_surface: true,
                serial: drag_id as u32,
                x: 10.0,
                y: 20.0,
                best_mime: None,
            });
            if let Some(prev_id) = outcome.replaced_offer {
                self.emitted_events
                    .push(ModelDndEvent::OfferDestroy { offer_id: prev_id });
            }
            self.active_has_mime = false;
            let prev_hover = self.active_hover_gen.swap(0, Ordering::AcqRel);
            if (outcome.prev_was_accepted || prev_hover != 0)
                && !self.shutdown.load(Ordering::Acquire)
            {
                self.emitted_events.push(ModelDndEvent::Leave);
            }
            self.record_action("CompositorEnterWithoutMime");
            true
        }

        /// Enters another surface or `None` offer (not a `WaylandDnd.tla` action; for unit tests).
        pub fn compositor_enter_other_surface_or_none(&mut self, offer_id: Option<u64>) {
            if self.handle_state != HandleLifecycle::Attached {
                return;
            }
            let outcome = self.offer_state.on_enter(EnterParams {
                drag_id: 0,
                offer: offer_id,
                is_target_surface: false,
                serial: 0,
                x: 0.0,
                y: 0.0,
                best_mime: None,
            });
            if let Some(prev_id) = outcome.replaced_offer {
                self.emitted_events
                    .push(ModelDndEvent::OfferDestroy { offer_id: prev_id });
            }
            if let Some(rej_id) = outcome.rejected_new_offer {
                self.emitted_events
                    .push(ModelDndEvent::OfferDestroy { offer_id: rej_id });
            }
            self.active_has_mime = false;
            if let Some(prev_drag_id) = outcome.prev_accepted_drag_id {
                let _ = self.active_hover_gen.compare_exchange(
                    prev_drag_id,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                if !self.shutdown.load(Ordering::Acquire) {
                    self.emitted_events.push(ModelDndEvent::Leave);
                }
            }
        }

        /// `WaylandDnd.tla` action `OfferMimeLate`.
        pub fn offer_mime_late(&mut self, mime: &str) -> bool {
            if self.handle_state != HandleLifecycle::Attached
                || self.offer_state.is_idle()
                || self.active_has_mime
            {
                return false;
            }
            match self.offer_state.on_offer_negotiate(Some(mime.to_owned())) {
                OfferNegotiateOutcome::Accepted {
                    drag_id,
                    x,
                    y,
                    mime,
                    ..
                } => {
                    self.active_has_mime = true;
                    self.active_hover_gen.store(drag_id, Ordering::Release);
                    if !self.shutdown.load(Ordering::Acquire) {
                        self.emitted_events.push(ModelDndEvent::Hover {
                            drag_id,
                            x,
                            y,
                            mime,
                        });
                    }
                }
                OfferNegotiateOutcome::Unchanged | OfferNegotiateOutcome::Unaccepted { .. } => {
                    return false;
                }
            }
            self.record_action("OfferMimeLate");
            true
        }

        /// `WaylandDnd.tla` action `CompositorLeave`.
        pub fn compositor_leave(&mut self) -> bool {
            if self.handle_state != HandleLifecycle::Attached || self.offer_state.is_idle() {
                return false;
            }
            self.apply_leave();
            self.record_action("CompositorLeave");
            true
        }

        /// Applies `Leave` even when already `Idle` (for verifying no spurious `Leave` event).
        pub fn compositor_leave_any_state(&mut self) {
            if self.handle_state != HandleLifecycle::Attached {
                return;
            }
            self.apply_leave();
        }

        fn apply_leave(&mut self) {
            self.active_has_mime = false;
            match self.offer_state.on_leave() {
                LeaveOutcome::Idle => {}
                LeaveOutcome::Unaccepted { offer } => {
                    self.emitted_events
                        .push(ModelDndEvent::OfferDestroy { offer_id: offer });
                }
                LeaveOutcome::Accepted { drag_id, offer } => {
                    self.emitted_events
                        .push(ModelDndEvent::OfferDestroy { offer_id: offer });
                    let cleared = self
                        .active_hover_gen
                        .compare_exchange(drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if cleared && !self.shutdown.load(Ordering::Acquire) {
                        self.emitted_events.push(ModelDndEvent::Leave);
                    }
                }
            }
        }

        /// `WaylandDnd.tla` action `CompositorDrop`.
        pub fn compositor_drop(&mut self) -> Option<(u64, bool)> {
            if self.handle_state != HandleLifecycle::Attached || self.offer_state.is_idle() {
                return None;
            }
            let spawned = self.apply_drop();
            self.record_action("CompositorDrop");
            spawned
        }

        /// Applies `Drop` even when already `Idle` (for verifying no spurious `Leave` event).
        pub fn compositor_drop_any_state(&mut self) -> Option<(u64, bool)> {
            if self.handle_state != HandleLifecycle::Attached {
                return None;
            }
            self.apply_drop()
        }

        fn apply_drop(&mut self) -> Option<(u64, bool)> {
            self.active_has_mime = false;
            match self.offer_state.on_drop() {
                DropOutcome::Idle => None,
                DropOutcome::Unaccepted { offer } => {
                    self.emitted_events
                        .push(ModelDndEvent::OfferDestroy { offer_id: offer });
                    None
                }
                DropOutcome::Accepted { drag_id, .. } => {
                    let entry = (drag_id, true);
                    if !self.readers.contains(&entry) {
                        self.readers.push(entry);
                        self.readers.sort_unstable();
                    }
                    Some(entry)
                }
            }
        }

        /// `WaylandDnd.tla` action `ReaderFinishOk(<<drag_id, was_accepted>>)`.
        pub fn reader_finish_ok(&mut self, drag_id: u64) -> bool {
            self.finish_reader(drag_id, true)
        }

        /// `WaylandDnd.tla` action `ReaderFinishFail(<<drag_id, was_accepted>>)`.
        pub fn reader_finish_fail(&mut self, drag_id: u64) -> bool {
            self.finish_reader(drag_id, false)
        }

        fn finish_reader(&mut self, drag_id: u64, has_payload: bool) -> bool {
            let Some(pos) = self.readers.iter().position(|&(id, _)| id == drag_id) else {
                return false;
            };
            let (_, was_accepted) = self.readers.remove(pos);

            if !self.display_alive {
                self.uaf_occurred = true;
            }

            let decision = reader_finish_decision(
                has_payload,
                was_accepted,
                drag_id,
                &self.active_hover_gen,
                &self.shutdown,
            );
            if decision.should_call_finish {
                if !was_accepted {
                    self.invalid_finish_occurred = true;
                }
                self.emitted_events
                    .push(ModelDndEvent::OfferFinish { drag_id });
            }
            self.emitted_events
                .push(ModelDndEvent::OfferDestroy { offer_id: drag_id });

            if decision.should_emit_drop {
                self.emitted_events.push(ModelDndEvent::Drop {
                    drag_id,
                    x: 10.0,
                    y: 20.0,
                });
            } else if decision.should_emit_leave {
                self.emitted_events.push(ModelDndEvent::Leave);
            }

            let action = if has_payload {
                "ReaderFinishOk"
            } else {
                "ReaderFinishFail"
            };
            self.record_quantified_step(action, serde_json::json!([[drag_id, was_accepted]]));
            true
        }

        /// `WaylandDnd.tla` action `HandleBeginDrop`.
        pub fn handle_begin_drop(&mut self) -> bool {
            if self.handle_state != HandleLifecycle::Attached {
                return false;
            }
            self.handle_state = HandleLifecycle::Dropping;
            self.shutdown.store(true, Ordering::Release);
            self.active_hover_gen.store(0, Ordering::Release);
            match std::mem::replace(&mut self.offer_state, DndOfferState::Idle) {
                DndOfferState::Idle => {}
                DndOfferState::HoveringUnaccepted { offer, .. }
                | DndOfferState::HoveringAccepted { offer, .. } => {
                    self.emitted_events
                        .push(ModelDndEvent::OfferDestroy { offer_id: offer });
                }
            }
            self.active_has_mime = false;
            self.record_action("HandleBeginDrop");
            true
        }

        /// `WaylandDnd.tla` action `HandleFinishDrop` (blocks until all readers joined).
        pub fn handle_finish_drop(&mut self) -> bool {
            if self.handle_state != HandleLifecycle::Dropping || !self.readers.is_empty() {
                return false;
            }
            self.handle_state = HandleLifecycle::Dropped;
            self.record_action("HandleFinishDrop");
            true
        }

        /// `WaylandDnd.tla` action `DisplayDestroy`.
        pub fn display_destroy(&mut self) -> bool {
            if self.handle_state != HandleLifecycle::Dropped || !self.display_alive {
                return false;
            }
            self.display_alive = false;
            self.record_action("DisplayDestroy");
            true
        }

        #[must_use]
        pub fn handle_state(&self) -> HandleLifecycle {
            self.handle_state
        }

        #[must_use]
        pub fn offer_state(&self) -> &DndOfferState<u64> {
            &self.offer_state
        }

        #[must_use]
        pub fn ui_hover_drag(&self) -> u64 {
            self.active_hover_gen.load(Ordering::Acquire)
        }

        #[must_use]
        pub fn display_alive(&self) -> bool {
            self.display_alive
        }

        #[must_use]
        pub fn active_readers(&self) -> &[(u64, bool)] {
            &self.readers
        }

        #[must_use]
        pub fn emitted_events(&self) -> &[ModelDndEvent] {
            &self.emitted_events
        }

        pub fn take_emitted_events(&mut self) -> Vec<ModelDndEvent> {
            std::mem::take(&mut self.emitted_events)
        }

        #[must_use]
        pub fn has_safety_violation(&self) -> bool {
            self.uaf_occurred
                || self.invalid_finish_occurred
                || self.stale_leave_clobbered
                || self.stuck_hover_on_reenter
        }

        #[must_use]
        pub fn trace_observations(&self) -> &[serde_json::Value] {
            self.trace.as_deref().unwrap_or(&[])
        }

        /// Formats recorded trace observations as JSON Lines for `everystate conform`.
        #[must_use]
        pub fn to_jsonl(&self) -> String {
            let mut out = String::new();
            for entry in self.trace_observations() {
                if let Ok(line) = serde_json::to_string(entry) {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            out
        }

        /// Writes recorded JSONL observations to `path`.
        pub fn write_jsonl(&self, path: &Path) -> std::io::Result<()> {
            std::fs::write(path, self.to_jsonl())
        }
    }
}

use dnd_fsm::{DndOfferState, DropOutcome, EnterParams, LeaveOutcome, OfferNegotiateOutcome};

// ============================================================================
// Wayland Protocol State & Dispatch Handlers
// ============================================================================

struct DndState {
    target_surface_ptr: usize,
    conn: Connection,
    callback: Arc<dyn Fn(WaylandDndEvent) + Send + Sync>,
    shutdown: Arc<AtomicBool>,
    current_drag_gen: Arc<AtomicU64>,
    readers: Arc<ReaderThreadRegistry>,
    next_drag_seq: u64,
    registry: Option<WlRegistry>,
    data_device_manager: Option<WlDataDeviceManager>,
    seats: Vec<(u32, WlSeat)>,
    data_devices: HashMap<u32, WlDataDevice>,
    /// Offered MIME types indexed by `WlDataOffer` `ObjectId`.
    offer_mimes: HashMap<ObjectId, Vec<String>>,
    /// Explicit lifecycle state of the currently hovered DnD offer over our window's `wl_surface`.
    offer_state: DndOfferState<WlDataOffer>,
}

impl DndState {
    fn new(
        target_surface_ptr: usize,
        conn: Connection,
        callback: Arc<dyn Fn(WaylandDndEvent) + Send + Sync>,
        shutdown: Arc<AtomicBool>,
        current_drag_gen: Arc<AtomicU64>,
        readers: Arc<ReaderThreadRegistry>,
    ) -> Self {
        Self {
            target_surface_ptr,
            conn,
            callback,
            shutdown,
            current_drag_gen,
            readers,
            next_drag_seq: 1,
            registry: None,
            data_device_manager: None,
            seats: Vec::new(),
            data_devices: HashMap::new(),
            offer_mimes: HashMap::new(),
            offer_state: DndOfferState::Idle,
        }
    }

    fn alloc_drag_id(&mut self) -> u64 {
        let id = self.next_drag_seq;
        self.next_drag_seq = self.next_drag_seq.saturating_add(1).max(1);
        id
    }

    fn bind_missing_data_devices(&mut self, qh: &QueueHandle<Self>) {
        let Some(mgr) = self.data_device_manager.as_ref() else {
            return;
        };
        for (seat_name, seat) in &self.seats {
            if !self.data_devices.contains_key(seat_name) {
                let dev = mgr.get_data_device(seat, qh, *seat_name);
                self.data_devices.insert(*seat_name, dev);
            }
        }
    }

    fn negotiate_active_offer(&mut self) {
        let Some(offer_id) = self.offer_state.offer().map(Proxy::id) else {
            return;
        };
        let best = self
            .offer_mimes
            .get(&offer_id)
            .and_then(|mimes| choose_best_mime(mimes));

        match self.offer_state.on_offer_negotiate(best) {
            OfferNegotiateOutcome::Unchanged => {}
            OfferNegotiateOutcome::Accepted {
                drag_id,
                serial,
                x,
                y,
                mime,
            } => {
                if let Some(offer) = self.offer_state.offer() {
                    offer.accept(serial, Some(mime.clone()));
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    }
                }
                let _ = self.conn.flush();
                self.current_drag_gen.store(drag_id, Ordering::Release);
                if !self.shutdown.load(Ordering::Acquire) {
                    (self.callback)(WaylandDndEvent::Hover { x, y, mime });
                }
            }
            OfferNegotiateOutcome::Unaccepted { drag_id, serial } => {
                if let Some(offer) = self.offer_state.offer() {
                    offer.accept(serial, None);
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::empty(), DndAction::empty());
                    }
                }
                let _ = self.conn.flush();
                let cleared = self
                    .current_drag_gen
                    .compare_exchange(drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                if cleared && !self.shutdown.load(Ordering::Acquire) {
                    (self.callback)(WaylandDndEvent::Leave);
                }
            }
        }
    }

    fn cleanup(&mut self) {
        match std::mem::replace(&mut self.offer_state, DndOfferState::Idle) {
            DndOfferState::Idle => {}
            DndOfferState::HoveringUnaccepted { offer, .. }
            | DndOfferState::HoveringAccepted { offer, .. } => {
                self.offer_mimes.remove(&offer.id());
                offer.destroy();
            }
        }
        for (_, dev) in self.data_devices.drain() {
            if dev.version() >= 2 {
                dev.release();
            }
        }
        for (_, seat) in self.seats.drain(..) {
            if seat.version() >= 5 {
                seat.release();
            }
        }
        self.data_device_manager = None;
        self.registry = None;
        self.offer_mimes.clear();
    }
}

impl Drop for DndState {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl Dispatch<WlRegistry, ()> for DndState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_data_device_manager" if state.data_device_manager.is_none() => {
                    let mgr: WlDataDeviceManager = registry.bind(name, version.min(3), qh, ());
                    state.data_device_manager = Some(mgr);
                    state.bind_missing_data_devices(qh);
                }
                "wl_seat" => {
                    let seat: WlSeat = registry.bind(name, version.min(5), qh, name);
                    state.seats.push((name, seat));
                    state.bind_missing_data_devices(qh);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(dev) = state.data_devices.remove(&name)
                    && dev.version() >= 2
                {
                    dev.release();
                }
                state.seats.retain(|(n, seat)| {
                    if *n == name {
                        if seat.version() >= 5 {
                            seat.release();
                        }
                        false
                    } else {
                        true
                    }
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for DndState {
    fn event(
        _state: &mut Self,
        _proxy: &WlDataDeviceManager,
        _event: <WlDataDeviceManager as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, u32> for DndState {
    fn event(
        _state: &mut Self,
        _proxy: &WlSeat,
        _event: wl_seat::Event,
        _data: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataOffer, ()> for DndState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                let entry = state.offer_mimes.entry(offer.id()).or_default();
                if !entry.iter().any(|m| m == &mime_type) {
                    entry.push(mime_type);
                }
                if state
                    .offer_state
                    .offer()
                    .is_some_and(|active| active.id() == offer.id())
                {
                    state.negotiate_active_offer();
                }
            }
            wl_data_offer::Event::SourceActions { .. } | wl_data_offer::Event::Action { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, u32> for DndState {
    fn event(
        state: &mut Self,
        _proxy: &WlDataDevice,
        event: wl_data_device::Event,
        _seat_name: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id: offer } => {
                state.offer_mimes.entry(offer.id()).or_default();
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                let (is_target_surface, best_mime, drag_id) = match id.as_ref() {
                    Some(offer) if (surface.id().as_ptr() as usize) == state.target_surface_ptr => {
                        let best = state
                            .offer_mimes
                            .get(&offer.id())
                            .and_then(|mimes| choose_best_mime(mimes));
                        (true, best, state.alloc_drag_id())
                    }
                    _ => (false, None, 0),
                };
                let fx = x as f32;
                let fy = y as f32;
                let outcome = state.offer_state.on_enter(EnterParams {
                    drag_id,
                    offer: id,
                    is_target_surface,
                    serial,
                    x: fx,
                    y: fy,
                    best_mime,
                });

                let destroyed_any =
                    outcome.replaced_offer.is_some() || outcome.rejected_new_offer.is_some();
                if let Some(prev_offer) = outcome.replaced_offer {
                    state.offer_mimes.remove(&prev_offer.id());
                    prev_offer.destroy();
                }
                if let Some(rejected) = outcome.rejected_new_offer {
                    state.offer_mimes.remove(&rejected.id());
                    rejected.destroy();
                }

                if outcome.entered_target {
                    if let Some(offer) = state.offer_state.offer() {
                        offer.accept(serial, outcome.accepted_mime.clone());
                        if offer.version() >= 3 {
                            if outcome.accepted_mime.is_some() {
                                offer.set_actions(
                                    DndAction::Copy | DndAction::Move,
                                    DndAction::Copy,
                                );
                            } else {
                                offer.set_actions(DndAction::empty(), DndAction::empty());
                            }
                        }
                    }
                    let _ = state.conn.flush();

                    if let Some(mime) = outcome.accepted_mime {
                        state.current_drag_gen.store(drag_id, Ordering::Release);
                        if !state.shutdown.load(Ordering::Acquire) {
                            (state.callback)(WaylandDndEvent::Hover { x: fx, y: fy, mime });
                        }
                    } else {
                        let prev_hover = state.current_drag_gen.swap(0, Ordering::AcqRel);
                        if (outcome.prev_was_accepted || prev_hover != 0)
                            && !state.shutdown.load(Ordering::Acquire)
                        {
                            (state.callback)(WaylandDndEvent::Leave);
                        }
                    }
                } else if let Some(prev_drag_id) = outcome.prev_accepted_drag_id {
                    let _ = state.current_drag_gen.compare_exchange(
                        prev_drag_id,
                        0,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    let _ = state.conn.flush();
                    if !state.shutdown.load(Ordering::Acquire) {
                        (state.callback)(WaylandDndEvent::Leave);
                    }
                } else if destroyed_any {
                    let _ = state.conn.flush();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some((fx, fy, mime)) = state.offer_state.on_motion(x as f32, y as f32)
                    && !state.shutdown.load(Ordering::Acquire)
                {
                    (state.callback)(WaylandDndEvent::Hover { x: fx, y: fy, mime });
                }
            }
            wl_data_device::Event::Leave => match state.offer_state.on_leave() {
                LeaveOutcome::Idle => {
                    // Another OS window's drag left; do NOT emit a spurious Leave for this window.
                }
                LeaveOutcome::Unaccepted { offer } => {
                    state.offer_mimes.remove(&offer.id());
                    offer.destroy();
                    let _ = state.conn.flush();
                }
                LeaveOutcome::Accepted { drag_id, offer } => {
                    state.offer_mimes.remove(&offer.id());
                    offer.destroy();
                    let _ = state.conn.flush();
                    let cleared = state
                        .current_drag_gen
                        .compare_exchange(drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok();
                    if cleared && !state.shutdown.load(Ordering::Acquire) {
                        (state.callback)(WaylandDndEvent::Leave);
                    }
                }
            },
            wl_data_device::Event::Drop => match state.offer_state.on_drop() {
                DropOutcome::Idle => {
                    // Another OS window's drag dropped; do NOT emit a spurious Leave.
                }
                DropOutcome::Unaccepted { offer } => {
                    // Never receive or finish an unaccepted MIME offer.
                    state.offer_mimes.remove(&offer.id());
                    offer.destroy();
                    let _ = state.conn.flush();
                }
                DropOutcome::Accepted {
                    drag_id,
                    offer,
                    x,
                    y,
                    mime,
                } => {
                    let offer_id = offer.id();
                    let mimes = state.offer_mimes.remove(&offer_id).unwrap_or_default();

                    let Ok((read_fd, write_fd)) = pipe_with(PipeFlags::CLOEXEC) else {
                        offer.destroy();
                        let _ = state.conn.flush();
                        let cleared = state
                            .current_drag_gen
                            .compare_exchange(drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok();
                        if cleared && !state.shutdown.load(Ordering::Acquire) {
                            (state.callback)(WaylandDndEvent::Leave);
                        }
                        return;
                    };

                    offer.receive(mime.clone(), write_fd.as_fd());
                    // Close our copy of the write end immediately so the reader hits EOF once the
                    // drag source finishes writing.
                    drop(write_fd);
                    let _ = state.conn.flush();

                    let offer_on_err = offer.clone();
                    let conn = state.conn.clone();
                    let cb = Arc::clone(&state.callback);
                    let shutdown = Arc::clone(&state.shutdown);
                    let current_drag_gen = Arc::clone(&state.current_drag_gen);

                    // Stream the drop payload off-thread so large images/videos never stall Wayland.
                    let spawn_res = thread::Builder::new()
                        .name("omarex-dnd-read".to_owned())
                        .spawn(move || {
                            let mut payload = read_drop_payload(read_fd, &mime, &shutdown);

                            // Browser drag fallback: browsers often offer `text/uri-list` containing an
                            // `https://` URL alongside direct `image/*`/`video/*` bytes. If `text/uri-list`
                            // had no local `file://` path, try receiving any offered binary media MIME
                            // on the same `wl_data_offer` before finishing!
                            if !shutdown.load(Ordering::Acquire)
                                && matches!(payload, None | Some(WaylandDropPayload::Text(_)))
                                && mime.eq_ignore_ascii_case("text/uri-list")
                                && let Some(media_mime) = choose_best_binary_media_mime(&mimes)
                                && let Ok((media_rx, media_tx)) = pipe_with(PipeFlags::CLOEXEC)
                            {
                                offer.receive(media_mime.clone(), media_tx.as_fd());
                                drop(media_tx);
                                let _ = conn.flush();
                                if let Some(media_payload) =
                                    read_drop_payload(media_rx, &media_mime, &shutdown)
                                {
                                    payload = Some(media_payload);
                                }
                            }

                            let decision = dnd_fsm::reader_finish_decision(
                                payload.is_some(),
                                true,
                                drag_id,
                                &current_drag_gen,
                                &shutdown,
                            );

                            // Call `offer.finish()` ONLY on a successful accepted drop so
                            // `DndAction::Move` sources receive `cancelled` on read failure/abort.
                            if decision.should_call_finish && offer.version() >= 3 {
                                offer.finish();
                            }
                            offer.destroy();
                            let _ = conn.flush();

                            if let Some(p) = payload {
                                if decision.should_emit_drop {
                                    cb(WaylandDndEvent::Drop { x, y, payload: p });
                                }
                            } else if decision.should_emit_leave {
                                cb(WaylandDndEvent::Leave);
                            }
                        });

                    match spawn_res {
                        Ok(handle) => {
                            state.readers.register(handle);
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "failed to spawn Wayland DnD reader thread"
                            );
                            offer_on_err.destroy();
                            let _ = state.conn.flush();
                            let cleared = state
                                .current_drag_gen
                                .compare_exchange(drag_id, 0, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok();
                            if cleared && !state.shutdown.load(Ordering::Acquire) {
                                (state.callback)(WaylandDndEvent::Leave);
                            }
                        }
                    }
                }
            },
            wl_data_device::Event::Selection { id: Some(offer) } => {
                // We use `arboard` / clipboard helpers for copy-paste; immediately destroy unused
                // clipboard selection offers so we never leak Wayland proxy IDs.
                state.offer_mimes.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(DndState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

// ============================================================================
// MIME Selection & Payload Decoding (Files, Portal, Images, Videos, Text)
// ============================================================================

/// Selects the highest-priority supported MIME type from a Wayland `wl_data_offer`'s offers.
///
/// Priority:
/// 1. Local file URI lists (`text/uri-list`, KDE/GNOME variants)
/// 2. XDG Desktop Portal file transfer (`application/vnd.portal.filetransfer`)
/// 3. Direct binary media & document payloads (`image/*`, `video/*`, `audio/*`, PDF, ZIP)
/// 4. UTF-8 plain text fallback (`text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`).
pub fn choose_best_mime(offered: &[String]) -> Option<String> {
    const PRIORITY_LIST: &[&str] = &[
        "text/uri-list",
        "application/x-kde-urilist",
        "x-special/gnome-copied-files",
        "application/vnd.portal.filetransfer",
        // Images (browser / screenshot / editor drags)
        "image/png",
        "image/webp",
        "image/jpeg",
        "image/gif",
        "image/avif",
        "image/bmp",
        "image/tiff",
        "image/svg+xml",
        // Videos
        "video/mp4",
        "video/webm",
        "video/quicktime",
        "video/x-matroska",
        "video/ogg",
        "video/x-msvideo",
        // Audio & documents
        "audio/mpeg",
        "audio/wav",
        "audio/ogg",
        "audio/flac",
        "audio/mp4",
        "audio/webm",
        "application/pdf",
        "application/zip",
        // Plain text fallback
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
    ];

    for preferred in PRIORITY_LIST {
        if let Some(found) = offered.iter().find(|m| m.eq_ignore_ascii_case(preferred)) {
            return Some(found.clone());
        }
    }

    // Accept any other concrete `image/*`, `video/*`, or `audio/*` MIME offered by exotic apps.
    for m in offered {
        let lower = m.to_ascii_lowercase();
        let base = lower.split(';').next().unwrap_or("").trim();
        if (base.starts_with("image/") || base.starts_with("video/") || base.starts_with("audio/"))
            && !base.ends_with("/*")
        {
            return Some(m.clone());
        }
    }

    None
}

/// Picks the best direct binary media MIME (`image/*`, `video/*`, `audio/*`, PDF, ZIP) offered
/// alongside a non-local `text/uri-list` (e.g. dragging a web image from Chromium/Firefox).
pub fn choose_best_binary_media_mime(offered: &[String]) -> Option<String> {
    let media_only: Vec<String> = offered
        .iter()
        .filter(|m| {
            let base = m
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            ((base.starts_with("image/")
                || base.starts_with("video/")
                || base.starts_with("audio/"))
                && !base.ends_with("/*"))
                || base == "application/pdf"
                || base == "application/zip"
        })
        .cloned()
        .collect();
    choose_best_mime(&media_only)
}

/// Extracts non-comment, non-empty `http://` / `https://` URLs from a `text/uri-list` payload.
pub fn parse_web_uri_list(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with('#')
                && (l.starts_with("https://") || l.starts_with("http://"))
        })
        .map(str::to_owned)
        .collect()
}

/// Maps a binary media/document MIME type to a clean lowercase filename extension.
pub fn mime_to_extension(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base.to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/avif" => Some("avif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/svg+xml" => Some("svg"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-matroska" => Some("mkv"),
        "video/ogg" => Some("ogv"),
        "video/x-msvideo" => Some("avi"),
        "audio/mpeg" => Some("mp3"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/ogg" => Some("ogg"),
        "audio/flac" => Some("flac"),
        "audio/mp4" => Some("m4a"),
        "audio/webm" => Some("weba"),
        "application/pdf" => Some("pdf"),
        "application/zip" => Some("zip"),
        _ => None,
    }
}

/// Pipe reader wrapper that polls with a short bounded timeout so `WaylandDndHandle::drop`
/// can promptly cancel and join any `omarex-dnd-read` worker stalled on an unresponsive drag source.
struct CancellablePipeReader<'a> {
    file: std::fs::File,
    shutdown: &'a AtomicBool,
}

impl Read for CancellablePipeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let poll_timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 25_000_000,
        };
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "Wayland DnD shutting down",
                ));
            }
            let mut fds = [PollFd::new(&self.file, PollFlags::IN)];
            match poll(&mut fds, Some(&poll_timeout)) {
                Ok(0) => continue,
                Ok(_) => {
                    let revents = fds[0].revents();
                    if revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                        return self.file.read(buf);
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(std::io::Error::from(err)),
            }
        }
    }
}

fn read_drop_payload(
    read_fd: OwnedFd,
    mime: &str,
    shutdown: &AtomicBool,
) -> Option<WaylandDropPayload> {
    if shutdown.load(Ordering::Acquire) {
        return None;
    }
    let mut reader = CancellablePipeReader {
        file: std::fs::File::from(read_fd),
        shutdown,
    };
    let lower = mime.to_ascii_lowercase();
    let base = lower.split(';').next().unwrap_or(&lower).trim();

    match base {
        "text/uri-list" | "application/x-kde-urilist" => {
            let bytes = read_capped_bytes(&mut reader, MAX_TEXT_DROP_BYTES)?;
            let text = String::from_utf8_lossy(&bytes);
            let paths = parse_uri_list(&text);
            if !paths.is_empty() {
                Some(WaylandDropPayload::Files(paths))
            } else {
                let web_urls = parse_web_uri_list(&text);
                if web_urls.is_empty() {
                    None
                } else {
                    Some(WaylandDropPayload::Text(web_urls.join(" ")))
                }
            }
        }
        "x-special/gnome-copied-files" => {
            let bytes = read_capped_bytes(&mut reader, MAX_TEXT_DROP_BYTES)?;
            let text = String::from_utf8_lossy(&bytes);
            let paths = parse_gnome_copied_files(&text);
            if paths.is_empty() {
                None
            } else {
                Some(WaylandDropPayload::Files(paths))
            }
        }
        "application/vnd.portal.filetransfer" => {
            let bytes = read_capped_bytes(&mut reader, 64 * 1024)?;
            let key = String::from_utf8_lossy(&bytes)
                .trim_matches(['\0', '\r', '\n', ' '])
                .to_owned();
            if key.is_empty() || shutdown.load(Ordering::Acquire) {
                return None;
            }
            let paths = retrieve_portal_filetransfer(&key);
            if paths.is_empty() {
                None
            } else {
                Some(WaylandDropPayload::Files(paths))
            }
        }
        "text/plain" | "utf8_string" => {
            let bytes = read_capped_bytes(&mut reader, MAX_TEXT_DROP_BYTES)?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if text.is_empty() {
                return None;
            }
            // If a drag source passed `file://...` lines or existing local paths as `text/plain`,
            // treat them as real file drops so images/videos get full file/upload handling!
            let uri_paths = parse_uri_list(&text);
            if !uri_paths.is_empty() {
                return Some(WaylandDropPayload::Files(uri_paths));
            }
            let plain_paths = parse_existing_local_paths(&text);
            if !plain_paths.is_empty() {
                return Some(WaylandDropPayload::Files(plain_paths));
            }
            Some(WaylandDropPayload::Text(text))
        }
        _ => {
            let ext = mime_to_extension(base).unwrap_or("bin");
            let path = stream_pipe_to_temp_file(&mut reader, ext, MAX_BINARY_DROP_BYTES)?;
            Some(WaylandDropPayload::Files(vec![path]))
        }
    }
}

fn read_capped_bytes(reader: &mut impl Read, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining == 0 {
                    break;
                }
                let take = n.min(remaining);
                out.extend_from_slice(&buf[..take]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                tracing::warn!(error = %err, "failed reading Wayland DnD pipe");
                return None;
            }
        }
    }
    Some(out)
}

fn stream_pipe_to_temp_file(reader: &mut impl Read, ext: &str, max_bytes: u64) -> Option<PathBuf> {
    let seq = DROP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("omarex-drop-{}-{seq}.{ext}", std::process::id()));
    let mut file = std::fs::File::create(&path).ok()?;
    let mut buf = vec![0u8; PIPE_CHUNK_BYTES];
    let mut written: u64 = 0;

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let next = written.saturating_add(n as u64);
                if next > max_bytes {
                    tracing::warn!(
                        max_bytes,
                        path = %path.display(),
                        "Wayland binary drop exceeded size limit; aborting"
                    );
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                if file.write_all(&buf[..n]).is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                written = next;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                tracing::warn!(error = %err, "failed streaming Wayland binary drop");
                drop(file);
                let _ = std::fs::remove_file(&path);
                return None;
            }
        }
    }

    if written == 0 {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let _ = file.flush();
    Some(path)
}

/// Retrieves file paths from `org.freedesktop.portal.FileTransfer.RetrieveFiles` over session D-Bus
/// (used by Flatpak / sandboxed browsers & file managers on Wayland).
fn retrieve_portal_filetransfer(key: &str) -> Vec<PathBuf> {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    rt.block_on(async {
        let Ok(conn) = zbus::Connection::session().await else {
            return Vec::new();
        };
        let options: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
        let reply = conn
            .call_method(
                Some("org.freedesktop.portal.Documents"),
                "/org/freedesktop/portal/documents",
                Some("org.freedesktop.portal.FileTransfer"),
                "RetrieveFiles",
                &(key, options),
            )
            .await;
        match reply {
            Ok(msg) => msg
                .body()
                .deserialize::<Vec<String>>()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect(),
            Err(err) => {
                tracing::debug!(error = %err, "XDG portal FileTransfer.RetrieveFiles failed");
                Vec::new()
            }
        }
    })
}

/// Parses an RFC 2483 `text/uri-list` payload into local filesystem paths (decoding `file://`
/// authorities and `%XX` UTF-8 escapes, ignoring `#` comment lines and blank lines).
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(path) = file_uri_to_path(trimmed) {
            paths.push(path);
        }
    }
    paths
}

/// Parses an `x-special/gnome-copied-files` payload (`copy\nfile:///...` or `cut\nfile:///...`).
pub fn parse_gnome_copied_files(raw: &str) -> Vec<PathBuf> {
    let mut lines = raw.lines();
    if let Some(first) = lines.next() {
        let trimmed = first.trim();
        if trimmed.eq_ignore_ascii_case("copy") || trimmed.eq_ignore_ascii_case("cut") {
            let rest: String = lines.collect::<Vec<_>>().join("\n");
            return parse_uri_list(&rest);
        }
    }
    parse_uri_list(raw)
}

/// Parses newline-separated absolute local paths (if EVERY non-empty line is an existing path).
fn parse_existing_local_paths(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let unquoted = trimmed
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
            .unwrap_or(trimmed);
        if !unquoted.starts_with('/') {
            return Vec::new();
        }
        let p = Path::new(unquoted);
        if !p.exists() {
            return Vec::new();
        }
        paths.push(p.to_path_buf());
    }
    paths
}

/// Decodes a `file://` URI (`file:///path/to/file`, `file://localhost/path/to/file`) into a
/// local [`PathBuf`], handling `%XX` UTF-8 percent encoding.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let slash_idx = rest.find('/')?;
    let authority = &rest[..slash_idx];
    // Accept empty authority (`file:///...`) and local hostnames (`file://localhost/...`).
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        // Still allow matching this machine's hostname (some file managers emit `file://<host>/...`).
        let host_ok = std::fs::read_to_string("/etc/hostname")
            .ok()
            .is_some_and(|h| h.trim().eq_ignore_ascii_case(authority));
        if !host_ok {
            return None;
        }
    }
    let encoded_path = &rest[slash_idx..];
    // Strip optional query/fragment if any drag source appended one.
    let clean_path = encoded_path
        .split(['?', '#'])
        .next()
        .unwrap_or(encoded_path);
    let decoded = percent_decode_bytes(clean_path);
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        if decoded.is_empty() || decoded[0] != b'/' {
            return None;
        }
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let s = String::from_utf8(decoded).ok()?;
        s.starts_with('/').then(|| PathBuf::from(s))
    }
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uri_list_with_images_videos_spaces_and_umlauts() {
        let raw = "# comment from file manager\r\n\
                   file:///home/user/Pictures/Screenshot%202026.png\r\n\
                   file://localhost/home/user/Videos/M%C3%BCnchen%20Clip.mp4\r\n\
                   file:///tmp/notes.pdf\r\n";
        let paths = parse_uri_list(raw);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/Pictures/Screenshot 2026.png"),
                PathBuf::from("/home/user/Videos/München Clip.mp4"),
                PathBuf::from("/tmp/notes.pdf"),
            ]
        );
    }

    #[test]
    fn parses_gnome_copied_files_payload() {
        let raw = "copy\nfile:///home/user/clip.webm\nfile:///home/user/shot.webp\n";
        let paths = parse_gnome_copied_files(raw);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/clip.webm"),
                PathBuf::from("/home/user/shot.webp"),
            ]
        );
    }

    #[test]
    fn chooses_highest_priority_mime_for_files_images_videos_and_text() {
        // File URI list wins over plain text & image previews when dragging from a file manager
        assert_eq!(
            choose_best_mime(&[
                "text/plain".into(),
                "image/png".into(),
                "text/uri-list".into(),
            ])
            .as_deref(),
            Some("text/uri-list")
        );

        // Browser direct image drag (no file URI) prefers image/png or image/webp over text/plain
        assert_eq!(
            choose_best_mime(&["text/plain".into(), "image/webp".into()]).as_deref(),
            Some("image/webp")
        );

        // Video drag prefers video/mp4
        assert_eq!(
            choose_best_mime(&["video/mp4".into(), "text/plain".into()]).as_deref(),
            Some("video/mp4")
        );

        // Generic video/* fallback works too
        assert_eq!(
            choose_best_mime(&["video/x-flv".into()]).as_deref(),
            Some("video/x-flv")
        );
    }

    #[test]
    fn maps_common_media_and_document_mimes_to_extensions() {
        assert_eq!(mime_to_extension("image/png"), Some("png"));
        assert_eq!(mime_to_extension("image/webp"), Some("webp"));
        assert_eq!(mime_to_extension("image/jpeg"), Some("jpg"));
        assert_eq!(mime_to_extension("video/mp4"), Some("mp4"));
        assert_eq!(mime_to_extension("video/webm"), Some("webm"));
        assert_eq!(mime_to_extension("video/quicktime"), Some("mov"));
        assert_eq!(mime_to_extension("video/x-matroska"), Some("mkv"));
        assert_eq!(mime_to_extension("application/pdf"), Some("pdf"));
        assert_eq!(mime_to_extension("audio/mpeg"), Some("mp3"));
    }

    #[test]
    fn browser_drag_fallback_picks_media_mime_and_web_urls() {
        let mimes = vec![
            "text/uri-list".to_owned(),
            "text/plain".to_owned(),
            "image/webp".to_owned(),
            "image/png".to_owned(),
        ];
        assert_eq!(
            choose_best_binary_media_mime(&mimes).as_deref(),
            Some("image/png")
        );
        assert_eq!(
            parse_web_uri_list("# browser link\r\nhttps://example.com/clip.mp4\r\n"),
            vec!["https://example.com/clip.mp4".to_owned()]
        );
    }

    #[test]
    fn dnd_fsm_never_calls_finish_on_failed_drop_or_unaccepted_offer() {
        use dnd_fsm::{DndProtocolModel, ModelDndEvent};

        let mut model = DndProtocolModel::new_with_trace();
        assert!(model.compositor_enter_without_mime());
        assert_eq!(model.ui_hover_drag(), 0);
        // Dropping an unaccepted offer destroys it WITHOUT spawning a reader or calling finish.
        assert!(model.compositor_drop().is_none());
        assert!(model.active_readers().is_empty());
        assert!(
            !model
                .emitted_events()
                .iter()
                .any(|e| matches!(e, ModelDndEvent::OfferFinish { .. }))
        );
        assert!(
            !model
                .emitted_events()
                .iter()
                .any(|e| matches!(e, ModelDndEvent::Leave))
        );

        // Accepted drop whose reader fails (e.g. empty pipe / >512 MiB / error):
        // MUST destroy offer and emit Leave, and MUST NOT call offer.finish()!
        let _ = model.take_emitted_events();
        assert!(model.compositor_enter_with_mime("text/uri-list"));
        assert_eq!(model.ui_hover_drag(), 2);
        let spawned = model
            .compositor_drop()
            .expect("accepted drop spawns reader");
        assert_eq!(spawned, (2, true));
        assert!(model.reader_finish_fail(2));
        let events = model.take_emitted_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ModelDndEvent::OfferFinish { .. })),
            "failed drop must never call offer.finish(): {events:?}"
        );
        assert!(events.contains(&ModelDndEvent::OfferDestroy { offer_id: 2 }));
        assert!(events.contains(&ModelDndEvent::Leave));
        assert_eq!(model.ui_hover_drag(), 0);
        assert!(!model.has_safety_violation());
    }

    #[test]
    fn dnd_fsm_prevents_stale_leave_clobber_reenter_stuck_hover_and_spurious_idle_leave() {
        use dnd_fsm::{DndProtocolModel, ModelDndEvent};

        let mut model = DndProtocolModel::new_with_trace();

        // Multi-window spurious Leave / Drop while Idle must emit ZERO Leave events.
        model.compositor_leave_any_state();
        assert!(model.compositor_drop_any_state().is_none());
        assert!(model.take_emitted_events().is_empty());

        // Drag 1 enters with MIME and drops; Reader 1 is still in-flight.
        assert!(model.compositor_enter_with_mime("image/png"));
        assert_eq!(model.compositor_drop(), Some((1, true)));
        assert_eq!(model.ui_hover_drag(), 1);
        let _ = model.take_emitted_events();

        // Drag 2 enters with MIME BEFORE Reader 1 finishes -> hover advances to drag 2.
        assert!(model.compositor_enter_with_mime("text/uri-list"));
        assert_eq!(model.ui_hover_drag(), 2);
        let _ = model.take_emitted_events();

        // Reader 1 fails late -> MUST NOT clobber Drag 2's hover or emit Leave!
        assert!(model.reader_finish_fail(1));
        assert_eq!(model.ui_hover_drag(), 2);
        assert!(
            !model
                .take_emitted_events()
                .iter()
                .any(|e| matches!(e, ModelDndEvent::Leave))
        );

        // Re-Enter onto another surface / None while HoveringAccepted(2) MUST emit Leave!
        model.compositor_enter_other_surface_or_none(Some(99));
        let events = model.take_emitted_events();
        assert!(events.contains(&ModelDndEvent::Leave));
        assert!(events.contains(&ModelDndEvent::OfferDestroy { offer_id: 2 }));
        assert!(events.contains(&ModelDndEvent::OfferDestroy { offer_id: 99 }));
        assert_eq!(model.ui_hover_drag(), 0);
        assert!(!model.has_safety_violation());
    }

    #[test]
    fn dnd_fsm_reenter_without_mime_clears_hover_and_handle_drop_joins_readers_before_display_destroy()
     {
        use dnd_fsm::{DndProtocolModel, HandleLifecycle, ModelDndEvent};

        let mut model = DndProtocolModel::new_with_trace();
        assert!(model.compositor_enter_with_mime("text/plain"));
        assert_eq!(model.ui_hover_drag(), 1);
        let _ = model.take_emitted_events();

        // Re-enter WITHOUT MIME without prior Leave -> clears prior hover and emits Leave.
        assert!(model.compositor_enter_without_mime());
        assert_eq!(model.ui_hover_drag(), 0);
        assert!(model.take_emitted_events().contains(&ModelDndEvent::Leave));

        // Late Offer MIME negotiates drag 2 and starts Hover.
        assert!(model.offer_mime_late("image/png"));
        assert_eq!(model.ui_hover_drag(), 2);
        assert_eq!(model.compositor_drop(), Some((2, true)));

        // Handle begins drop while reader 2 is still active.
        assert!(model.handle_begin_drop());
        assert_eq!(model.handle_state(), HandleLifecycle::Dropping);
        // HandleFinishDrop MUST NOT succeed while reader 2 is still running!
        assert!(!model.handle_finish_drop());
        assert!(model.display_alive());

        // Reader 2 finishes cleanly while display is still alive (no callbacks after shutdown).
        let _ = model.take_emitted_events();
        assert!(model.reader_finish_ok(2));
        let post_shutdown_events = model.take_emitted_events();
        assert!(post_shutdown_events.contains(&ModelDndEvent::OfferFinish { drag_id: 2 }));
        assert!(
            !post_shutdown_events
                .iter()
                .any(|e| matches!(e, ModelDndEvent::Drop { .. } | ModelDndEvent::Leave))
        );

        // Now HandleFinishDrop succeeds and DisplayDestroy happens with zero UAF.
        assert!(model.handle_finish_drop());
        assert_eq!(model.handle_state(), HandleLifecycle::Dropped);
        assert!(model.display_destroy());
        assert!(!model.display_alive());
        assert!(!model.has_safety_violation());
        assert!(model.trace_observations().len() >= 8);
        assert!(!model.to_jsonl().is_empty());
    }

    #[test]
    fn cancellable_pipe_reader_aborts_blocked_read_on_shutdown_and_registry_joins_threads() {
        let (read_fd, _write_fd) = pipe_with(PipeFlags::CLOEXEC).expect("create test pipe");
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);
        let registry = ReaderThreadRegistry::new();

        let handle = thread::Builder::new()
            .name("omarex-dnd-read-test".to_owned())
            .spawn(move || {
                let res = read_drop_payload(read_fd, "text/plain", &shutdown_worker);
                assert!(
                    res.is_none(),
                    "aborted pipe read on shutdown must return None"
                );
            })
            .expect("spawn reader test thread");
        registry.register(handle);

        // Trigger shutdown while write_fd is still open (simulating a stalled drag source).
        shutdown.store(true, Ordering::Release);
        registry.join_all();
    }
}
