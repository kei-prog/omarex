//! Native `rex.ui` (`client_prompt_requested` / `client_prompt_ended`) prompt state
//! machine producing unordered Rex API rev 24 `client.reply` payloads.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};

/// All 16 official `rex.ui.pick` icon names (`docs/protocol-spec.md §6.3`),
/// plus graceful handling for unknown future names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PromptIcon {
    Document,
    Folder,
    Branch,
    Terminal,
    Code,
    Server,
    Database,
    Package,
    Globe,
    Link,
    Person,
    Tag,
    Clock,
    Star,
    Gear,
    Plus,
    Unknown(String),
}

impl PromptIcon {
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "document" => Self::Document,
            "folder" => Self::Folder,
            "branch" => Self::Branch,
            "terminal" => Self::Terminal,
            "code" => Self::Code,
            "server" => Self::Server,
            "database" => Self::Database,
            "package" => Self::Package,
            "globe" => Self::Globe,
            "link" => Self::Link,
            "person" => Self::Person,
            "tag" => Self::Tag,
            "clock" => Self::Clock,
            "star" => Self::Star,
            "gear" => Self::Gear,
            "plus" => Self::Plus,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Document => "document",
            Self::Folder => "folder",
            Self::Branch => "branch",
            Self::Terminal => "terminal",
            Self::Code => "code",
            Self::Server => "server",
            Self::Database => "database",
            Self::Package => "package",
            Self::Globe => "globe",
            Self::Link => "link",
            Self::Person => "person",
            Self::Tag => "tag",
            Self::Clock => "clock",
            Self::Star => "star",
            Self::Gear => "gear",
            Self::Plus => "plus",
            Self::Unknown(s) => s.as_str(),
        }
    }

    /// Returns `true` if this is one of the 16 official Rex UI icons.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }
}

/// Wire item inside `client_prompt_requested.prompt.items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptItem {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub selected: bool,
}

impl PromptItem {
    /// Display title (falls back to `id` per Rex spec when `title` is empty).
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            &self.id
        } else {
            &self.title
        }
    }

    pub fn parsed_icon(&self) -> Option<PromptIcon> {
        self.icon.as_deref().map(PromptIcon::from_name)
    }
}

/// Wire `prompt` object inside `client_prompt_requested`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSpec {
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
    #[serde(default)]
    pub multiple: bool,
    #[serde(default)]
    pub allow_other: bool,
    #[serde(default)]
    pub items: Option<Vec<PromptItem>>,
}

/// Wire `client_prompt_requested` server event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptRequest {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub prompt: PromptSpec,
    pub timeout_ms: u64,
}

/// Wire `client_prompt_ended` server event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptEndedEvent {
    pub call_id: String,
    pub reason: String,
}

/// Wire error body for `client.reply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientReplyError {
    pub code: String,
    pub message: String,
}

/// Maximum server-specified prompt timeout (24 hours) so `Instant + Duration` can never overflow.
pub const MAX_PROMPT_TIMEOUT_MS: u64 = 86_400_000;

/// Validated mutually-exclusive body of a [`ClientReplyPayload`].
#[derive(Debug, Clone, PartialEq)]
pub enum ClientReplyBody {
    Ok(serde_json::Value),
    Err(ClientReplyError),
}

/// Exact Rex API rev 24 `client.reply` payload.
///
/// **CRITICAL:** `client.reply` is strictly **unordered** on the Rex control connection
/// so interactive `rex.ui` prompts and `client_call_requested` proxies never deadlock
/// behind an in-flight ordered `client.action` RPC (`docs/protocol-spec.md §3.2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientReplyPayload {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ClientReplyError>,
}

impl ClientReplyPayload {
    /// Always `true` — callers must dispatch `client.reply` on the unordered lane.
    pub const UNORDERED: bool = true;

    pub const fn is_unordered(&self) -> bool {
        Self::UNORDERED
    }

