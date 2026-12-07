//! Keyboard link hints: label every URL and file path visible in the focused pane, then open
//! (or copy) the one whose label is typed. Reuses the pointer hover/click link detection.

use std::collections::HashSet;
use std::time::Instant;

use gpu_renderer::{Color, DrawList, FontWeight, Rect, TextRun, layers};
use ui_chrome::RectF;
use vt_engine::RowCellSpan;

use super::*;

/// Keys used for hint labels, home row first.
const HINT_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

#[derive(Debug, Clone)]
pub(super) struct LinkHint {
    pub label: String,
    pub target: HoveredTerminalTarget,
    pub spans: Vec<RowCellSpan>,
}

#[derive(Debug, Clone)]
pub(super) struct LinkHintState {
    pub block_key: BlockKey,
    /// Copy the link instead of opening it.
    pub copy_only: bool,
    /// Label characters typed so far.
    pub typed: String,
    pub hints: Vec<LinkHint>,
}

/// Returns `count` distinct labels of equal length (so no label is a prefix of another).
pub(super) fn hint_labels(count: usize) -> Vec<String> {
    let n = HINT_ALPHABET.len();
    let mut len = 1;
    let mut capacity = n;
    while capacity < count {
        len += 1;
        capacity *= n;
    }
    (0..count)
        .map(|mut i| {
            let mut label = vec![0u8; len];
            for slot in label.iter_mut().rev() {
                *slot = HINT_ALPHABET[i % n];
                i /= n;
            }
            String::from_utf8(label).unwrap_or_default()
        })
        .collect()
}

impl OmarexController {
    /// Labels every link in the focused pane. Does nothing when the pane shows no links.
    pub(super) fn start_link_hints(&mut self, copy_only: bool, now: Instant) {
        let Some(key) = self.focused_block_key() else {
            return;
        };
        let found = self.collect_visible_links(&key);
        if found.is_empty() {
            self.push_toast_at(
                ToastSeverity::Info,
                "No links in this pane",
                "No URL or file path is visible.".to_owned(),
                now,
            );
            return;
        }
        let hints = hint_labels(found.len())
            .into_iter()
            .zip(found)
            .map(|(label, (target, spans))| LinkHint {
                label,
                target,
                spans,
            })
            .collect();
        self.win.link_hints = Some(LinkHintState {
            block_key: key,
            copy_only,
            typed: String::new(),
            hints,
        });
        self.win.needs_redraw = true;
    }

    /// Walks the pane's visible cells and returns each distinct link once, in reading order.
    fn collect_visible_links(
        &self,
        key: &BlockKey,
    ) -> Vec<(HoveredTerminalTarget, Vec<RowCellSpan>)> {
        let Some((cols, rows)) = self.pane_store.size(key) else {
            return Vec::new();
        };
        let lines = self.pane_store.viewport_text_lines(key).unwrap_or_default();
        let mut found = Vec::new();
        let mut covered: HashSet<(u32, u16)> = HashSet::new();

        for row in 0..u32::from(rows) {
            let line = lines.get(row as usize).map(String::as_str).unwrap_or("");
            if line.trim().is_empty() {
                continue;
            }
            // Cell columns equal byte offsets only on ASCII lines; elsewhere test every cell.
            let ascii = line.is_ascii().then_some(line.as_bytes());
            let mut col = 0u16;
            while col < cols {
                let blank =
                    ascii.is_some_and(|b| b.get(usize::from(col)).is_none_or(|c| *c == b' '));
                if blank || covered.contains(&(row, col)) {
                    col += 1;
                    continue;
                }
                match self.resolve_terminal_target(key, col, row) {
                    Some((target, spans))
                        if !spans.is_empty()
                            && !matches!(target, HoveredTerminalTarget::KittyImage { .. }) =>
                    {
                        for span in &spans {
                            for c in span.start_col..span.end_col {
                                covered.insert((span.row, c));
                            }
                        }
                        let next = spans
                            .iter()
                            .filter(|s| s.row == row)
                            .map(|s| s.end_col)
                            .max()
                            .unwrap_or(col);
                        col = next.max(col + 1);
                        found.push((target, spans));
                    }
                    _ => col += 1,
                }
            }
        }
        found
    }

