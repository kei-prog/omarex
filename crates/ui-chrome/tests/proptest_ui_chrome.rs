//! Property-based tests (`proptest`) covering historical Omarex/ui-chrome bug classes:
//! - Class #1: Arbitrary Unicode strings in Markdown, expanding-case `viewer` search (`İ`/`ß`/`ﬁ`),
//!   `TextInput`, and `syntax` tokenization.
//! - Class #2: All layout/render/scrollbar paths across `(w, h, scale) ∈ [0..4096]×[0..4096]×[0.5..4.0]`
//!   with zero panics and passing `UiDrawList::validate_invariants()`.
//! - Class #12: TUI box-gutter wrapped `file_paths` stitching and arbitrary Unicode path/link detection.

use std::time::Instant;

use omarchy_theme::Theme;
use proptest::prelude::*;
use ui_chrome::syntax::{SyntaxLanguage, expand_tabs, tokenize_lines};
use ui_chrome::{
    AudioViewerState, ChromeLayoutConfig, ContextMenuState, DiagnosticsSnapshot, FileLocation,
    FilePickerEntry, FilePickerPurpose, FloatingLayerSpec, HostConnectionState, IconId,
    ImageViewerState, LocalServerState, ModalKind, ModalState, Osc94Progress, Osc94State,
    PaletteItem, PaneChromeOptions, PaneDensity, PaneHeaderMode, PaneMeta, PdfViewerState,
    PortBadge, RectF, ResumeBadge, ScrollbarMetrics, ServerSettingsSnapshot, SettingsViewSnapshot,
    SidebarHostView, SidebarSessionView, SidebarTabView, SplitAxis, SplitNode, TextInput,
    TextViewerState, ToastAnchor, ToastItem, ToastSeverity, ToolbarBehavior, ToolbarPosition,
    UiDrawList, UiFrameInput, UiInteraction, UiTree, VideoViewerState, ViewerContent, ViewerState,
    classify_path, compute_chrome_layout, compute_chrome_layout_animated, detect_at_byte_offset,
    detect_at_char_col, detect_bare_filename_at_char_col, detect_link_at_char_col,
    detect_thread_uri_at_char_col, detect_url_at_char_col, extract_markdown_image_refs,
    layout_floating_layers, layout_minimized_capsules, layout_splits, layout_workspace_with_viewer,
    layout_workspace_with_viewer_animated, parse_file_uri, parse_markdown_fence,
    parse_markdown_image_target, parse_path_with_location, percent_decode, render_viewer,
    render_workspace_chrome, resolve_bare_filename_in_viewport,
};

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

/// Strategy mixing arbitrary Unicode with historically nasty characters:
/// expanding-case letters (`İ`, `ß`, `ﬁ`, `ﬂ`), CJK, emoji, combining accents, backslashes,
/// quotes, markdown syntax, and box-drawing glyphs.
fn unicode_tricky_string(max_len: usize) -> impl Strategy<Value = String> {
    let token = prop_oneof![
        3 => any::<char>().prop_map(|c| c.to_string()),
        2 => prop::sample::select(vec![
            "İ", "i", "I", "ß", "ss", "ﬁ", "ﬂ", "Σ", "ς", "é", "e\u{0301}",
            "€", "🦀", "日本語", "a\\€", "b\\🦀", "\\", "![alt](img.png \"t\")",
            "![\\€](\\🦀)", "```rust", "~~~md", "**bold**", "`code`", "| a | b |",
            "/*", "*/", "\"\"\"", "'''", "r##\"", "\"##", "#", "│", "┃", "║", "\n", " ",
        ])
        .prop_map(str::to_owned),
    ];
    prop::collection::vec(token, 0..=max_len).prop_map(|parts| parts.concat())
}

#[derive(Debug, Clone)]
enum TextInputOp {
    InsertChar(char),
    InsertStr(String),
    Paste(String),
    Backspace,
    DeleteForward,
    DeleteWordBackward,
    MoveLeft(bool),
    MoveRight(bool),
    MoveHome(bool),
    MoveEnd(bool),
    SelectAll,
    SetPreedit(String),
    CommitPreedit(String),
    ClearPreedit,
    PushHistory,
    HistoryPrev,
    HistoryNext,
}