    pub fn from_body(call_id: impl Into<String>, body: ClientReplyBody) -> Self {
        match body {
            ClientReplyBody::Ok(val) => Self::ok_value(call_id, val),
            ClientReplyBody::Err(err) => Self {
                call_id: call_id.into(),
                result: None,
                error: Some(err),
            },
        }
    }

    pub fn body(&self) -> Result<ClientReplyBody, &'static str> {
        match (&self.result, &self.error) {
            (Some(_), Some(_)) => Err("client.reply cannot contain both result and error"),
            (None, None) => Err("client.reply must contain either result or error"),
            (Some(v), None) => Ok(ClientReplyBody::Ok(v.clone())),
            (None, Some(e)) => Ok(ClientReplyBody::Err(e.clone())),
        }
    }

    pub fn ok_value(call_id: impl Into<String>, result: serde_json::Value) -> Self {
        Self {
            call_id: call_id.into(),
            result: Some(result),
            error: None,
        }
    }

    pub fn input_text(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::ok_value(call_id, serde_json::json!({ "text": text.into() }))
    }

    pub fn picked_ids(call_id: impl Into<String>, ids: Vec<String>) -> Self {
        Self::ok_value(call_id, serde_json::json!({ "ids": ids }))
    }

    pub fn cancelled(call_id: impl Into<String>) -> Self {
        Self::ok_value(call_id, serde_json::json!({ "cancelled": true }))
    }

    pub fn error(
        call_id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            result: None,
            error: Some(ClientReplyError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }

    pub fn not_supported(call_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::error(call_id, "not_supported", message)
    }

    pub fn busy(call_id: impl Into<String>) -> Self {
        Self::error(call_id, "busy", "another prompt is already open")
    }

    pub fn refused(call_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::error(call_id, "refused", message)
    }
}

/// Supported prompt presentation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Input,
    Pick,
}

/// Filtered pick row for rendering inside the modal palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredPromptRow {
    pub original_index: usize,
    pub score: u32,
    pub checked: bool,
}

/// Explicit prompt body state machine making illegal flag combinations
/// (`Input` + `multiple`/`allow_other`, `Pick` + `multiple && allow_other`) unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptBody {
    Input {
        text: String,
    },
    PickSingle {
        filter_text: String,
        items: Vec<PromptItem>,
        allow_other: bool,
        filtered: Vec<FilteredPromptRow>,
        focused_row: usize,
    },
    PickMultiple {
        filter_text: String,
        items: Vec<PromptItem>,
        checked_ids: HashSet<String>,
        filtered: Vec<FilteredPromptRow>,
        focused_row: usize,
    },
}

/// Active interactive `rex.ui` modal state backed by explicit [`PromptBody`].
#[derive(Debug, Clone)]
pub struct PromptSession {
    pub call_id: String,
    pub action: Option<String>,
    pub title: String,
    pub placeholder: String,
    pub confirm_label: String,
    pub deadline: Instant,
    pub timeout_ms: u64,
    body: PromptBody,
}

