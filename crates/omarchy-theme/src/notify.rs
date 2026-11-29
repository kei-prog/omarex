//! Native async D-Bus `org.freedesktop.Notifications` client (`zbus`) with
//! interactive `"Open"` click-to-focus routing, text sanitization, mute filtering,
//! bounded LRU per-block rate limiting, and early-signal correlation (`PendingSlot`).
//! Zero `notify-send` subprocess forks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use zbus::export::futures_core::Stream as _;
use zbus::wire::Variant;
use zbus::{Connection, MatchRule, MessageStream};

use crate::ThemeError;

const NOTIFY_DEST: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";

/// Default per-block desktop notification cooldown (matches `docs/gui-spec.md §2.4`).
pub const DEFAULT_RATE_LIMIT: Duration = Duration::from_secs(3);

/// Default maximum number of distinct `host|block_id` timestamps retained in [`MuteFilter`].
pub const DEFAULT_MAX_TRACKED_BLOCKS: usize = 512;

/// Maximum number of buffered early-signal tombstones retained while `Notify` calls are in flight.
const MAX_EARLY_TOMBSTONES: usize = 128;

/// Identifies the exact Rex target to raise/focus when the user clicks a notification.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NotificationTarget {
    pub host: String,
    pub session_id: String,
    pub block_id: String,
}

/// Freedesktop notification urgency level (`urgency` hint byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum NotificationUrgency {
    Low = 0,
    #[default]
    Normal = 1,
    Critical = 2,
}

/// Request to display a desktop notification for a Rex block/session.
#[derive(Debug, Clone)]
pub struct NotificationRequest {
    pub target: NotificationTarget,
    pub title: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    pub app_icon: Option<String>,
    /// Expiration timeout in milliseconds (`-1` = server default, `0` = never expire).
    pub expire_timeout_ms: i32,
}

impl NotificationRequest {
    pub fn new(
        target: NotificationTarget,
        title: impl Into<String>,
        body: impl Into<String>,
        urgency: NotificationUrgency,
    ) -> Self {
        Self {
            target,
            title: title.into(),
            body: body.into(),
            urgency,
            app_icon: Some("omarex".to_owned()),
            expire_timeout_ms: -1,
        }
    }
}

/// Sanitizes untrusted OSC 7501 / OSC 9 / OSC 777 strings before displaying them in
/// desktop notifications or GUI chrome (`docs/gui-spec.md §2.4`):
/// - Strips ASCII control characters (keeping space and converting `\n`/`\r`/`\t` to space)
/// - Strips Unicode BiDi override/isolate controls (`U+202A..=U+202E`, `U+2066..=U+2069`)
pub fn sanitize_notification_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = ch as u32;
        if (0x202A..=0x202E).contains(&code) || (0x2066..=0x2069).contains(&code) {
            continue;
        }
        if ch == '\n' || ch == '\r' || ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Mute and bounded-LRU per-block rate-limit filter for desktop notifications.
#[derive(Debug)]
pub struct MuteFilter {
    enabled: bool,
    muted_sessions: HashSet<String>,
    muted_blocks: HashSet<String>,
    rate_limit: Duration,
    max_tracked_blocks: usize,
    lru_seq: u64,
    last_sent: HashMap<String, (Instant, u64)>,
}

impl Default for MuteFilter {
    fn default() -> Self {
        Self::new(DEFAULT_RATE_LIMIT)
    }
}

impl MuteFilter {
    pub fn new(rate_limit: Duration) -> Self {
        Self::with_capacity(rate_limit, DEFAULT_MAX_TRACKED_BLOCKS)
    }