fn text_input_op_strategy() -> impl Strategy<Value = TextInputOp> {
    prop_oneof![
        4 => any::<char>().prop_map(TextInputOp::InsertChar),
        2 => unicode_tricky_string(6).prop_map(TextInputOp::InsertStr),
        2 => unicode_tricky_string(8).prop_map(TextInputOp::Paste),
        2 => Just(TextInputOp::Backspace),
        2 => Just(TextInputOp::DeleteForward),
        2 => Just(TextInputOp::DeleteWordBackward),
        2 => any::<bool>().prop_map(TextInputOp::MoveLeft),
        2 => any::<bool>().prop_map(TextInputOp::MoveRight),
        1 => any::<bool>().prop_map(TextInputOp::MoveHome),
        1 => any::<bool>().prop_map(TextInputOp::MoveEnd),
        1 => Just(TextInputOp::SelectAll),
        1 => unicode_tricky_string(4).prop_map(TextInputOp::SetPreedit),
        1 => unicode_tricky_string(4).prop_map(TextInputOp::CommitPreedit),
        1 => Just(TextInputOp::ClearPreedit),
        1 => Just(TextInputOp::PushHistory),
        1 => Just(TextInputOp::HistoryPrev),
        1 => Just(TextInputOp::HistoryNext),
    ]
}

fn viewport_dim_strategy() -> impl Strategy<Value = f32> {
    prop_oneof![
        // Degenerate / boundary dimensions that historically caused clamp panics
        3 => prop::sample::select(vec![0.0_f32, 0.5, 1.0, 8.0, 16.0, 24.0, 28.0, 48.0, 100.0, 320.0, 799.0, 800.0, 1440.0, 4096.0]),
        5 => 0.0_f32..=4096.0_f32,
    ]
}

fn scale_strategy() -> impl Strategy<Value = f32> {
    0.5_f32..=4.0_f32
}

fn toolbar_pos_strategy() -> impl Strategy<Value = ToolbarPosition> {
    prop::sample::select(vec![
        ToolbarPosition::Left,
        ToolbarPosition::Right,
        ToolbarPosition::Top,
        ToolbarPosition::Bottom,
    ])
}

fn toolbar_beh_strategy() -> impl Strategy<Value = ToolbarBehavior> {
    prop::sample::select(vec![
        ToolbarBehavior::Always,
        ToolbarBehavior::OnHover,
        ToolbarBehavior::Hidden,
    ])
}

fn make_pane_meta(
    block_id: &str,
    label: &str,
    focused: bool,
    scrollbar: ScrollbarMetrics,
    osc94_progress: Option<Osc94Progress>,
    listening_ports: Vec<PortBadge>,
    resume_badge: Option<ResumeBadge>,
) -> PaneMeta {
    PaneMeta {
        block_id: block_id.to_owned(),
        label: label.to_owned(),
        cwd: Some("/workspace".to_owned()),
        icon: IconId::Terminal,
        focused,
        hovered: false,
        bell_unread: false,
        program_status: None,
        resume_badge,
        osc94_progress,
        scrollbar,
        program_bg: None,
        has_unread_output: false,
        copy_mode_badge: None,
        listening_ports,
        is_pr_drawer: false,
        pr_subtitle: None,
    }
}