impl PromptSession {
    /// Creates a live [`PromptSession`] from a validated `client_prompt_requested`.
    ///
    /// Bounds `timeout_ms` to [`MAX_PROMPT_TIMEOUT_MS`] and uses `checked_add` so huge wire
    /// timeouts can never panic `Instant::add`.
    pub fn from_request(req: PromptRequest, now: Instant) -> Result<Self, ClientReplyPayload> {
        let kind = match req.prompt.kind.as_str() {
            "input" => PromptKind::Input,
            "pick" => PromptKind::Pick,
            unknown => {
                return Err(ClientReplyPayload::not_supported(
                    req.call_id,
                    format!("unsupported prompt kind `{unknown}`"),
                ));
            }
        };

        let items = req.prompt.items.unwrap_or_default();
        let input_text = req.prompt.value.unwrap_or_default();
        let placeholder = req.prompt.placeholder.unwrap_or_default();
        let confirm_label = req.prompt.confirm.unwrap_or_else(|| "OK".to_owned());
        let clamped_timeout_ms = req.timeout_ms.min(MAX_PROMPT_TIMEOUT_MS);
        let deadline = now
            .checked_add(Duration::from_millis(clamped_timeout_ms))
            .unwrap_or(now);

        let body = match kind {
            PromptKind::Input => PromptBody::Input { text: input_text },
            PromptKind::Pick if req.prompt.multiple => {
                let checked_ids: HashSet<String> = items
                    .iter()
                    .filter(|item| item.selected)
                    .map(|item| item.id.clone())
                    .collect();
                let filtered = compute_filtered_rows(&items, &input_text, &checked_ids);
                PromptBody::PickMultiple {
                    filter_text: input_text,
                    items,
                    checked_ids,
                    filtered,
                    focused_row: 0,
                }
            }
            PromptKind::Pick => {
                let empty_checked = HashSet::new();
                let filtered = compute_filtered_rows(&items, &input_text, &empty_checked);
                PromptBody::PickSingle {
                    filter_text: input_text,
                    items,
                    allow_other: req.prompt.allow_other,
                    filtered,
                    focused_row: 0,
                }
            }
        };

        Ok(Self {
            call_id: req.call_id,
            action: req.action,
            title: req.prompt.title,
            placeholder,
            confirm_label,
            deadline,
            timeout_ms: clamped_timeout_ms,
            body,
        })
    }

    /// Returns the explicit illegal-state-free [`PromptBody`].
    pub fn body(&self) -> &PromptBody {
        &self.body
    }

    /// Returns the clamped focus index within `0..visible_row_count()`.
    fn effective_focused_row(&self) -> usize {
        let count = self.visible_row_count();
        if count == 0 {
            return 0;
        }
        match &self.body {
            PromptBody::Input { .. } => 0,
            PromptBody::PickSingle { focused_row, .. }
            | PromptBody::PickMultiple { focused_row, .. } => (*focused_row).min(count - 1),
        }
    }

