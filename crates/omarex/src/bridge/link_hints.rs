//! Keyboard link hints: label every URL and file path visible in the focused pane, then open
//! (or copy) the one whose label is typed. Reuses the pointer hover/click link detection.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use gpu_renderer::{Color, DrawList, FontWeight, Rect, TextRun, layers};
use ui_chrome::{RectF, ResolvedTarget, classify_uri, detect_all_links_in_lines};
use vt_engine::RowCellSpan;

use super::viewer::looks_like_remote_file_path;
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

    /// Scans the pane's visible viewport in one pass and returns each distinct link once, in
    /// reading order (top-to-bottom, left-to-right).
    fn collect_visible_links(
        &mut self,
        key: &BlockKey,
    ) -> Vec<(HoveredTerminalTarget, Vec<RowCellSpan>)> {
        let Ok(snapshot) = self.pane_store.viewport_link_snapshot(key) else {
            return Vec::new();
        };

        let is_local = self.is_block_local(key);
        let block_pwd = self
            .workspace
            .block(key)
            .and_then(|b| b.pwd.as_deref())
            .and_then(normalize_osc7_pwd)
            .or_else(|| {
                self.pane_store
                    .pwd(key)
                    .as_deref()
                    .and_then(normalize_osc7_pwd)
            });
        let cwd_path = if is_local {
            block_pwd
                .as_deref()
                .or(self.default_working_dir.as_deref())
                .map(PathBuf::from)
        } else {
            None
        };

        let mut exists_cache: HashMap<PathBuf, bool> = HashMap::new();
        let mut found: Vec<(HoveredTerminalTarget, Vec<RowCellSpan>)> = Vec::new();
        let mut covered: HashSet<(u32, u16)> = HashSet::new();

        // 1. Explicit OSC 8 hyperlinks always take priority over plain text on the same cells.
        for osc8 in &snapshot.osc8_spans {
            let trimmed = osc8.uri.trim();
            if trimmed.is_empty() {
                continue;
            }
            let classified = classify_uri(trimmed);
            let target = match &classified {
                ResolvedTarget::ThreadLink { uri } => {
                    Some(HoveredTerminalTarget::ThreadLink(uri.clone()))
                }
                ResolvedTarget::ExternalUrl { url } => {
                    Some(HoveredTerminalTarget::Url(url.clone()))
                }
                _ => {
                    if let Some(raw_path) = classified.path() {
                        let line = classified.line();
                        let column = classified.col();
                        if is_local {
                            self.resolve_local_file_path(raw_path, block_pwd.as_deref())
                                .filter(|resolved| {
                                    *exists_cache
                                        .entry(resolved.clone())
                                        .or_insert_with(|| resolved.exists())
                                })
                                .map(|resolved| HoveredTerminalTarget::LocalFile {
                                    resolved_path: resolved,
                                    display_path: raw_path.to_owned(),
                                    target: classified.clone(),
                                    line,
                                    column,
                                    is_osc8: true,
                                })
                        } else {
                            Some(HoveredTerminalTarget::RemoteFile {
                                remote_path: raw_path.to_owned(),
                                target: classified.clone(),
                                line,
                                column,
                                is_osc8: true,
                            })
                        }
                    } else if trimmed.contains("://") {
                        Some(HoveredTerminalTarget::Url(trimmed.to_owned()))
                    } else {
                        None
                    }
                }
            };
            if let Some(target) = target {
                for c in osc8.span.start_col..osc8.span.end_col {
                    covered.insert((osc8.span.row, c));
                }
                found.push((target, vec![osc8.span]));
            }
        }

        // 2. Plain text URLs, thread deep links, file paths, and bare filenames in one token pass.
        let line_strs: Vec<&str> = snapshot
            .lines
            .iter()
            .map(vt_engine::UnwrappedLine::text)
            .collect();
        let detected_per_line = detect_all_links_in_lines(&line_strs, cwd_path.as_deref());

        for (unwrapped, links) in snapshot.lines.iter().zip(detected_per_line) {
            for link in links {
                let spans = unwrapped.cell_spans_for_char_range(link.char_span);
                if spans.is_empty() {
                    continue;
                }
                let overlaps_covered = spans.iter().any(|span| {
                    (span.start_col..span.end_col).any(|c| covered.contains(&(span.row, c)))
                });
                if overlaps_covered {
                    continue;
                }
                let target = match &link.target {
                    ResolvedTarget::ThreadLink { uri } => {
                        Some(HoveredTerminalTarget::ThreadLink(uri.clone()))
                    }
                    ResolvedTarget::ExternalUrl { url } => {
                        Some(HoveredTerminalTarget::Url(url.clone()))
                    }
                    _ => {
                        if let Some(raw_path) = link.target.path().map(str::to_owned) {
                            let line = link.target.line();
                            let column = link.target.col();
                            if is_local {
                                self.resolve_local_file_path(&raw_path, block_pwd.as_deref())
                                    .filter(|resolved| {
                                        *exists_cache
                                            .entry(resolved.clone())
                                            .or_insert_with(|| resolved.exists())
                                    })
                                    .map(|resolved| HoveredTerminalTarget::LocalFile {
                                        resolved_path: resolved,
                                        display_path: raw_path,
                                        target: link.target,
                                        line,
                                        column,
                                        is_osc8: false,
                                    })
                            } else if looks_like_remote_file_path(&raw_path) {
                                Some(HoveredTerminalTarget::RemoteFile {
                                    remote_path: raw_path,
                                    target: link.target,
                                    line,
                                    column,
                                    is_osc8: false,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(target) = target {
                    for span in &spans {
                        for c in span.start_col..span.end_col {
                            covered.insert((span.row, c));
                        }
                    }
                    found.push((target, spans));
                }
            }
        }

        found.sort_by_key(|(_, spans)| {
            spans
                .first()
                .map_or((u32::MAX, u16::MAX), |s| (s.row, s.start_col))
        });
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