// ---------------------------------------------------------------------------
// Historical Bug Class #1: Arbitrary Unicode in TextInput, Syntax, Markdown, Viewer Search
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_class1_text_input_arbitrary_unicode_ops(
        ops in prop::collection::vec(text_input_op_strategy(), 1..=64)
    ) {
        let mut input = TextInput::new("Search…");
        for op in ops {
            match op {
                TextInputOp::InsertChar(c) => input.insert_char(c),
                TextInputOp::InsertStr(s) => input.insert_str(&s),
                TextInputOp::Paste(s) => input.paste(&s),
                TextInputOp::Backspace => { let _ = input.backspace(); }
                TextInputOp::DeleteForward => { let _ = input.delete_forward(); }
                TextInputOp::DeleteWordBackward => { let _ = input.delete_word_backward(); }
                TextInputOp::MoveLeft(ext) => input.move_left(ext),
                TextInputOp::MoveRight(ext) => input.move_right(ext),
                TextInputOp::MoveHome(ext) => input.move_home(ext),
                TextInputOp::MoveEnd(ext) => input.move_end(ext),
                TextInputOp::SelectAll => input.select_all(),
                TextInputOp::SetPreedit(s) => {
                    let len = s.len();
                    input.set_preedit(s, Some(0..len));
                }
                TextInputOp::CommitPreedit(s) => input.commit_preedit(&s),
                TextInputOp::ClearPreedit => input.clear_preedit(),
                TextInputOp::PushHistory => {
                    let cur = input.text().to_owned();
                    input.push_history(cur);
                }
                TextInputOp::HistoryPrev => { let _ = input.history_prev(); }
                TextInputOp::HistoryNext => { let _ = input.history_next(); }
            }

            let text = input.text();
            if let Some(sel) = input.selected_range() {
                prop_assert!(sel.start <= sel.end && sel.end <= text.len());
                prop_assert!(text.is_char_boundary(sel.start));
                prop_assert!(text.is_char_boundary(sel.end));
            }
            let (display, display_cursor_byte) = input.display_text();
            prop_assert!(display_cursor_byte <= display.len());
            prop_assert!(display.is_char_boundary(display_cursor_byte));
            prop_assert!(input.cursor_char_col() <= display.chars().count());
        }
    }

    #[test]
    fn prop_class1_syntax_tokenizer_arbitrary_unicode_all_languages(
        lines in prop::collection::vec(unicode_tricky_string(20), 0..=12),
        lang_idx in 0usize..=14usize,
    ) {
        let langs = [
            SyntaxLanguage::Rust,
            SyntaxLanguage::TypeScript,
            SyntaxLanguage::JavaScript,
            SyntaxLanguage::Python,
            SyntaxLanguage::Go,
            SyntaxLanguage::C,
            SyntaxLanguage::Cpp,
            SyntaxLanguage::Json,
            SyntaxLanguage::Toml,
            SyntaxLanguage::Yaml,
            SyntaxLanguage::Shell,
            SyntaxLanguage::Sql,
            SyntaxLanguage::Diff,
            SyntaxLanguage::Markdown,
            SyntaxLanguage::Plain,
        ];
        let lang = langs[lang_idx % langs.len()];
        let tokenized = tokenize_lines(&lines, lang);
        prop_assert_eq!(tokenized.len(), lines.len());
        for (line, toks) in lines.iter().zip(tokenized.iter()) {
            let expanded = expand_tabs(line);
            let mut prev_end = 0usize;
            for tok in toks {
                prop_assert!(tok.start <= tok.end);
                prop_assert!(tok.end <= expanded.len());
                prop_assert!(tok.start >= prev_end);
                prop_assert!(expanded.is_char_boundary(tok.start));
                prop_assert!(expanded.is_char_boundary(tok.end));
                prev_end = tok.end;
            }
        }
    }

    #[test]
    fn prop_class1_markdown_parsing_and_render_arbitrary_unicode(
        doc in unicode_tricky_string(40),
        raw_mode in any::<bool>(),
        wrap in any::<bool>(),
    ) {
        for line in doc.lines() {
            let _ = extract_markdown_image_refs(line);
            let _ = parse_markdown_image_target(line);
            let _ = parse_markdown_fence(line);
        }

        let mut viewer = ViewerState::new();
        let mut txt = TextViewerState::new(doc, Some("markdown".to_owned()), true);
        txt.raw_markdown = raw_mode;
        txt.word_wrap = wrap;
        let _ = viewer.open_or_focus_tab("/work/README.md", None, ViewerContent::Text(txt));
        let split = layout_workspace_with_viewer(
            RectF::new(0.0, 0.0, 1000.0, 600.0),
            true,
            false,
            0.5,
            &ChromeLayoutConfig::default(),
        )
        .unwrap();
        let mut dl = UiDrawList::new();
        let _ = render_viewer(
            &mut dl,
            split,
            &viewer,
            true,
            true,
            1.0,
            UiInteraction::default(),
            &Theme::default(),
            0.0,
        );
        prop_assert!(dl.validate_invariants().is_ok());
    }

    #[test]
    fn prop_class1_viewer_expanding_case_unicode_search(
        doc in unicode_tricky_string(35),
        query in unicode_tricky_string(6),
        case_sensitive in any::<bool>(),
        is_markdown in any::<bool>(),
    ) {
        let mut viewer = ViewerState::new();
        let txt = TextViewerState::new(doc, None, is_markdown);
        let tab_id = viewer.open_or_focus_tab("/work/doc.txt", None, ViewerContent::Text(txt));
        let split = layout_workspace_with_viewer(
            RectF::new(0.0, 0.0, 960.0, 540.0),
            true,
            false,
            0.5,
            &ChromeLayoutConfig::default(),
        )
        .unwrap();
        let theme = Theme::default();

        // Render once to populate cached_row_map
        let mut dl = UiDrawList::new();
        let out = render_viewer(
            &mut dl,
            split,
            &viewer,
            true,
            true,
            1.0,
            UiInteraction::default(),
            &theme,
            0.0,
        );
        prop_assert!(dl.validate_invariants().is_ok());
        viewer.sync_render_metrics(&out.metrics);

        // Run search with expanding-case Unicode query and validate all UTF-8 match slices
        viewer.open_search();
        viewer.search.case_sensitive = case_sensitive;
        viewer.search.input.set_text(&query);
        viewer.recompute_search();

        if let Some(ViewerContent::Text(txt)) = viewer.tab_by_id(tab_id).map(|t| &t.content) {
            for m in &viewer.search.matches {
                prop_assert!(m.row < txt.cached_row_map.len());
                let plain = &txt.cached_row_map[m.row].plain_text;
                prop_assert!(m.start_byte <= m.end_byte && m.end_byte <= plain.len());
                prop_assert!(plain.is_char_boundary(m.start_byte));
                prop_assert!(plain.is_char_boundary(m.end_byte));
            }
        }
        viewer.next_search_match();
        viewer.prev_search_match();

        // Re-render with search highlights active
        let mut dl2 = UiDrawList::new();
        let _ = render_viewer(
            &mut dl2,
            split,
            &viewer,
            true,
            true,
            1.0,
            UiInteraction::default(),
            &theme,
            0.0,
        );
        prop_assert!(dl2.validate_invariants().is_ok());
    }
}