    /// Remaining milliseconds until server prompt timeout.
    pub fn remaining_ms(&self, now: Instant) -> u64 {
        self.deadline
            .checked_duration_since(now)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// Sets focus to `row` clamped within `0..visible_row_count()`.
    pub fn set_focused_row(&mut self, row: usize) {
        let count = self.visible_row_count();
        let clamped = if count == 0 { 0 } else { row.min(count - 1) };
        match &mut self.body {
            PromptBody::Input { .. } => {}
            PromptBody::PickSingle { focused_row, .. }
            | PromptBody::PickMultiple { focused_row, .. } => {
                *focused_row = clamped;
            }
        }
    }

    /// Updates input/filter text and re-runs fuzzy filtering for `pick` prompts.
    pub fn set_input_text(&mut self, text: impl Into<String>) {
        let next = text.into();
        match &mut self.body {
            PromptBody::Input { text } => {
                *text = next;
            }
            PromptBody::PickSingle {
                filter_text,
                items,
                filtered,
                focused_row,
                ..
            } => {
                *filter_text = next;
                let empty = HashSet::new();
                *filtered = compute_filtered_rows(items, filter_text, &empty);
                *focused_row = 0;
            }
            PromptBody::PickMultiple {
                filter_text,
                items,
                checked_ids,
                filtered,
                focused_row,
            } => {
                *filter_text = next;
                *filtered = compute_filtered_rows(items, filter_text, checked_ids);
                *focused_row = 0;
            }
        }
    }

    /// Filtered rows for `pick` mode (in exact server order when filter is empty).
    pub fn filtered_rows(&self) -> &[FilteredPromptRow] {
        match &self.body {
            PromptBody::Input { .. } => &[],
            PromptBody::PickSingle { filtered, .. } | PromptBody::PickMultiple { filtered, .. } => {
                filtered
            }
        }
    }

    /// Moves focus down/up within visible rows (including optional `allow_other` row).
    pub fn move_focus(&mut self, delta: isize) {
        let count = self.visible_row_count();
        if count == 0 {
            self.set_focused_row(0);
            return;
        }
        let current = self.effective_focused_row();
        let next = (current as isize + delta).rem_euclid(count as isize) as usize;
        self.set_focused_row(next);
    }

    /// Returns `true` when the dedicated `allow_other` custom-text row should be displayed.
    pub fn has_other_row(&self) -> bool {
        match &self.body {
            PromptBody::PickSingle {
                allow_other,
                filter_text,
                ..
            } => *allow_other && !filter_text.is_empty(),
            PromptBody::Input { .. } | PromptBody::PickMultiple { .. } => false,
        }
    }

    pub fn visible_row_count(&self) -> usize {
        self.filtered_rows().len() + usize::from(self.has_other_row())
    }

    /// Toggles checkbox selection of the focused item in `multiple` pick mode (`Space`).
    pub fn toggle_focused_selection(&mut self) -> bool {
        let idx = self.effective_focused_row();
        match &mut self.body {
            PromptBody::PickMultiple {
                items,
                checked_ids,
                filtered,
                focused_row,
                ..
            } => {
                *focused_row = idx;
                let Some(row) = filtered.get_mut(idx) else {
                    return false;
                };
                let id = items[row.original_index].id.clone();
                if !checked_ids.remove(&id) {
                    checked_ids.insert(id);
                    row.checked = true;
                } else {
                    row.checked = false;
                }
                true
            }
            PromptBody::Input { .. } | PromptBody::PickSingle { .. } => false,
        }
    }

    /// Handles `Enter` in the modal with explicit expiry checking (`PromptAndProxyLifecycle.tla`).
    pub fn submit_enter_at(&mut self, now: Instant) -> Option<ClientReplyPayload> {
        if self.is_expired(now) {
            return None;
        }
        let idx = self.effective_focused_row();
        match &self.body {
            PromptBody::Input { text } => Some(ClientReplyPayload::input_text(
                self.call_id.clone(),
                text.clone(),
            )),
            PromptBody::PickMultiple { .. } => {
                self.toggle_focused_selection();
                None
            }
            PromptBody::PickSingle {
                filter_text,
                items,
                allow_other,
                filtered,
                ..
            } => {
                if let Some(row) = filtered.get(idx) {
                    let id = items[row.original_index].id.clone();
                    return Some(ClientReplyPayload::picked_ids(
                        self.call_id.clone(),
                        vec![id],
                    ));
                }
                if *allow_other && !filter_text.is_empty() {
                    return Some(ClientReplyPayload::input_text(
                        self.call_id.clone(),
                        filter_text.clone(),
                    ));
                }
                None
            }
        }
    }

    /// Handles `Ctrl+Enter` / Confirm button with explicit expiry checking.
    pub fn submit_confirm_at(&self, now: Instant) -> Option<ClientReplyPayload> {
        if self.is_expired(now) {
            return None;
        }
        let idx = self.effective_focused_row();
        match &self.body {
            PromptBody::Input { text } => Some(ClientReplyPayload::input_text(
                self.call_id.clone(),
                text.clone(),
            )),
            PromptBody::PickMultiple {
                items, checked_ids, ..
            } => {
                let ids = items
                    .iter()
                    .filter(|item| checked_ids.contains(&item.id))
                    .map(|item| item.id.clone())
                    .collect();
                Some(ClientReplyPayload::picked_ids(self.call_id.clone(), ids))
            }
            PromptBody::PickSingle {
                filter_text,
                items,
                allow_other,
                filtered,
                ..
            } => {
                if let Some(row) = filtered.get(idx) {
                    let id = items[row.original_index].id.clone();
                    return Some(ClientReplyPayload::picked_ids(
                        self.call_id.clone(),
                        vec![id],
                    ));
                }
                if *allow_other && !filter_text.is_empty() {
                    return Some(ClientReplyPayload::input_text(
                        self.call_id.clone(),
                        filter_text.clone(),
                    ));
                }
                None
            }
        }
    }

    /// Explicitly submits custom typed text when `allow_other == true` and not expired.
    pub fn submit_other_text_at(&self, now: Instant) -> Option<ClientReplyPayload> {
        if self.is_expired(now) {
            return None;
        }
        match &self.body {
            PromptBody::PickSingle {
                allow_other: true,
                filter_text,
                ..
            } => Some(ClientReplyPayload::input_text(
                self.call_id.clone(),
                filter_text.clone(),
            )),
            _ => None,
        }
    }

    /// Handles `Esc` / backdrop dismiss with explicit expiry checking.
    pub fn cancel_at(&self, now: Instant) -> Option<ClientReplyPayload> {
        if self.is_expired(now) {
            None
        } else {
            Some(ClientReplyPayload::cancelled(self.call_id.clone()))
        }
    }
}

fn compute_filtered_rows(
    items: &[PromptItem],
    input_text: &str,
    checked_ids: &HashSet<String>,
) -> Vec<FilteredPromptRow> {
    let query = input_text.trim();
    if query.is_empty() {
        return items
            .iter()
            .enumerate()
            .map(|(idx, item)| FilteredPromptRow {
                original_index: idx,
                score: 0,
                checked: checked_ids.contains(&item.id),
            })
            .collect();
    }

    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let mut haystack = String::with_capacity(
            item.display_title().len()
                + item.subtitle.as_deref().map_or(0, str::len)
                + item.detail.as_deref().map_or(0, str::len)
                + item.id.len()
                + 4,
        );
        haystack.push_str(item.display_title());
        if let Some(sub) = &item.subtitle {
            haystack.push(' ');
            haystack.push_str(sub);
        }
        if let Some(det) = &item.detail {
            haystack.push(' ');
            haystack.push_str(det);
        }
        if !item.title.is_empty() {
            haystack.push(' ');
            haystack.push_str(&item.id);
        }
        buf.clear();
        if let Some(score) = pattern.score(Utf32Str::new(&haystack, &mut buf), &mut matcher) {
            scored.push(FilteredPromptRow {
                original_index: idx,
                score,
                checked: checked_ids.contains(&item.id),
            });
        }
    }