    pub fn with_capacity(rate_limit: Duration, max_tracked_blocks: usize) -> Self {
        Self {
            enabled: true,
            muted_sessions: HashSet::new(),
            muted_blocks: HashSet::new(),
            rate_limit,
            max_tracked_blocks,
            lru_seq: 0,
            last_sent: HashMap::new(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn mute_session(&mut self, session_id: impl Into<String>) {
        self.muted_sessions.insert(session_id.into());
    }

    pub fn unmute_session(&mut self, session_id: &str) {
        self.muted_sessions.remove(session_id);
    }

    pub fn toggle_session(&mut self, session_id: impl Into<String>) -> bool {
        let id = session_id.into();
        if self.muted_sessions.remove(&id) {
            false
        } else {
            self.muted_sessions.insert(id);
            true
        }
    }

    pub fn mute_block(&mut self, block_id: impl Into<String>) {
        self.muted_blocks.insert(block_id.into());
    }

    pub fn unmute_block(&mut self, block_id: &str) {
        self.muted_blocks.remove(block_id);
    }

    pub fn toggle_block(&mut self, block_id: impl Into<String>) -> bool {
        let id = block_id.into();
        if self.muted_blocks.remove(&id) {
            false
        } else {
            self.muted_blocks.insert(id);
            true
        }
    }

    pub fn is_muted(&self, session_id: &str, block_id: &str) -> bool {
        !self.enabled
            || self.muted_sessions.contains(session_id)
            || self.muted_blocks.contains(block_id)
    }

    /// Number of currently tracked block rate-limit entries (always `<= max_tracked_blocks`).
    pub fn tracked_blocks_len(&self) -> usize {
        self.last_sent.len()
    }

    /// Checks mute status and per-block cooldown. Records `now` when returning `true`,
    /// evicting expired or least-recently-used entries to respect `max_tracked_blocks`.
    pub fn allow_and_record(&mut self, target: &NotificationTarget, now: Instant) -> bool {
        if self.is_muted(&target.session_id, &target.block_id) {
            return false;
        }
        let key = format!("{}|{}", target.host, target.block_id);
        if let Some(&(prev, _)) = self.last_sent.get(&key)
            && now.saturating_duration_since(prev) < self.rate_limit
        {
            return false;
        }

        if self.max_tracked_blocks == 0 {
            return true;
        }

        if !self.last_sent.contains_key(&key) && self.last_sent.len() >= self.max_tracked_blocks {
            // First sweep entries whose cooldown already expired.
            self.last_sent
                .retain(|_, (ts, _)| now.saturating_duration_since(*ts) < self.rate_limit);

            // If still at capacity, evict the least-recently-used entry.
            if self.last_sent.len() >= self.max_tracked_blocks
                && let Some(oldest_key) = self
                    .last_sent
                    .iter()
                    .min_by_key(|(_, (_, seq))| *seq)
                    .map(|(k, _)| k.clone())
            {
                self.last_sent.remove(&oldest_key);
            }
        }

        self.lru_seq = self.lru_seq.wrapping_add(1);
        self.last_sent.insert(key, (now, self.lru_seq));
        true
    }
}

/// Explicit per-notification correlation state eliminating fast `ActionInvoked` /
/// `NotificationClosed` races against async D-Bus `Notify` replies (`DesktopNotifier.tla`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingSlot {
    /// `Notify` reply completed; waiting for user click or notification dismissal.
    Open(NotificationTarget),
    /// `ActionInvoked` arrived before `Notify` reply registered the target.
    EarlyAction,
    /// `NotificationClosed` arrived before `Notify` reply registered the target.
    EarlyClosed,
}

/// Explicit state machine correlating in-flight D-Bus `Notify` sends with concurrent
/// `ActionInvoked` / `NotificationClosed` signals under a single lock.
#[derive(Debug, Default)]
pub struct PendingNotificationRegistry {
    slots: HashMap<u32, PendingSlot>,
    early_order: VecDeque<u32>,
    in_flight_sends: usize,
}

impl PendingNotificationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the start of an async D-Bus `Notify` call so early signals arriving before
    /// the reply can be buffered as tombstones.
    pub fn begin_send(&mut self) {
        self.in_flight_sends = self.in_flight_sends.saturating_add(1);
    }

    /// Aborts an in-flight send (e.g., D-Bus error or cancelled future) and sweeps any
    /// leftover early-signal tombstones once no sends remain in flight.
    pub fn abort_send(&mut self) {
        self.in_flight_sends = self.in_flight_sends.saturating_sub(1);
        if self.in_flight_sends == 0 {
            self.sweep_early_tombstones();
        }
    }

    /// Registers a completed `Notify` reply for `id`.
    ///
    /// - If `EarlyAction` already arrived, consumes the tombstone and returns `Some(target)`
    ///   so the caller immediately delivers click-to-focus without leaking a pending entry.
    /// - If `EarlyClosed` already arrived, consumes the tombstone and returns `None` without
    ///   inserting a zombie entry.
    /// - Otherwise inserts [`PendingSlot::Open(target)`] and returns `None`.
    pub fn register_sent(
        &mut self,
        id: u32,
        target: NotificationTarget,
    ) -> Option<NotificationTarget> {
        self.in_flight_sends = self.in_flight_sends.saturating_sub(1);
        let immediate_click = match self.slots.remove(&id) {
            Some(PendingSlot::EarlyAction) => Some(target),
            Some(PendingSlot::EarlyClosed) => None,
            Some(PendingSlot::Open(_)) | None => {
                self.slots.insert(id, PendingSlot::Open(target));
                None
            }
        };
        if self.in_flight_sends == 0 {
            self.sweep_early_tombstones();
        }
        immediate_click
    }

    /// Handles an incoming D-Bus `ActionInvoked(id)` signal.
    ///
    /// Returns `Some(target)` immediately if `id` is already [`PendingSlot::Open`].
    /// Otherwise records [`PendingSlot::EarlyAction`] while a `Notify` call is in flight.
    pub fn on_action_invoked(&mut self, id: u32) -> Option<NotificationTarget> {
        use std::collections::hash_map::Entry;
        match self.slots.entry(id) {
            Entry::Occupied(mut occ) => match occ.get_mut() {
                PendingSlot::Open(_) => match occ.remove() {
                    PendingSlot::Open(target) => Some(target),
                    _ => None,
                },
                PendingSlot::EarlyAction => None,
                slot @ PendingSlot::EarlyClosed => {
                    if self.in_flight_sends > 0 {
                        // Upgrade in place so `early_order` never accumulates duplicate IDs.
                        *slot = PendingSlot::EarlyAction;
                    } else {
                        occ.remove();
                    }
                    None
                }
            },
            Entry::Vacant(_) => {
                if self.in_flight_sends > 0 {
                    self.record_early(id, PendingSlot::EarlyAction);
                }
                None
            }
        }
    }

    /// Handles an incoming D-Bus `NotificationClosed(id)` signal.
    ///
    /// Removes an [`PendingSlot::Open`] entry, preserves [`PendingSlot::EarlyAction`] so a
    /// fast click followed by daemon auto-close is never dropped, and records
    /// [`PendingSlot::EarlyClosed`] if a `Notify` call is in flight.
    pub fn on_notification_closed(&mut self, id: u32) {
        match self.slots.get(&id) {
            Some(PendingSlot::Open(_)) => {
                self.slots.remove(&id);
            }
            Some(PendingSlot::EarlyAction) => {
                // Preserve EarlyAction so `register_sent` still delivers click-to-focus.
            }
            Some(PendingSlot::EarlyClosed) => {}
            None => {
                if self.in_flight_sends > 0 {
                    self.record_early(id, PendingSlot::EarlyClosed);
                }
            }
        }
    }

    /// Removes any open entry when the client explicitly calls `CloseNotification(id)`.
    pub fn on_close_requested(&mut self, id: u32) {
        if matches!(self.slots.get(&id), Some(PendingSlot::Open(_))) {
            self.slots.remove(&id);
        }
    }

    /// Inspects the current slot state for `id`.
    pub fn slot(&self, id: u32) -> Option<&PendingSlot> {
        self.slots.get(&id)
    }

    /// Returns all currently [`PendingSlot::Open`] notification IDs.
    pub fn open_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .slots
            .iter()
            .filter_map(|(&id, slot)| matches!(slot, PendingSlot::Open(_)).then_some(id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Number of slots currently stored (both `Open` and in-flight early tombstones).
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn record_early(&mut self, id: u32, slot: PendingSlot) {
        if !self.slots.contains_key(&id) {
            while self.early_order.len() >= MAX_EARLY_TOMBSTONES {
                if let Some(evict_id) = self.early_order.pop_front()
                    && matches!(
                        self.slots.get(&evict_id),
                        Some(PendingSlot::EarlyAction | PendingSlot::EarlyClosed)
                    )
                {
                    self.slots.remove(&evict_id);
                }
            }
            self.early_order.push_back(id);
        }
        self.slots.insert(id, slot);
    }

    fn sweep_early_tombstones(&mut self) {
        self.slots
            .retain(|_, slot| matches!(slot, PendingSlot::Open(_)));
        self.early_order.clear();
    }
}

/// RAII guard ensuring `in_flight_sends` is decremented if `DesktopNotifier::send`
/// errors or is cancelled while awaiting the D-Bus `Notify` reply.
struct InFlightSendGuard<'a> {
    registry: &'a Mutex<PendingNotificationRegistry>,
    armed: bool,
}

impl<'a> InFlightSendGuard<'a> {
    fn begin(registry: &'a Mutex<PendingNotificationRegistry>) -> Self {
        if let Ok(mut reg) = registry.lock() {
            reg.begin_send();
            Self {
                registry,
                armed: true,
            }
        } else {
            Self {
                registry,
                armed: false,
            }
        }
    }

    fn finish(mut self, id: u32, target: NotificationTarget) -> Option<NotificationTarget> {
        self.armed = false;
        self.registry
            .lock()
            .ok()
            .and_then(|mut reg| reg.register_sent(id, target))
    }
}

impl Drop for InFlightSendGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut reg) = self.registry.lock()
        {
            reg.abort_send();
        }
    }
}