// ---------------------------------------------------------------------------
// Historical Bug Class #2: Layout / Render / Scrollbar Invariants across [0..4096]x[0..4096]x[0.5..4.0]
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_class2_chrome_and_split_layouts_finite_non_negative(
        phys_w in viewport_dim_strategy(),
        phys_h in viewport_dim_strategy(),
        scale in scale_strategy(),
        pos in toolbar_pos_strategy(),
        beh in toolbar_beh_strategy(),
        collapsed in any::<bool>(),
        revealed in any::<bool>(),
        compact in any::<bool>(),
        progress in 0.0_f32..=1.0_f32,
        viewer_ratio in -0.5_f32..=1.5_f32,
        viewer_max in any::<bool>(),
    ) {
        let w = phys_w / scale;
        let h = phys_h / scale;
        let cfg = ChromeLayoutConfig {
            toolbar_position: pos,
            toolbar_behavior: beh,
            sidebar_collapsed: collapsed,
            toolbar_revealed: revealed,
            density: if compact { PaneDensity::Compact } else { PaneDensity::Comfortable },
            pane_header_mode: PaneHeaderMode::Always,
            ..ChromeLayoutConfig::default()
        };

        let c1 = compute_chrome_layout(w, h, &cfg);
        let c2 = compute_chrome_layout_animated(w, h, &cfg, progress);
        for c in [c1, c2] {
            prop_assert!(c.viewport.is_finite() && c.viewport.w >= 0.0 && c.viewport.h >= 0.0);
            prop_assert!(c.workspace.is_finite() && c.workspace.w >= 0.0 && c.workspace.h >= 0.0);
            if let Some(sb) = c.sidebar {
                prop_assert!(sb.is_finite() && sb.w >= 0.0 && sb.h >= 0.0);
            }
            if let Some(tb) = c.tab_bar {
                prop_assert!(tb.is_finite() && tb.w >= 0.0 && tb.h >= 0.0);
            }
            if let Some(vs) = layout_workspace_with_viewer(c.workspace, true, viewer_max, viewer_ratio, &cfg) {
                prop_assert!(vs.terminal_workspace.is_finite());
                prop_assert!(vs.viewer_rect.is_finite());
            }
            if let Some(vs) = layout_workspace_with_viewer_animated(c.workspace, true, viewer_max, viewer_ratio, &cfg, progress) {
                prop_assert!(vs.terminal_workspace.is_finite());
                prop_assert!(vs.viewer_rect.is_finite());
            }
            let tree = SplitNode::Split {
                axis: SplitAxis::Horizontal,
                ratio: progress.clamp(0.1, 0.9),
                first: Box::new(SplitNode::Leaf { id: "b1".to_owned() }),
                second: Box::new(SplitNode::Split {
                    axis: SplitAxis::Vertical,
                    ratio: 0.5,
                    first: Box::new(SplitNode::Leaf { id: "b2".to_owned() }),
                    second: Box::new(SplitNode::Leaf { id: "b3".to_owned() }),
                }),
            };
            let split = layout_splits(c.workspace, &tree, &cfg, None, None);
            for p in &split.panes {
                prop_assert!(p.card_rect.is_finite() && p.card_rect.w >= 0.0 && p.card_rect.h >= 0.0);
                prop_assert!(p.terminal_rect.is_finite() && p.terminal_rect.w >= 0.0 && p.terminal_rect.h >= 0.0);
            }
            let floats = vec![FloatingLayerSpec {
                id: "f1".to_owned(),
                bounds: [0.1, 0.1, 0.4, 0.4],
                minimized: false,
            }];
            let fl_geo = layout_floating_layers(c.workspace, &floats, &cfg);
            for f in &fl_geo {
                prop_assert!(f.card_rect.is_finite() && f.card_rect.w >= 0.0 && f.card_rect.h >= 0.0);
            }
            let _ = layout_minimized_capsules(c.workspace, &floats, cfg.minimized_corner);
        }
    }

    #[test]
    fn prop_class2_full_ui_tree_render_and_scrollbars_valid_invariants(
        phys_w in viewport_dim_strategy(),
        phys_h in viewport_dim_strategy(),
        scale in scale_strategy(),
        pos in toolbar_pos_strategy(),
        beh in toolbar_beh_strategy(),
        viewer_variant in 0u8..=6u8,
        modal_variant in 0u8..=6u8,
        find_open in any::<bool>(),
        menu_open in any::<bool>(),
        scroll_total in 0u32..=500u32,
        scroll_vis in 0u32..=80u32,
        scroll_off in 0u32..=500u32,
    ) {
        let w = phys_w / scale;
        let h = phys_h / scale;

        let mut tree = UiTree::new();
        tree.layout_cfg.toolbar_position = pos;
        tree.layout_cfg.toolbar_behavior = beh;
        tree.layout_cfg.toolbar_revealed = beh == ToolbarBehavior::OnHover;

        // Open selected viewer variant
        match viewer_variant {
            1 => {
                tree.viewer.open_or_focus_tab(
                    "/work/README.md",
                    None,
                    ViewerContent::Text(TextViewerState::new(
                        "# Heading\n\nSome text with `code` and **bold**.\n".repeat(12),
                        Some("markdown".to_owned()),
                        true,
                    )),
                );
                tree.viewer.open_search();
                tree.viewer.search.input.insert_str("text");
                tree.viewer.recompute_search();
            }
            2 => {
                tree.viewer.open_or_focus_tab(
                    "/work/photo.png",
                    None,
                    ViewerContent::Image(ImageViewerState::new(1, 320, 200, "PNG", Some(4096), true)),
                );
            }
            3 => {
                tree.viewer.open_or_focus_tab(
                    "/work/clip.mp4",
                    None,
                    ViewerContent::Video(VideoViewerState::new(
                        2,
                        1280,
                        720,
                        42.0,
                        Some(30.0),
                        Some("h264".to_owned()),
                        Some(100_000),
                    )),
                );
            }
            4 => {
                tree.viewer.open_or_focus_tab(
                    "/work/song.mp3",
                    None,
                    ViewerContent::Audio(AudioViewerState::new(
                        120.0,
                        vec![0.2, 0.8, 0.5, 1.0, 0.3],
                        Some("mp3".to_owned()),
                        Some(44100),
                        Some(2),
                        Some(320),
                        Some(50_000),
                    )),
                );
            }
            5 => {
                tree.viewer.open_or_focus_tab(
                    "/work/doc.pdf",
                    None,
                    ViewerContent::Pdf(PdfViewerState::new(
                        3,
                        1,
                        10,
                        612,
                        792,
                        Some(2048),
                        Some("Page 1 text".to_owned()),
                    )),
                );
            }
            6 => {
                let _ = tree
                    .viewer
                    .open_loading_tab_with_gen("/work/slow.rs", None, "Loading…");
            }
            _ => {}
        }

        // Open selected modal variant
        match modal_variant {
            1 => tree.open_modal(ModalState::open_list(
                ModalKind::CommandPalette,
                "Command Palette",
                "Run…",
                Some("Ctrl+Shift+P".to_owned()),
                (0..20)
                    .map(|i| PaletteItem::new(format!("cmd:{i}"), format!("Command {i}")))
                    .collect(),
            )),
            2 => tree.open_modal(ModalState::open_file_picker(
                FilePickerPurpose::InsertPath,
                "/work",
                None,
                (0..15)
                    .map(|i| FilePickerEntry {
                        name: format!("file_{i}.rs"),
                        path: format!("/work/file_{i}.rs"),
                        is_dir: i % 3 == 0,
                        is_symlink: i % 5 == 0,
                    })
                    .collect(),
                false,
            )),
            3 => tree.open_modal(ModalState::open_settings(
                SettingsViewSnapshot::from_config(
                    &tree.layout_cfg,
                    omarchy_theme::MaterialStyle::default(),
                    true,
                    true,
                    true,
                )
                .with_server_status(ServerSettingsSnapshot {
                    state: LocalServerState::Running,
                    version: Some("0.1.0".to_owned()),
                    api_revision: Some(24),
                    pid: Some(100),
                    session_count: 2,
                    ..ServerSettingsSnapshot::default()
                }),
            )),
            4 => tree.open_modal(ModalState::open_diagnostics(DiagnosticsSnapshot {
                app_version: "0.1".into(),
                vt_version: "0.1".into(),
                gpu_adapter: "Test".into(),
                gpu_backend: "Vulkan".into(),
                frame_times_us: vec![4_000, 12_000, 20_000],
                avg_frame_ms: 12.0,
                p95_frame_ms: 19.0,
                max_frame_ms: 20.0,
                last_draw_calls: 2,
                last_quads: 20,
                last_glyphs: 50,
                hosts: vec![],
                keymap_warnings: vec![],
                active_ports: vec![":3000".into()],
                active_tunnels: vec![],
                resume_records: vec![],
            })),
            5 => tree.open_modal(ModalState::open_shortcuts_help()),
            6 => tree.open_modal(ModalState::open_rename("id", "Rename", "old")),
            _ => {}
        }

        if find_open {
            tree.open_find_bar();
            tree.find_bar.input.insert_str("abc");
            tree.find_bar.total_matches = 7;
            tree.find_bar.current_match = 0; // verify clamped render never panics
        }
        if menu_open {
            tree.open_context_menu(ContextMenuState::for_pane(
                w * 0.5,
                h * 0.5,
                "b1",
                false,
                false,
            ));
        }
        tree.toasts.push(ToastItem {
            id: 1,
            severity: ToastSeverity::Info,
            title: "Notice".into(),
            body: "Test toast body".into(),
        });
        tree.toast_anchor = ToastAnchor::TopRight;

        let tabs: Vec<SidebarTabView> = (0..18)
            .map(|i| SidebarTabView {
                window_id: format!("w{i}"),
                card: tr3x_bridge::t3_session::build_tab_card(
                    &format!("Tab {i}"),
                    None,
                    None,
                    None,
                    None,
                ),
                active: i == 0,
                muted: i % 4 == 0,
                unread: i % 3 == 0,
                pane_count: 1,
                icon_override: None,
            })
            .collect();
        let input = UiFrameInput {
            viewport_w: w,
            viewport_h: h,
            hosts: vec![SidebarHostView {
                host_id: "local".into(),
                label: "Local".into(),
                is_local: true,
                connection: HostConnectionState::Online,
                collapsed: false,
                sessions: vec![SidebarSessionView {
                    session_id: "s1".into(),
                    label: "work".into(),
                    active: true,
                    collapsed: false,
                    muted: false,
                    tabs,
                }],
            }],
            active_host_id: "local".into(),
            active_session_id: "s1".into(),
            active_session_label: "work".into(),
            split_root: Some(SplitNode::Split {
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                first: Box::new(SplitNode::Leaf { id: "b1".to_owned() }),
                second: Box::new(SplitNode::Leaf { id: "b2".to_owned() }),
            }),
            zoomed_pane: None,
            hovered_header_pane: None,
            floating_layers: vec![],
            pane_metas: vec![
                make_pane_meta(
                    "b1",
                    "bash",
                    true,
                    ScrollbarMetrics {
                        total_rows: scroll_total,
                        viewport_rows: scroll_vis,
                        offset_rows: scroll_off,
                        visible: true,
                        hovered: false,
                    },
                    Some(Osc94Progress {
                        state: Osc94State::Normal,
                        percent: 65,
                    }),
                    vec![PortBadge {
                        port: 3000,
                        label: Some("http".into()),
                        tunneled: false,
                    }],
                    Some(ResumeBadge {
                        program: "claude".into(),
                        trusted: true,
                        rule: Some("claude".into()),
                        untrusted_reason: None,
                    }),
                ),
                make_pane_meta(
                    "b2",
                    "cargo",
                    false,
                    ScrollbarMetrics::default(),
                    None,
                    vec![],
                    None,
                ),
            ],
            dnd_overlay: None,
            fill_horizontal_tabs: false,
        };

        let out = tree.render(&input, &Theme::default(), Instant::now(), 0.25);
        prop_assert!(
            out.draw_list.validate_invariants().is_ok(),
            "draw list invariants violated at ({w}x{h}, scale={scale}): {:?}",
            out.draw_list.validate_invariants()
        );
    }

    #[test]
    fn prop_class2_workspace_chrome_extreme_pane_scrollbars(
        w in viewport_dim_strategy(),
        h in viewport_dim_strategy(),
        total_rows in 0u32..=1000u32,
        viewport_rows in 0u32..=100u32,
        offset_rows in 0u32..=1000u32,
        visible in any::<bool>(),
        hovered in any::<bool>(),
    ) {
        let workspace = RectF::new(0.0, 0.0, w, h);
        let cfg = ChromeLayoutConfig::default();
        let split = layout_splits(
            workspace,
            &SplitNode::Leaf { id: "p1".to_owned() },
            &cfg,
            None,
            None,
        );
        let metas = vec![make_pane_meta(
            "p1",
            "pane",
            true,
            ScrollbarMetrics {
                total_rows,
                viewport_rows,
                offset_rows,
                visible,
                hovered,
            },
            None,
            vec![],
            None,
        )];
        let mut dl = UiDrawList::new();
        render_workspace_chrome(
            &mut dl,
            workspace,
            &split.panes,
            &split.dividers,
            &[],
            &[],
            &metas,
            PaneChromeOptions::default(),
            None,
            false,
            None,
            UiInteraction::default(),
            &Theme::default(),
            0.0,
        );
        prop_assert!(dl.validate_invariants().is_ok());
    }
}