    // Highest fuzzy score first; break ties preserving original server order.
    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.original_index.cmp(&b.original_index))
    });
    scored
}

/// Outcome of handling an incoming `client_prompt_requested` event.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptOpenOutcome {
    /// Prompt opened in the modal UI; wait for user interaction or `client_prompt_ended`.
    Opened,
    /// Prompt could not be opened (`not_supported` or `busy`); send this reply immediately.
    ImmediateReply(ClientReplyPayload),
}

/// Explicit state of [`PromptManager`] (`PromptAndProxyLifecycle.tla`).
#[derive(Debug, Default)]
pub enum PromptManagerState {
    #[default]
    Idle,
    Open(Box<PromptSession>),
}

/// Coordinates at most one active `rex.ui` modal prompt with multi-client dismissal,
/// automatic expiry on incoming requests/submissions, and at-most-once reply guarantees.
#[derive(Debug, Default)]
pub struct PromptManager {
    state: PromptManagerState,
}

impl PromptManager {
    pub fn new() -> Self {
        Self {
            state: PromptManagerState::Idle,
        }
    }

    pub fn state(&self) -> &PromptManagerState {
        &self.state
    }

    pub fn active(&self) -> Option<&PromptSession> {
        match &self.state {
            PromptManagerState::Open(s) => Some(s),
            PromptManagerState::Idle => None,
        }
    }