/// Async D-Bus desktop notification sender with interactive `"Open"` action callback channel.
pub struct DesktopNotifier {
    conn: Connection,
    app_name: String,
    filter: Arc<Mutex<MuteFilter>>,
    pending: Arc<Mutex<PendingNotificationRegistry>>,
    action_tx: mpsc::Sender<NotificationTarget>,
    listener: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for DesktopNotifier {
    fn drop(&mut self) {
        if let Some(task) = self.listener.take() {
            task.abort();
        }
    }
}

impl DesktopNotifier {
    /// Connects to the user session D-Bus and starts listening for `ActionInvoked` and
    /// `NotificationClosed` signals from `org.freedesktop.Notifications`.
    ///
    /// Returns the notifier and a receiver yielding [`NotificationTarget`] whenever the
    /// user clicks a notification or its `"Open"` action button.
    pub async fn connect(
        app_name: impl Into<String>,
        filter: Arc<Mutex<MuteFilter>>,
    ) -> Result<(Self, mpsc::Receiver<NotificationTarget>), ThemeError> {
        let conn = Connection::session()
            .await
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;

        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(NOTIFY_IFACE)
            .path(NOTIFY_PATH)
            .build()
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;

        let mut stream = MessageStream::for_match_rule(rule, &conn, None)
            .await
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;

        let pending = Arc::new(Mutex::new(PendingNotificationRegistry::new()));
        let pending_bg = Arc::clone(&pending);
        let (action_tx, action_rx) = mpsc::channel(32);
        let action_tx_bg = action_tx.clone();

        let listener = tokio::spawn(async move {
            while let Some(item) =
                std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
            {
                let Ok(msg) = item else {
                    continue;
                };
                let member = msg.header().member().map(|m| m.as_str().to_owned());
                match member.as_deref() {
                    Some("ActionInvoked") => {
                        if let Ok((id, action_key)) = msg.body().deserialize::<(u32, String)>()
                            && (action_key == "default" || action_key == "open")
                        {
                            let target = pending_bg
                                .lock()
                                .ok()
                                .and_then(|mut reg| reg.on_action_invoked(id));
                            if let Some(target) = target
                                && action_tx_bg.send(target).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some("NotificationClosed") => {
                        if let Ok((id, _reason)) = msg.body().deserialize::<(u32, u32)>()
                            && let Ok(mut reg) = pending_bg.lock()
                        {
                            reg.on_notification_closed(id);
                        }
                    }
                    _ => {}
                }
            }
        });

        Ok((
            Self {
                conn,
                app_name: app_name.into(),
                filter,
                pending,
                action_tx,
                listener: Some(listener),
            },
            action_rx,
        ))
    }

    /// Accesses the shared [`MuteFilter`].
    pub fn filter(&self) -> &Arc<Mutex<MuteFilter>> {
        &self.filter
    }

    /// Sends a desktop notification if permitted by the mute filter and rate limiter.
    ///
    /// Returns `Ok(None)` when suppressed by mute/rate-limit, or `Ok(Some(notification_id))`
    /// when dispatched to the desktop notification daemon.
    pub async fn send(&self, req: NotificationRequest) -> Result<Option<u32>, ThemeError> {
        let allowed = self
            .filter
            .lock()
            .map(|mut f| f.allow_and_record(&req.target, Instant::now()))
            .unwrap_or(false);
        if !allowed {
            return Ok(None);
        }

        let summary = sanitize_notification_text(&req.title);
        let body = sanitize_notification_text(&req.body);
        let icon = req.app_icon.as_deref().unwrap_or("omarex");

        // Freedesktop spec: alternating [action_key, localized_label].
        // Including both "default" (click on notification body) and "open" (explicit button)
        // works smoothly across mako, dunst, swaync, and Omarchy's notification daemon.
        let actions: Vec<&str> = vec!["default", "Open", "open", "Open"];

        let mut hints: HashMap<&str, Variant<'_>> = HashMap::with_capacity(2);
        hints.insert("urgency", Variant::U8(req.urgency as u8));
        hints.insert("desktop-entry", Variant::from("omarex"));

        // Track in-flight send BEFORE awaiting D-Bus so fast `ActionInvoked`/`NotificationClosed`
        // signals arriving ahead of the reply are correlated via `PendingSlot`.
        let in_flight = InFlightSendGuard::begin(&self.pending);

        let reply = self
            .conn
            .call_method(
                Some(NOTIFY_DEST),
                NOTIFY_PATH,
                Some(NOTIFY_IFACE),
                "Notify",
                &(
                    self.app_name.as_str(),
                    0u32, // replaces_id
                    icon,
                    summary.as_str(),
                    body.as_str(),
                    actions,
                    hints,
                    req.expire_timeout_ms,
                ),
            )
            .await
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;

        let id: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;

        if let Some(early_clicked_target) = in_flight.finish(id, req.target) {
            let _ = self.action_tx.send(early_clicked_target).await;
        }

        Ok(Some(id))
    }

    /// Dismisses a previously sent notification by ID.
    pub async fn close(&self, id: u32) -> Result<(), ThemeError> {
        if let Ok(mut reg) = self.pending.lock() {
            reg.on_close_requested(id);
        }
        self.conn
            .call_method(
                Some(NOTIFY_DEST),
                NOTIFY_PATH,
                Some(NOTIFY_IFACE),
                "CloseNotification",
                &(id,),
            )
            .await
            .map_err(|e| ThemeError::Dbus(e.to_string()))?;
        Ok(())
    }
}