// ---------------------------------------------------------------------------
// Historical Bug Class #12: file_paths & TUI Box-Gutter Wrapped Stitching
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_class12_file_paths_arbitrary_unicode_never_panics(
        line in unicode_tricky_string(30),
        col in 0usize..=80usize,
        byte_off in 0usize..=120usize,
    ) {
        let char_count = line.chars().count();
        if let Some(det) = detect_at_char_col(&line, col) {
            prop_assert!(det.byte_span.start < det.byte_span.end && det.byte_span.end <= line.len());
            prop_assert!(line.is_char_boundary(det.byte_span.start));
            prop_assert!(line.is_char_boundary(det.byte_span.end));
            prop_assert!(det.char_span.start < det.char_span.end && det.char_span.end <= char_count);
            if let Some(loc) = det.location() {
                match loc {
                    FileLocation::Line(l) => prop_assert!(l.get() >= 1),
                    FileLocation::LineCol { line, col } => {
                        prop_assert!(line.get() >= 1 && col.get() >= 1);
                    }
                    FileLocation::LineRange { start, end } => {
                        prop_assert!(start.get() >= 1 && start <= end);
                    }
                }
            }
        }
        let _ = detect_at_byte_offset(&line, byte_off);
        let _ = detect_url_at_char_col(&line, col);
        let _ = detect_thread_uri_at_char_col(&line, col);
        let _ = detect_bare_filename_at_char_col(&line, col);
        let _ = detect_link_at_char_col(&line, col, &[], None);
        let _ = parse_path_with_location(&line);
        let _ = parse_file_uri(&line);
        let _ = percent_decode(&line);
        let _ = classify_path(&line, None, None, None);
    }

    #[test]
    fn prop_class12_tui_box_gutter_wrapped_path_stitching(
        gutter in prop::sample::select(vec!["│ ", "┃ ", "║ ", "  │ ", ""]),
        right_gutter in prop::sample::select(vec![" │", " ┃", " ║", ""]),
        dir_a in "[a-z][a-z0-9_-]{1,8}",
        dir_b in "[a-z][a-z0-9_-]{1,8}",
        stem in "[a-z][a-z0-9_-]{1,8}",
        ext in prop::sample::select(vec!["rs", "md", "png", "toml", "ts", "pdf"]),
        split_at_pct in 20usize..=80usize,
        line_num in prop::option::of(1u32..=999u32),
    ) {
        let filename = format!("{stem}.{ext}");
        let full_path = format!("/workspace/{dir_a}/{dir_b}/{filename}");
        let decorated = match line_num {
            Some(l) => format!("{full_path}:{l}"),
            None => full_path.clone(),
        };
        let split_idx = ((decorated.len() * split_at_pct) / 100).clamp(1, decorated.len() - 1);
        let (part1, part2) = decorated.split_at(split_idx);

        // Simulate a TUI pane (e.g. Claude Code / ratatui) wrapping a long path across
        // two boxed rows with left/right box-drawing borders.
        let row0 = format!("{gutter}Opening {part1}{right_gutter}");
        let row1 = format!("{gutter}{part2} done{right_gutter}");
        let rows = [row0, row1];

        // Hover across both rows — must never panic and stitched paths must never leak box glyphs.
        for row in &rows {
            for col in (0..row.chars().count()).step_by(3) {
                let _ = detect_at_char_col(row, col);
                if let Some(bare) = detect_bare_filename_at_char_col(row, col)
                    && let Some(resolved) = resolve_bare_filename_in_viewport(bare.path, &rows)
                {
                    prop_assert!(
                        !resolved.contains('│')
                            && !resolved.contains('┃')
                            && !resolved.contains('║'),
                        "stitched path must never contain TUI box-gutter glyphs: {resolved:?}"
                    );
                }
            }
        }

        // Specifically verify wrapped bare filename resolution when filename sits intact on row 1.
        if let Some(pos_in_row1) = rows[1].find(&filename) {
            let col = rows[1][..pos_in_row1].chars().count() + 1;
            if let Some(bare) = detect_bare_filename_at_char_col(&rows[1], col)
                && let Some(resolved) = resolve_bare_filename_in_viewport(bare.path, &rows)
            {
                prop_assert_eq!(resolved, full_path);
            }
        }
    }
}