    pub fn active_mut(&mut self) -> Option<&mut PromptSession> {
        match &mut self.state {
            PromptManagerState::Open(s) => Some(s),
            PromptManagerState::Idle => None,
        }
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, PromptManagerState::Open(_))
    }

    /// Accepts an incoming `client_prompt_requested` event.
    ///
    /// Automatically expires any stale active prompt whose deadline has already passed (`now`)
    /// before checking busy state (`PromptAndProxyLifecycle.tla`: `ExpiredPromptNeverBlocksNewPrompt`).
    pub fn on_prompt_requested(&mut self, req: PromptRequest, now: Instant) -> PromptOpenOutcome {
        let _ = self.check_timeout(now);
        if matches!(self.state, PromptManagerState::Open(_)) {
            return PromptOpenOutcome::ImmediateReply(ClientReplyPayload::busy(req.call_id));
        }
        match PromptSession::from_request(req, now) {
            Ok(session) => {
                self.state = PromptManagerState::Open(Box::new(session));
                PromptOpenOutcome::Opened
            }
            Err(reply) => PromptOpenOutcome::ImmediateReply(reply),
        }
    }

    /// Handles `client_prompt_ended` (another client answered, cancelled, or timed out).
    /// Closes the modal cleanly **without** sending `client.reply`.
    pub fn on_prompt_ended(&mut self, event: &PromptEndedEvent) -> bool {
        if matches!(&self.state, PromptManagerState::Open(s) if s.call_id == event.call_id) {
            self.state = PromptManagerState::Idle;
            true
        } else {
            false
        }
    }

    /// Auto-dismisses the active prompt if `timeout_ms` has elapsed (no reply needed after server timeout).
    pub fn check_timeout(&mut self, now: Instant) -> bool {
        if matches!(&self.state, PromptManagerState::Open(s) if s.is_expired(now)) {
            self.state = PromptManagerState::Idle;
            true
        } else {
            false
        }
    }

    /// Completes the active prompt on `Enter` at `now`:
    /// - If expired, auto-dismisses without emitting a reply (`NoReplyAfterExpiry`).
    /// - If a reply is produced, atomically transitions `Open -> Idle` (`AtMostOneReplyPerPrompt`).
    pub fn submit_enter_at(&mut self, now: Instant) -> Option<ClientReplyPayload> {
        if self.check_timeout(now) {
            return None;
        }
        let reply = match &mut self.state {
            PromptManagerState::Open(s) => s.submit_enter_at(now)?,
            PromptManagerState::Idle => return None,
        };
        self.state = PromptManagerState::Idle;
        Some(reply)
    }

    /// Completes the active prompt on `Ctrl+Enter` / Confirm button at `now`.
    pub fn submit_confirm_at(&mut self, now: Instant) -> Option<ClientReplyPayload> {
        if self.check_timeout(now) {
            return None;
        }
        let reply = match &self.state {
            PromptManagerState::Open(s) => s.submit_confirm_at(now)?,
            PromptManagerState::Idle => return None,
        };
        self.state = PromptManagerState::Idle;
        Some(reply)
    }

    /// Submits custom `allow_other` text at `now`, atomically closing the active prompt so
    /// a second reply can never be produced (`AtMostOneReplyPerPrompt`).
    pub fn submit_other_text_at(&mut self, now: Instant) -> Option<ClientReplyPayload> {
        if self.check_timeout(now) {
            return None;
        }
        let reply = match &self.state {
            PromptManagerState::Open(s) => s.submit_other_text_at(now)?,
            PromptManagerState::Idle => return None,
        };
        self.state = PromptManagerState::Idle;
        Some(reply)
    }

    /// Cancels the active prompt (`Esc` / backdrop click) at `now`:
    /// auto-dismisses without replying if already expired, else consumes `Open -> Idle` and returns `cancelled`.
    pub fn cancel_at(&mut self, now: Instant) -> Option<ClientReplyPayload> {
        if self.check_timeout(now) {
            return None;
        }
        let prev = std::mem::replace(&mut self.state, PromptManagerState::Idle);
        match prev {
            PromptManagerState::Open(s) => s.cancel_at(now),
            PromptManagerState::Idle => None,
        }
    }
}
