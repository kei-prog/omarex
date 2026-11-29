//! Reusable UTF-8-safe single-line text input state machine for palettes, modals, filters, and rename fields.

use std::ops::Range;

/// Validated non-empty IME composition (preedit) string displayed inline at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImePreedit {
    text: String,
    /// Optional highlighted byte range within `text` (strictly valid UTF-8 boundaries, `start <= end <= text.len()`).
    cursor_range: Option<Range<usize>>,
}

impl ImePreedit {
    /// Constructs a validated non-empty IME preedit (returns `None` for empty strings).
    #[must_use]
    pub fn new(text: String, cursor_range: Option<Range<usize>>) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let clamped = cursor_range.map(|r| {
            let start = floor_char_boundary(&text, r.start.min(text.len()));
            let end = floor_char_boundary(&text, r.end.min(text.len())).max(start);
            start..end
        });
        Some(Self {
            text,
            cursor_range: clamped,
        })
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn cursor_range(&self) -> Option<&Range<usize>> {
        self.cursor_range.as_ref()
    }
}

/// Explicit caret / non-empty selection state (structurally prevents `anchor == cursor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionState {
    Caret(usize),
    Range { anchor: usize, cursor: usize },
}

impl Default for SelectionState {
    fn default() -> Self {
        Self::Caret(0)
    }
}

impl SelectionState {
    #[must_use]
    pub const fn caret(pos: usize) -> Self {
        Self::Caret(pos)
    }

    /// Constructs a `Range` when `anchor != cursor`, collapsing equal offsets to `Caret`.
    #[must_use]
    pub const fn from_endpoints(anchor: usize, cursor: usize) -> Self {
        if anchor == cursor {
            Self::Caret(cursor)
        } else {
            Self::Range { anchor, cursor }
        }
    }

    #[must_use]
    pub const fn cursor(self) -> usize {
        match self {
            Self::Caret(c) | Self::Range { cursor: c, .. } => c,
        }
    }

    #[must_use]
    pub const fn anchor(self) -> Option<usize> {
        match self {
            Self::Caret(_) => None,
            Self::Range { anchor, .. } => Some(anchor),
        }
    }

    #[must_use]
    pub fn selected_range(self) -> Option<Range<usize>> {
        match self {
            Self::Caret(_) => None,
            Self::Range { anchor, cursor } => {
                if anchor < cursor {
                    Some(anchor..cursor)
                } else {
                    Some(cursor..anchor)
                }
            }
        }
    }
}

/// Explicit edit phase enforcing mutual exclusion between active range selection and IME composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditPhase {
    Idle(SelectionState),
    Composing { cursor: usize, preedit: ImePreedit },
}

impl Default for EditPhase {
    fn default() -> Self {
        Self::Idle(SelectionState::Caret(0))
    }
}

impl EditPhase {
    #[must_use]
    pub const fn cursor(&self) -> usize {
        match self {
            Self::Idle(sel) => sel.cursor(),
            Self::Composing { cursor, .. } => *cursor,
        }
    }

    #[must_use]
    pub fn selected_range(&self) -> Option<Range<usize>> {
        match self {
            Self::Idle(sel) => sel.selected_range(),
            Self::Composing { .. } => None,
        }
    }

    #[must_use]
    pub fn preedit(&self) -> Option<&ImePreedit> {
        match self {
            Self::Composing { preedit, .. } => Some(preedit),
            Self::Idle(_) => None,
        }
    }

    fn clear_preedit(&mut self) {
        if let Self::Composing { cursor, .. } = *self {
            *self = Self::Idle(SelectionState::Caret(cursor));
        }
    }
}

/// Explicit history navigation phase coupling `index` and `saved_draft` atomically so edits
/// never retain stale drafts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HistoryBrowse {
    #[default]
    Editing,
    Browsing {
        index: usize,
        saved_draft: String,
    },
}

/// Self-contained single-line text editing state with selection, word motion, history, and IME preedit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    phase: EditPhase,
    placeholder: String,
    history: Vec<String>,
    history_browse: HistoryBrowse,
}

impl TextInput {
    /// Creates an empty text input with the given placeholder hint.
    #[must_use]
    pub fn new(placeholder: impl Into<String>) -> Self {
        Self {
            placeholder: placeholder.into(),
            ..Self::default()
        }
    }

    /// Creates a text input pre-populated with `value` and cursor at the end.
    #[must_use]
    pub fn with_value(placeholder: impl Into<String>, value: impl Into<String>) -> Self {
        let text = value.into();
        let cursor = text.len();
        Self {
            text,
            phase: EditPhase::Idle(SelectionState::Caret(cursor)),
            placeholder: placeholder.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.phase.preedit().is_none()
    }

    #[must_use]
    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<String>) {
        self.placeholder = placeholder.into();
    }