    /// Handles a key press while hints are shown. Every key is consumed.
    pub(super) fn handle_link_hint_key(&mut self, input: &KeyInputEvent, now: Instant) {
        let Some(state) = self.win.link_hints.as_mut() else {
            return;
        };
        self.win.needs_redraw = true;
        match input.canonical_key.as_str() {
            "escape" => {
                self.win.link_hints = None;
                return;
            }
            "backspace" => {
                state.typed.pop();
                return;
            }
            key if key.len() == 1
                && HINT_ALPHABET.contains(&key.as_bytes()[0])
                && !input.mods.ctrl
                && !input.mods.alt
                && !input.mods.super_key =>
            {
                state.typed.push_str(key);
            }
            // Modifier keys and anything else leave the hints as they are.
            _ => return,
        }

        let typed = state.typed.clone();
        let chosen = state
            .hints
            .iter()
            .find(|h| h.label == typed)
            .map(|h| h.target.clone());
        let still_possible = state.hints.iter().any(|h| h.label.starts_with(&typed));
        let (key, copy_only) = (state.block_key.clone(), state.copy_only);

        if let Some(target) = chosen {
            self.win.link_hints = None;
            if copy_only {
                if let Some(text) = target.copyable_string() {
                    if self.clipboard_enabled {
                        set_system_clipboard_text(&text);
                    }
                    self.push_toast_at(ToastSeverity::Info, "Copied to clipboard", text, now);
                }
            } else {
                self.open_terminal_target(&key, &target, false, now);
            }
        } else if !still_possible {
            self.win.link_hints = None;
        }
    }
}

/// Draws each hint's label over the first cell of its link, and underlines the link.
/// Hints that no longer match the typed prefix are hidden.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_link_hint_labels(
    state: &LinkHintState,
    content_rect: RectF,
    clip_rect: Rect,
    metrics: CellMetrics,
    scroll_y: f32,
    label_bg: Color,
    label_fg: Color,
    typed_fg: Color,
    draw_list: &mut DrawList,
) {
    let cell_w = metrics.cell_width.max(1.0);
    let cell_h = metrics.cell_height.max(1.0);
    let typed_len = state.typed.len();

    for hint in &state.hints {
        if !hint.label.starts_with(&state.typed) {
            continue;
        }
        render::emit_hovered_link_underlines(
            &hint.spans,
            content_rect,
            clip_rect,
            metrics,
            scroll_y,
            label_bg,
            draw_list,
        );
        let Some(first) = hint.spans.first() else {
            continue;
        };
        let x = content_rect.x + f32::from(first.start_col) * cell_w;
        let y = content_rect.y + first.row as f32 * cell_h + scroll_y;
        let label_w = hint.label.len() as f32 * cell_w + 4.0;

        draw_list.with_layer(layers::KITTY_ABOVE_TEXT + 6, |dl| {
            dl.with_clip(clip_rect, |dl| {
                dl.push_rect(Rect::new(x - 2.0, y, label_w, cell_h), label_bg);
                for (i, ch) in hint.label.chars().enumerate() {
                    let color = if i < typed_len { typed_fg } else { label_fg };
                    dl.push_text(
                        TextRun::new(
                            ch.to_ascii_uppercase().to_string(),
                            x + i as f32 * cell_w,
                            y,
                            metrics.font_size,
                            color,
                        )
                        .monospace()
                        .weight(FontWeight::Bold)
                        .line_height(cell_h),
                    );
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::hint_labels;

    #[test]
    fn labels_are_unique_and_never_prefix_each_other() {
        for count in [0, 1, 26, 27, 200, 700] {
            let labels = hint_labels(count);
            assert_eq!(labels.len(), count);
            let len = labels.first().map_or(0, String::len);
            assert!(labels.iter().all(|l| l.len() == len), "count {count}");
            let unique: std::collections::HashSet<_> = labels.iter().collect();
            assert_eq!(unique.len(), count, "count {count}");
        }
        assert_eq!(hint_labels(3), ["a", "s", "d"]);
        assert_eq!(hint_labels(27)[..2], ["aa", "as"]);
    }
}