    /// Caret byte offset within `text()`.
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.phase.cursor()
    }

    /// Current editing phase (`Idle` with caret/range selection, or `Composing` IME preedit).
    #[must_use]
    pub const fn edit_phase(&self) -> &EditPhase {
        &self.phase
    }

    /// Current history browse state (`Editing` or `Browsing { index, saved_draft }`).
    #[must_use]
    pub const fn history_browse(&self) -> &HistoryBrowse {
        &self.history_browse
    }

    /// Visual caret column in Unicode characters within [`Self::display_text`].
    #[must_use]
    pub fn cursor_char_col(&self) -> usize {
        let (display, caret_byte) = self.display_text();
        let clamped = floor_char_boundary(&display, caret_byte);
        display[..clamped].chars().count()
    }

    /// Active selection byte range `[start..end)` if non-empty.
    #[must_use]
    pub fn selected_range(&self) -> Option<Range<usize>> {
        self.phase.selected_range()
    }

    /// Active selected substring if non-empty.
    #[must_use]
    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selected_range()?;
        self.text.get(range)
    }

    /// Replaces the entire text and places the cursor at the end.
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.phase = EditPhase::Idle(SelectionState::Caret(self.text.len()));
        self.history_browse = HistoryBrowse::Editing;
    }

    /// Clears text, selection, preedit, and history browse draft.
    pub fn clear(&mut self) {
        self.text.clear();
        self.phase = EditPhase::Idle(SelectionState::Caret(0));
        self.history_browse = HistoryBrowse::Editing;
    }

    /// Selects the entire committed text.
    pub fn select_all(&mut self) {
        self.phase = EditPhase::Idle(SelectionState::from_endpoints(0, self.text.len()));
    }

    /// Clears selection without moving the caret.
    pub fn clear_selection(&mut self) {
        let cursor = self.cursor();
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
    }

    /// Inserts a single character at the caret (replacing any active selection).
    pub fn insert_char(&mut self, ch: char) {
        if matches!(ch, '\r' | '\n') {
            return;
        }
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf));
    }

    /// Inserts text at the caret (replacing any active selection and collapsing newlines to spaces).
    pub fn insert_str(&mut self, input: &str) {
        self.phase.clear_preedit();
        let deleted = self.delete_selected_internal();
        if input.is_empty() {
            if deleted {
                self.history_browse = HistoryBrowse::Editing;
            }
            return;
        }
        let mut cursor = self.cursor();
        if !input.contains(['\r', '\n']) {
            self.text.insert_str(cursor, input);
            cursor += input.len();
        } else {
            let cleaned: String = input
                .chars()
                .filter(|&c| c != '\r')
                .map(|c| if c == '\n' { ' ' } else { c })
                .collect();
            self.text.insert_str(cursor, &cleaned);
            cursor += cleaned.len();
        }
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
        self.history_browse = HistoryBrowse::Editing;
    }

    /// Pastes clipboard text into the single-line input.
    pub fn paste(&mut self, clipboard: &str) {
        self.insert_str(clipboard);
    }

    /// Copies the currently selected text (if any).
    #[must_use]
    pub fn copy(&self) -> Option<String> {
        self.selected_text().map(str::to_owned)
    }

    /// Cuts the currently selected text (if any) and returns it.
    pub fn cut(&mut self) -> Option<String> {
        let range = self.selected_range()?;
        let out = self.text.get(range.clone())?.to_owned();
        self.text.replace_range(range.clone(), "");
        self.phase = EditPhase::Idle(SelectionState::Caret(range.start));
        self.history_browse = HistoryBrowse::Editing;
        Some(out)
    }

    /// Deletes selection or the character before the caret.
    pub fn backspace(&mut self) -> bool {
        self.phase.clear_preedit();
        if self.delete_selected_internal() {
            self.history_browse = HistoryBrowse::Editing;
            return true;
        }
        let cursor = self.cursor();
        if cursor == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.text, cursor);
        self.text.replace_range(prev..cursor, "");
        self.phase = EditPhase::Idle(SelectionState::Caret(prev));
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    /// Deletes selection or the character after the caret.
    pub fn delete_forward(&mut self) -> bool {
        self.phase.clear_preedit();
        if self.delete_selected_internal() {
            self.history_browse = HistoryBrowse::Editing;
            return true;
        }
        let cursor = self.cursor();
        if cursor >= self.text.len() {
            return false;
        }
        let next = next_char_boundary(&self.text, cursor);
        self.text.replace_range(cursor..next, "");
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    /// Deletes the previous word (`Ctrl+Backspace` / `Ctrl+W`).
    pub fn delete_word_backward(&mut self) -> bool {
        self.phase.clear_preedit();
        if self.delete_selected_internal() {
            self.history_browse = HistoryBrowse::Editing;
            return true;
        }
        let cursor = self.cursor();
        let start = prev_word_boundary(&self.text, cursor);
        if start == cursor {
            return false;
        }
        self.text.replace_range(start..cursor, "");
        self.phase = EditPhase::Idle(SelectionState::Caret(start));
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    /// Deletes the next word (`Ctrl+Delete` / `Alt+D`).
    pub fn delete_word_forward(&mut self) -> bool {
        self.phase.clear_preedit();
        if self.delete_selected_internal() {
            self.history_browse = HistoryBrowse::Editing;
            return true;
        }
        let cursor = self.cursor();
        let end = next_word_boundary(&self.text, cursor);
        if end == cursor {
            return false;
        }
        self.text.replace_range(cursor..end, "");
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    /// Deletes from the start of the input to the caret (`Ctrl+U`).
    pub fn delete_to_line_start(&mut self) -> bool {
        self.phase.clear_preedit();
        let cursor = self.cursor();
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
        if cursor == 0 {
            return false;
        }
        self.text.replace_range(0..cursor, "");
        self.phase = EditPhase::Idle(SelectionState::Caret(0));
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    /// Deletes from the caret to the end of the input (`Ctrl+K`).
    pub fn delete_to_line_end(&mut self) -> bool {
        self.phase.clear_preedit();
        let cursor = self.cursor();
        self.phase = EditPhase::Idle(SelectionState::Caret(cursor));
        if cursor >= self.text.len() {
            return false;
        }
        self.text.truncate(cursor);
        self.history_browse = HistoryBrowse::Editing;
        true
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        if !extend_selection && let Some(range) = self.selected_range() {
            self.phase = EditPhase::Idle(SelectionState::Caret(range.start));
            return;
        }
        let next = prev_char_boundary(&self.text, self.cursor());
        self.apply_motion(next, extend_selection);
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        if !extend_selection && let Some(range) = self.selected_range() {
            self.phase = EditPhase::Idle(SelectionState::Caret(range.end));
            return;
        }
        let next = next_char_boundary(&self.text, self.cursor());
        self.apply_motion(next, extend_selection);
    }

    pub fn move_word_left(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        let next = prev_word_boundary(&self.text, self.cursor());
        self.apply_motion(next, extend_selection);
    }

    pub fn move_word_right(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        let next = next_word_boundary(&self.text, self.cursor());
        self.apply_motion(next, extend_selection);
    }

    pub fn move_home(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        self.apply_motion(0, extend_selection);
    }

    pub fn move_end(&mut self, extend_selection: bool) {
        self.phase.clear_preedit();
        let end = self.text.len();
        self.apply_motion(end, extend_selection);
    }

    /// Moves the caret to the closest valid UTF-8 boundary at or before `byte_index`.
    pub fn set_cursor_byte(&mut self, byte_index: usize, extend_selection: bool) {
        self.phase.clear_preedit();
        let clamped = floor_char_boundary(&self.text, byte_index.min(self.text.len()));
        self.apply_motion(clamped, extend_selection);
    }

    /// Updates IME preedit text (empty string clears active preedit; non-empty preedit replaces any selection).
    pub fn set_preedit(&mut self, text: String, cursor_range: Option<Range<usize>>) {
        let Some(preedit) = ImePreedit::new(text, cursor_range) else {
            self.clear_preedit();
            return;
        };
        // Starting composition clears any active selection so preedit and selection never coexist.
        let cursor = self.cursor();
        self.phase = EditPhase::Composing { cursor, preedit };
    }

    /// Commits IME text (replacing any preedit and active selection).
    pub fn commit_preedit(&mut self, committed: &str) {
        self.phase.clear_preedit();
        self.insert_str(committed);
    }

    pub fn clear_preedit(&mut self) {
        self.phase.clear_preedit();
    }

    #[must_use]
    pub fn preedit(&self) -> Option<&ImePreedit> {
        self.phase.preedit()
    }

    /// Returns the combined visual string (committed text with active IME preedit spliced in)
    /// and the visual caret byte offset.
    #[must_use]
    pub fn display_text(&self) -> (String, usize) {
        let EditPhase::Composing { cursor, preedit } = &self.phase else {
            return (self.text.clone(), self.cursor());
        };
        let mut combined = String::with_capacity(self.text.len() + preedit.text.len());
        combined.push_str(&self.text[..*cursor]);
        combined.push_str(&preedit.text);
        combined.push_str(&self.text[*cursor..]);
        let preedit_caret = preedit
            .cursor_range
            .as_ref()
            .map_or(preedit.text.len(), |r| r.end);
        (combined, *cursor + preedit_caret)
    }

    /// Records a submitted value into input history (deduplicating consecutive identical entries).
    pub fn push_history(&mut self, entry: impl Into<String>) {
        let entry = entry.into();
        if entry.is_empty() {
            return;
        }
        if self.history.last().is_some_and(|last| last == &entry) {
            self.history_browse = HistoryBrowse::Editing;
            return;
        }
        self.history.push(entry);
        self.history_browse = HistoryBrowse::Editing;
    }

    /// Navigates backward into input history, preserving any unsent draft.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_state = match std::mem::take(&mut self.history_browse) {
            HistoryBrowse::Editing => HistoryBrowse::Browsing {
                index: self.history.len() - 1,
                saved_draft: self.text.clone(),
            },
            HistoryBrowse::Browsing {
                index: 0,
                saved_draft,
            } => {
                self.history_browse = HistoryBrowse::Browsing {
                    index: 0,
                    saved_draft,
                };
                return false;
            }
            HistoryBrowse::Browsing { index, saved_draft } => HistoryBrowse::Browsing {
                index: index - 1,
                saved_draft,
            },
        };
        let HistoryBrowse::Browsing { index, .. } = &next_state else {
            return false;
        };
        let Some(entry) = self.history.get(*index) else {
            self.history_browse = HistoryBrowse::Editing;
            return false;
        };
        self.text = entry.clone();
        self.phase = EditPhase::Idle(SelectionState::Caret(self.text.len()));
        self.history_browse = next_state;
        true
    }

    /// Navigates forward through input history, restoring the saved draft at the end.
    pub fn history_next(&mut self) -> bool {
        let HistoryBrowse::Browsing { index, saved_draft } =
            std::mem::take(&mut self.history_browse)
        else {
            return false;
        };
        if let Some(next_entry) = self.history.get(index + 1) {
            self.text = next_entry.clone();
            self.history_browse = HistoryBrowse::Browsing {
                index: index + 1,
                saved_draft,
            };
        } else {
            self.text = saved_draft;
            self.history_browse = HistoryBrowse::Editing;
        }
        self.phase = EditPhase::Idle(SelectionState::Caret(self.text.len()));
        true
    }

    /// Applies an autocomplete replacement over `replace_range` (clamped to char boundaries)
    /// and places the caret directly after the inserted completion.
    pub fn apply_completion(&mut self, replacement: &str, replace_range: Range<usize>) {
        let start = floor_char_boundary(&self.text, replace_range.start.min(self.text.len()));
        let end =
            floor_char_boundary(&self.text, replace_range.end.min(self.text.len())).max(start);
        self.text.replace_range(start..end, replacement);
        self.phase = EditPhase::Idle(SelectionState::Caret(start + replacement.len()));
        self.history_browse = HistoryBrowse::Editing;
    }

    fn delete_selected_internal(&mut self) -> bool {
        let Some(range) = self.selected_range() else {
            return false;
        };
        self.text.replace_range(range.clone(), "");
        self.phase = EditPhase::Idle(SelectionState::Caret(range.start));
        true
    }

    fn apply_motion(&mut self, next_cursor: usize, extend_selection: bool) {
        let next_sel = if extend_selection {
            let anchor = match self.phase {
                EditPhase::Idle(sel) => sel.anchor().unwrap_or_else(|| sel.cursor()),
                EditPhase::Composing { cursor, .. } => cursor,
            };
            SelectionState::from_endpoints(anchor, next_cursor)
        } else {
            SelectionState::Caret(next_cursor)
        };
        self.phase = EditPhase::Idle(next_sel);
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let clamped = floor_char_boundary(s, idx);
    if clamped == 0 {
        return 0;
    }
    s[..clamped]
        .char_indices()
        .next_back()
        .map_or(0, |(pos, _)| pos)
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let clamped = floor_char_boundary(s, idx);
    let Some(ch) = s[clamped..].chars().next() else {
        return s.len();
    };
    clamped + ch.len_utf8()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut pos = floor_char_boundary(s, idx);
    // Skip trailing whitespace / punctuation before the word.
    while pos > 0 {
        let prev = prev_char_boundary(s, pos);
        let Some(ch) = s[prev..pos].chars().next() else {
            break;
        };
        if is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    // Consume word characters.
    while pos > 0 {
        let prev = prev_char_boundary(s, pos);
        let Some(ch) = s[prev..pos].chars().next() else {
            break;
        };
        if !is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    pos
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let mut pos = floor_char_boundary(s, idx);
    // Skip leading non-word chars.
    while pos < s.len() {
        let next = next_char_boundary(s, pos);
        let Some(ch) = s[pos..next].chars().next() else {
            break;
        };
        if is_word_char(ch) {
            break;
        }
        pos = next;
    }
    // Consume word chars.
    while pos < s.len() {
        let next = next_char_boundary(s, pos);
        let Some(ch) = s[pos..next].chars().next() else {
            break;
        };
        if !is_word_char(ch) {
            break;
        }
        pos = next;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::{EditPhase, HistoryBrowse, SelectionState, TextInput};

    #[test]
    fn utf8_editing_and_selection_never_panic() {
        let mut input = TextInput::new("Filter threads");
        input.insert_str("Übung 🚀 café");
        assert_eq!(input.text(), "Übung 🚀 café");
        assert_eq!(input.cursor(), input.text().len());

        input.move_word_left(true);
        assert_eq!(input.selected_text(), Some("café"));
        assert_eq!(input.cut().as_deref(), Some("café"));
        assert_eq!(input.text(), "Übung 🚀 ");

        input.backspace();
        input.backspace();
        assert_eq!(input.text(), "Übung ");
        input.move_home(false);
        input.move_right(true);
        assert_eq!(input.selected_text(), Some("Ü"));
        input.insert_str("Ae");
        assert_eq!(input.text(), "Aebung ");
    }

    #[test]
    fn word_and_line_deletions_work() {
        let mut input = TextInput::with_value("Cmd", "git switch -c feat/omarex");
        input.delete_word_backward();
        assert_eq!(input.text(), "git switch -c feat/");
        input.move_home(false);
        input.move_word_right(false);
        assert_eq!(input.cursor(), 3);
        input.delete_word_forward();
        assert_eq!(input.text(), "git -c feat/");
        input.delete_to_line_end();
        assert_eq!(input.text(), "git");
        input.insert_str(" status");
        input.delete_to_line_start();
        assert_eq!(input.text(), "");
    }

    #[test]
    fn paste_strips_newlines_and_replaces_selection() {
        let mut input = TextInput::with_value("", "hello world");
        input.select_all();
        input.paste("line1\r\nline2\n");
        assert_eq!(input.text(), "line1 line2 ");
    }

    #[test]
    fn ime_preedit_clears_selection_and_commits_cleanly() {
        let mut input = TextInput::with_value("", "ab");
        input.select_all();
        assert!(matches!(
            input.edit_phase(),
            EditPhase::Idle(SelectionState::Range { .. })
        ));
        input.move_left(false);
        input.move_right(true);
        input.set_preedit("かん".into(), Some(0..3));
        // Active selection is cleared when entering Composing phase.
        assert!(input.selected_range().is_none());
        assert!(matches!(input.edit_phase(), EditPhase::Composing { .. }));
        let (display, caret) = input.display_text();
        assert_eq!(display, "aかんb");
        assert_eq!(caret, 1 + 3);

        input.commit_preedit("漢");
        assert_eq!(input.text(), "a漢b");
        assert!(input.preedit().is_none());
    }

    #[test]
    fn history_and_completion_preserve_and_drop_draft_cleanly() {
        let mut input = TextInput::new("");
        input.push_history("first");
        input.push_history("second");
        input.push_history("second"); // deduped
        input.insert_str("draft");

        assert!(input.history_prev());
        assert_eq!(input.text(), "second");
        assert!(matches!(
            input.history_browse(),
            HistoryBrowse::Browsing { .. }
        ));
        assert!(input.history_prev());
        assert_eq!(input.text(), "first");
        assert!(!input.history_prev());

        assert!(input.history_next());
        assert_eq!(input.text(), "second");
        assert!(input.history_next());
        assert_eq!(input.text(), "draft");
        assert_eq!(input.history_browse(), &HistoryBrowse::Editing);
        assert!(!input.history_next());

        // Editing while browsing immediately drops the saved draft.
        assert!(input.history_prev());
        input.insert_str(" edited");
        assert_eq!(input.history_browse(), &HistoryBrowse::Editing);
        assert!(!input.history_next());

        input.set_text("/sn");
        input.apply_completion("/snooze ", 0..3);
        assert_eq!(input.text(), "/snooze ");
        assert_eq!(input.cursor(), 8);
    }
}
