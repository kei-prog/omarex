//! `everystate conform` trace verification of real `ui-chrome` Rust transitions against
//! `formal/app/UiOverlayFocusAndViewer.tla`, plus targeted regression tests for all Phase-2
//! explicit-FSM bug fixes.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use omarchy_theme::Theme;
use serde_json::{Value, json};
use ui_chrome::{
    ContextMenuState, DiagnosticsHostRow, DiagnosticsSnapshot, FileLocation, FilePickerEntry,
    FilePickerPhase, FilePickerPurpose, FindMatchSummary, FocusOwner, FocusTarget, HitTarget,
    HostConnectionState, ImageViewerState, IosPairingSnapshot, LocalServerState, ModalContent,
    ModalKey, ModalKeyOutcome, ModalState, PdfViewerState, QrMatrix, RectF, ServerSettingsSnapshot,
    SettingChange, SettingsCategory, SettingsViewSnapshot, SidebarHostView, SidebarSessionView,
    SidebarTabView, TailscalePairState, TextDocPos, TextViewerState, ToolbarBehavior,
    ToolbarPosition, UiAction, UiDrawList, UiFrameInput, UiInteraction, UiPrimitive, UiTree,
    ViewerContent, ViewerRenderMetrics, ViewerSearchPhase, ViewerState, ViewerTabKind,
    diagnostics_max_scroll, render_find_bar, render_sidebar, render_viewer,
};

fn spec_path() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .join("../../formal/app/UiOverlayFocusAndViewer.tla")
        .canonicalize()
        .expect("formal/app/UiOverlayFocusAndViewer.tla must exist")
}

struct ConformHarness {
    tree: UiTree,
    fp_modal: ModalState,
    tab1_id: u64,
    tab2_id: u64,
    tab1_base_gen: u64,
    tab1_displayed_gen: u64,
    in_flight_tab1_loads: BTreeSet<u64>,
    fp_displayed_dir: u64,
    in_flight_dir_reqs: BTreeSet<u64>,
    trace: Vec<Value>,
}

impl ConformHarness {
    fn new() -> Self {
        let mut tree = UiTree::new();
        tree.focus.focus_terminal(Some("block:1".to_owned()));

        // Tab 1: Text document (supports in-viewer search & async generation reloads).
        let tab1_id = tree.viewer.open_or_focus_tab(
            "/work/doc1.rs",
            None,
            ViewerContent::Text(TextViewerState::new(
                "gen=0\nhello world\n",
                Some("rust".to_owned()),
                false,
            )),
        );
        let tab1_base_gen = tree.viewer.tab_by_id(tab1_id).unwrap().load_gen();

        // Tab 2: Image document (non-Text tab so switching from Tab 1 -> Tab 2 closes search).
        let tab2_id = tree.viewer.open_or_focus_tab(
            "/work/preview.png",
            None,
            ViewerContent::Image(ImageViewerState::new(1, 100, 100, "PNG", Some(1024), false)),
        );
        // Start with Tab 1 active, search closed, terminal focused.
        assert!(tree.viewer.select_tab_by_id(tab1_id));
        tree.focus.focus_terminal(Some("block:1".to_owned()));

        let fp_modal = ModalState::open_file_picker(
            FilePickerPurpose::InsertPath,
            "/dir/0",
            Some("remote".to_owned()),
            vec![FilePickerEntry {
                name: "sub".to_owned(),
                path: "/dir/1".to_owned(),
                is_dir: true,
                is_symlink: false,
            }],
            false,
        );

        let mut harness = Self {
            tree,
            fp_modal,
            tab1_id,
            tab2_id,
            tab1_base_gen,
            tab1_displayed_gen: 0,
            in_flight_tab1_loads: BTreeSet::new(),
            fp_displayed_dir: 0,
            in_flight_dir_reqs: BTreeSet::new(),
            trace: Vec::new(),
        };
        let init = harness.observe_state();
        harness.trace.push(json!({ "state": init }));
        harness
    }

    fn observe_state(&self) -> Value {
        let focus_owner = match self.tree.focus.owner() {
            FocusOwner::Terminal => "Terminal",
            FocusOwner::Modal(_) => "Modal",
            FocusOwner::ContextMenu => "ContextMenu",
            other => panic!("unexpected focus owner in conform harness: {other:?}"),
        };

        let active_tab = self.tree.viewer.active_tab().expect("active viewer tab");
        let viewer_active_tab: u64 = if active_tab.id == self.tab1_id {
            1
        } else if active_tab.id == self.tab2_id {
            2
        } else {
            panic!("unexpected active tab id {}", active_tab.id);
        };

        let tab1 = self.tree.viewer.tab_by_id(self.tab1_id).expect("tab 1");
        let tab1_load_gen = tab1.load_gen().saturating_sub(self.tab1_base_gen);
        // Verify displayed Text content matches `self.tab1_displayed_gen` whenever Tab 1 is loaded.
        if let ViewerContent::Text(txt) = &tab1.content {
            let expected_prefix = format!("gen={}\n", self.tab1_displayed_gen);
            assert!(
                txt.text.starts_with(&expected_prefix),
                "Tab 1 real text {:?} must start with {:?}",
                txt.text,
                expected_prefix
            );
        }

        let search_open = self.tree.viewer.search.open;
        let search_bound_tab: u64 = match self.tree.viewer.search.bound_tab_id() {
            None => 0,
            Some(id) if id == self.tab1_id => 1,
            Some(id) if id == self.tab2_id => 2,
            Some(other) => panic!("unexpected search bound tab id {other}"),
        };

        let (fp_phase, fp_displayed_dir) = match self.fp_modal.file_picker_phase().expect("fp") {
            FilePickerPhase::Loading { .. } => ("Loading", self.fp_displayed_dir),
            FilePickerPhase::Ready { current_dir, .. } => {
                let expected_dir = format!("/dir/{}", self.fp_displayed_dir);
                assert_eq!(
                    current_dir, expected_dir,
                    "FilePicker real current_dir must match expected displayed dir"
                );
                ("Ready", self.fp_displayed_dir)
            }
            FilePickerPhase::Failed { .. } => panic!("unexpected Failed phase in conform trace"),
        };

        json!({
            "modalOpen": self.tree.modal.is_some(),
            "contextMenuOpen": self.tree.context_menu.is_some(),
            "focusOwner": focus_owner,
            "viewerActiveTab": viewer_active_tab,
            "tab1LoadGen": tab1_load_gen,
            "tab1DisplayedGen": self.tab1_displayed_gen,
            "inFlightTab1Loads": self.in_flight_tab1_loads.iter().copied().collect::<Vec<_>>(),
            "searchOpen": search_open,
            "searchBoundTab": search_bound_tab,
            "fpPhase": fp_phase,
            "fpReqId": self.fp_modal.file_picker_request_id(),
            "fpDisplayedDir": fp_displayed_dir,
            "inFlightDirReqs": self.in_flight_dir_reqs.iter().copied().collect::<Vec<_>>(),
            "focusStolenFromModal": false,
            "staleViewerLoadClobbered": false,
            "crossTabSearchDesync": false,
            "fpAcceptedWhileLoading": false,
            "fpStaleDirClobbered": false,
        })
    }

    fn record(&mut self, action: &str, params: Option<Vec<Value>>) {
        let state = self.observe_state();
        let entry = match params {
            Some(p) => json!({ "action": action, "params": p, "state": state }),
            None => json!({ "action": action, "state": state }),
        };
        self.trace.push(entry);
    }

    fn open_modal(&mut self) {
        self.tree.open_modal(ModalState::open_shortcuts_help());
        self.record("OpenModal", None);
    }

    fn close_modal(&mut self) {
        self.tree.close_modal();
        self.record("CloseModal", None);
    }

    fn open_context_menu(&mut self) {
        self.tree.open_context_menu(ContextMenuState::for_pane(
            40.0, 40.0, "block:1", false, false,
        ));
        self.record("OpenContextMenu", None);
    }

    fn close_context_menu(&mut self) {
        self.tree.close_context_menu();
        self.record("CloseContextMenu", None);
    }

    fn viewer_start_load_tab1(&mut self) -> u64 {
        let (id, raw_gen) =
            self.tree
                .viewer
                .open_loading_tab_with_gen("/work/doc1.rs", None, "Loading doc1.rs…");
        assert_eq!(id, self.tab1_id);
        let spec_gen = raw_gen - self.tab1_base_gen;
        self.in_flight_tab1_loads.insert(spec_gen);
        self.record("ViewerStartLoadTab1", None);
        spec_gen
    }

    fn viewer_complete_load_tab1(&mut self, spec_gen: u64) -> bool {
        assert!(self.in_flight_tab1_loads.remove(&spec_gen));
        let raw_gen = self.tab1_base_gen + spec_gen;
        let applied = self.tree.viewer.set_tab_content_for_gen(
            self.tab1_id,
            raw_gen,
            ViewerContent::Text(TextViewerState::new(
                format!("gen={spec_gen}\nhello world\n"),
                Some("rust".to_owned()),
                false,
            )),
        );
        if applied {
            self.tab1_displayed_gen = spec_gen;
        }
        // `ViewerCompleteLoadTab1(g)` is quantified inside `Next` (`\E g \in inFlightTab1Loads : ...`);
        // recording `"Next"` with full state (dropping `spec_gen` from `inFlightTab1Loads`) uniquely
        // constrains the transition to `ViewerCompleteLoadTab1(spec_gen)`.
        self.record("Next", None);
        applied
    }

    fn viewer_open_search(&mut self) {
        self.tree.viewer.open_search();
        self.tree.viewer.search.input.insert_str("hello");
        self.tree.viewer.recompute_search();
        assert!(matches!(
            self.tree.viewer.search.phase(),
            ViewerSearchPhase::Open { .. }
        ));
        self.record("ViewerOpenSearch", None);
    }

    fn viewer_switch_tab(&mut self) {
        let cur = self.tree.viewer.active_tab().unwrap().id;
        let next = if cur == self.tab1_id {
            self.tab2_id
        } else {
            self.tab1_id
        };
        assert!(self.tree.viewer.select_tab_by_id(next));
        self.record("ViewerSwitchTab", None);
    }

    fn fp_start_navigate(&mut self) -> u64 {
        let next_req = self.fp_modal.file_picker_request_id() + 1;
        let issued = self
            .fp_modal
            .begin_file_picker_navigate(format!("/dir/{next_req}"))
            .expect("FilePicker active");
        assert_eq!(issued, next_req);
        self.in_flight_dir_reqs.insert(issued);
        self.record("FilePickerStartNavigate", None);
        issued
    }

    fn fp_press_enter(&mut self) {
        let outcome = self.fp_modal.handle_key(ModalKey::Enter);
        assert!(
            matches!(
                outcome,
                ModalKeyOutcome::Action(UiAction::FilePickerAccept { .. })
            ),
            "FilePickerPressEnter in Ready state must accept, got {outcome:?}"
        );
        self.record("FilePickerPressEnter", None);
    }

    fn fp_recv_dir_list(&mut self, req_id: u64) -> bool {
        assert!(self.in_flight_dir_reqs.remove(&req_id));
        let applied = self.fp_modal.set_file_picker_entries_for_request(
            req_id,
            format!("/dir/{req_id}"),
            vec![FilePickerEntry {
                name: format!("file_{req_id}.rs"),
                path: format!("/dir/{req_id}/file_{req_id}.rs"),
                is_dir: false,
                is_symlink: false,
            }],
            None,
        );
        if applied {
            self.fp_displayed_dir = req_id;
        }
        // `FilePickerRecvDirList(r)` is quantified inside `Next` (`\E r \in inFlightDirReqs : ...`);
        // recording `"Next"` with full state (dropping `req_id` from `inFlightDirReqs`) uniquely
        // constrains the transition to `FilePickerRecvDirList(req_id)`.
        self.record("Next", None);
        applied
    }

    fn verify_with_everystate(&self, trace_name: &str) {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ui_chrome_conform_{}_{}.jsonl",
            trace_name,
            std::process::id()
        ));
        let mut content = String::new();
        for line in &self.trace {
            content.push_str(&serde_json::to_string(line).expect("serialize observation"));
            content.push('\n');
        }
        std::fs::write(&path, &content).expect("write JSONL trace");

        let spec = spec_path();
        let output = Command::new("npx")
            .args([
                "-y",
                "everystate",
                "conform",
                "-trace",
                path.to_str().expect("utf8 temp path"),
                spec.to_str().expect("utf8 spec path"),
            ])
            .output()
            .expect("failed to execute `npx -y everystate conform`");

        let _ = std::fs::remove_file(&path);

        assert!(
            output.status.success(),
            "`everystate conform` failed (exit {:?})\nstdout:\n{}\nstderr:\n{}\ntrace:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            content,
        );
    }
}

#[test]
fn everystate_conform_ui_overlay_focus_viewer_and_file_picker_interleaved() {
    let mut h = ConformHarness::new();

    // 1. Focus stack: open Modal, open ContextMenu on top, close ContextMenu -> MUST restore Modal!
    h.open_modal();
    h.open_context_menu();
    h.close_context_menu();
    assert_eq!(
        h.tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp)
    );
    h.close_modal();
    assert_eq!(h.tree.focus.owner(), FocusOwner::Terminal);

    // 2. Viewer async loads out-of-order: gen 1 starts, gen 2 starts, gen 2 finishes, stale gen 1 dropped!
    let g1 = h.viewer_start_load_tab1();
    assert_eq!(g1, 1);
    let g2 = h.viewer_start_load_tab1();
    assert_eq!(g2, 2);
    assert!(h.viewer_complete_load_tab1(g2));
    assert!(
        !h.viewer_complete_load_tab1(g1),
        "stale gen 1 must be rejected"
    );

    // 3. Viewer cross-tab search invalidation: open search on Tab 1 (Text), switch to Tab 2 (Image) -> search closes!
    h.viewer_open_search();
    h.viewer_switch_tab();
    assert!(!h.tree.viewer.search.open);
    assert_eq!(h.tree.viewer.search.bound_tab_id(), None);
    h.viewer_switch_tab(); // back to Tab 1

    // 4. FilePicker async navigation: req 1 starts -> Enter BLOCKED while Loading -> req 2 starts ->
    //    stale req 1 dropped (stays Loading!) -> req 2 applied (Ready) -> Enter succeeds!
    let r1 = h.fp_start_navigate();
    assert_eq!(r1, 1);
    // Directly verify Enter is rejected while Loading (cannot accept stale directory):
    assert_eq!(
        h.fp_modal.handle_key(ModalKey::Enter),
        ModalKeyOutcome::Consumed
    );

    let r2 = h.fp_start_navigate();
    assert_eq!(r2, 2);
    assert_eq!(
        h.fp_modal.handle_key(ModalKey::Enter),
        ModalKeyOutcome::Consumed
    );

    assert!(
        !h.fp_recv_dir_list(r1),
        "stale list_dir req 1 must be dropped"
    );
    assert!(matches!(
        h.fp_modal.file_picker_phase(),
        Some(FilePickerPhase::Loading { request_id: 2, .. })
    ));
    assert!(h.fp_recv_dir_list(r2), "latest list_dir req 2 must apply");
    h.fp_press_enter();

    h.verify_with_everystate("interleaved");
}

#[test]
fn everystate_conform_close_modal_under_context_menu_and_in_order_loads() {
    let mut h = ConformHarness::new();

    // ContextMenu alone -> Terminal
    h.open_context_menu();
    h.close_context_menu();

    // Modal + ContextMenu -> CloseModal keeps ContextMenu focused -> CloseContextMenu -> Terminal
    h.open_modal();
    h.open_context_menu();
    h.close_modal();
    assert_eq!(h.tree.focus.owner(), FocusOwner::ContextMenu);
    h.close_context_menu();
    assert_eq!(h.tree.focus.owner(), FocusOwner::Terminal);

    // In-order viewer loads: 1 then 2
    let g1 = h.viewer_start_load_tab1();
    assert!(h.viewer_complete_load_tab1(g1));
    let g2 = h.viewer_start_load_tab1();
    assert!(h.viewer_complete_load_tab1(g2));

    // Sequential FilePicker navigations: req 1 Ready -> Enter -> req 2 Ready -> Enter
    let r1 = h.fp_start_navigate();
    assert!(h.fp_recv_dir_list(r1));
    h.fp_press_enter();
    let r2 = h.fp_start_navigate();
    assert!(h.fp_recv_dir_list(r2));
    h.fp_press_enter();

    h.verify_with_everystate("modal_under_menu_and_inorder");
}

#[test]
fn everystate_conform_rejects_violating_focus_theft_trace() {
    // Negative sanity check: proves `everystate conform` is non-vacuous and rejects a trace where
    // closing ContextMenu steals focus to "Terminal" while Modal is still open (exit 20).
    let mut h = ConformHarness::new();
    h.open_modal();
    h.open_context_menu();
    // Mutate a synthetic violating CloseContextMenu step claiming focus dropped to "Terminal".
    let mut bad_state = h.observe_state();
    bad_state["contextMenuOpen"] = json!(false);
    bad_state["focusOwner"] = json!("Terminal");
    h.trace.push(json!({
        "action": "CloseContextMenu",
        "state": bad_state,
    }));

    let mut path = std::env::temp_dir();
    path.push(format!(
        "ui_chrome_conform_negative_{}.jsonl",
        std::process::id()
    ));
    let mut content = String::new();
    for line in &h.trace {
        content.push_str(&serde_json::to_string(line).expect("serialize observation"));
        content.push('\n');
    }
    std::fs::write(&path, &content).expect("write negative JSONL trace");

    let spec = spec_path();
    let output = Command::new("npx")
        .args([
            "-y",
            "everystate",
            "conform",
            "-trace",
            path.to_str().expect("utf8 temp path"),
            spec.to_str().expect("utf8 spec path"),
        ])
        .output()
        .expect("failed to execute `npx -y everystate conform`");
    let _ = std::fs::remove_file(&path);

    assert_eq!(
        output.status.code(),
        Some(20),
        "violating trace MUST be rejected with exit 20, got {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

// ---------------------------------------------------------------------------
// Targeted regression tests for Phase-2 bug fixes across ui-chrome
// ---------------------------------------------------------------------------

#[test]
fn viewer_selection_viewport_rects_with_empty_row_map_never_panics() {
    let mut txt = TextViewerState::new("fn main() {}\n", Some("rust".to_owned()), false);
    // Simulate a state where `cached_row_map` was cleared (e.g. before layout/render).
    txt.cached_row_map.clear();
    assert!(txt.cached_row_map.is_empty());
    txt.begin_selection(TextDocPos { row: 0, col: 0 }, 1);
    txt.drag_selection(TextDocPos { row: 0, col: 5 });
    let rects = txt.selection_viewport_rects();
    assert!(
        rects.is_empty(),
        "empty cached_row_map must return empty rects without underflow panic"
    );
}

#[test]
fn sidebar_overlay_to_top_tabbar_renders_tabbar_without_ghost() {
    let mut tree = UiTree::new();
    tree.layout_cfg.toolbar_position = ToolbarPosition::Left;
    tree.layout_cfg.toolbar_behavior = ToolbarBehavior::OnHover;
    tree.layout_cfg.toolbar_revealed = true;

    let input = UiFrameInput {
        viewport_w: 1280.0,
        viewport_h: 800.0,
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
                tabs: vec![SidebarTabView {
                    window_id: "w1".into(),
                    card: tr3x_bridge::t3_session::build_tab_card("shell", None, None, None, None),
                    active: true,
                    muted: false,
                    unread: false,
                    pane_count: 1,
                    icon_override: None,
                }],
            }],
        }],
        active_host_id: "local".into(),
        active_session_id: "s1".into(),
        active_session_label: "work".into(),
        split_root: None,
        zoomed_pane: None,
        hovered_header_pane: None,
        floating_layers: vec![],
        pane_metas: vec![],
        dnd_overlay: None,
        fill_horizontal_tabs: false,
    };
    let theme = Theme::default();
    let t0 = Instant::now();
    let _ = tree.render(&input, &theme, t0, 0.0);

    // Switch immediately from Left overlay sidebar -> Top Always tab bar.
    tree.layout_cfg.toolbar_position = ToolbarPosition::Top;
    tree.layout_cfg.toolbar_behavior = ToolbarBehavior::Always;
    tree.layout_cfg.toolbar_revealed = false;

    let out = tree.render(&input, &theme, t0 + Duration::from_millis(16), 0.0);
    out.draw_list
        .validate_invariants()
        .expect("top tabbar draw list valid");
    assert!(
        out.chrome.tab_bar.is_some(),
        "Top tab bar must be laid out immediately"
    );
    assert!(
        out.draw_list
            .hits
            .iter()
            .any(|h| h.target == HitTarget::SessionSwitcherPill),
        "Top tab bar must render instead of being hidden by a stale sidebar overlay ghost"
    );
}

#[test]
fn modal_early_close_does_not_keep_open_spring_spinning() {
    let mut tree = UiTree::new();
    let t0 = Instant::now();
    tree.open_modal(ModalState::open_shortcuts_help());
    assert!(tree.has_active_animations());
    tree.tick_animations(t0 + Duration::from_millis(16));
    // Close mid-open before open spring settles.
    tree.close_modal();
    // Advance until closing shadow finishes.
    let mut now = t0 + Duration::from_millis(16);
    for _ in 0..120 {
        now += Duration::from_millis(16);
        tree.tick_animations(now);
    }
    assert!(
        !tree.has_active_animations(),
        "modal_open_progress must be consumed into ClosingShadow and settle to Idle"
    );
}

#[test]
fn hidden_sidebar_filter_does_not_filter_rows() {
    let mut tree = UiTree::new();
    tree.sidebar.open_filter();
    tree.sidebar.filter_input.insert_str("zzzz_no_match");
    // Close filter without manually clearing text — hidden filter must not filter!
    tree.sidebar.filter_open = false;

    let hosts = vec![SidebarHostView {
        host_id: "local".into(),
        label: "Local".into(),
        is_local: true,
        connection: HostConnectionState::Online,
        collapsed: false,
        sessions: vec![SidebarSessionView {
            session_id: "s1".into(),
            label: "dev".into(),
            active: true,
            collapsed: false,
            muted: false,
            tabs: vec![SidebarTabView {
                window_id: "w1".into(),
                card: tr3x_bridge::t3_session::build_tab_card("cargo test", None, None, None, None),
                active: true,
                muted: false,
                unread: false,
                pane_count: 1,
                icon_override: None,
            }],
        }],
    }];
    let mut dl = UiDrawList::new();
    render_sidebar(
        &mut dl,
        RectF::new(0.0, 0.0, 260.0, 600.0),
        None,
        false,
        false,
        &hosts,
        &tree.sidebar,
        tree.focus.current(),
        UiInteraction::default(),
        &Theme::default(),
        0.0,
        None,
    );
    assert!(
        dl.hits.iter().any(
            |h| matches!(&h.target, HitTarget::TabCard { window_id, .. } if window_id == "w1")
        ),
        "tab row must remain visible when filter bar is closed even if filter_input holds stale text"
    );
}

#[test]
fn right_click_metadata_tracks_zero_tab_expanded_and_muted_sessions() {
    let mut tree = UiTree::new();
    let input = UiFrameInput {
        viewport_w: 1280.0,
        viewport_h: 800.0,
        hosts: vec![SidebarHostView {
            host_id: "local".into(),
            label: "Local".into(),
            is_local: true,
            connection: HostConnectionState::Online,
            collapsed: false,
            sessions: vec![SidebarSessionView {
                session_id: "empty-expanded".into(),
                label: "t3-empty".into(),
                active: true,
                collapsed: false,
                muted: true,
                tabs: vec![],
            }],
        }],
        active_host_id: "local".into(),
        active_session_id: "empty-expanded".into(),
        active_session_label: "t3-empty".into(),
        split_root: None,
        zoomed_pane: None,
        hovered_header_pane: None,
        floating_layers: vec![],
        pane_metas: vec![],
        dnd_overlay: None,
        fill_horizontal_tabs: false,
    };
    let out = tree.render(&input, &Theme::default(), Instant::now(), 0.0);
    let sess_hit = out
        .draw_list
        .hits
        .iter()
        .find(|h| {
            matches!(
                &h.target,
                HitTarget::SessionRow { session_id, .. }
                    | HitTarget::SessionChevron { session_id, .. }
                    if session_id == "empty-expanded"
            )
        })
        .expect("session row hit");
    let (sx, sy) = sess_hit.rect.center();
    let _ = tree.handle_click(&out.draw_list, sx, sy, true);
    let menu = tree.context_menu.as_ref().expect("context menu opened");
    let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"Collapse Session"),
        "expanded 0-tab session must show 'Collapse Session', got {labels:?}"
    );
    assert!(
        labels.contains(&"Unmute Session"),
        "muted session must show 'Unmute Session', got {labels:?}"
    );
}

#[test]
fn closing_lower_overlays_never_steals_focus_from_open_modal() {
    let mut tree = UiTree::new();
    tree.focus.focus_terminal(Some("b1".into()));
    tree.open_find_bar();
    tree.sidebar.open_filter();
    tree.open_modal(ModalState::open_shortcuts_help());
    assert_eq!(
        tree.focus.current(),
        &FocusTarget::Modal(ui_chrome::ModalKind::ShortcutsHelp)
    );

    // Closing FindBar while Modal is open must preserve Modal focus!
    tree.close_find_bar();
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp)
    );

    // Opening & closing ContextMenu over Modal must restore Modal focus!
    tree.open_context_menu(ContextMenuState::for_pane(10.0, 10.0, "b1", false, false));
    assert_eq!(tree.focus.owner(), FocusOwner::ContextMenu);
    tree.close_context_menu();
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp)
    );

    // Closing Modal with SidebarFilter still open restores SidebarFilter (highest remaining)!
    tree.close_modal();
    assert_eq!(tree.focus.owner(), FocusOwner::SidebarFilter);
}

#[test]
fn find_bar_never_renders_zero_of_n_and_shows_invalid_regex() {
    let mut fb = ui_chrome::FindBarState::default();
    fb.open();
    fb.input.insert_str("needle");
    // Simulate legacy bug state: total_matches=5 while current_match=0.
    fb.total_matches = 5;
    fb.current_match = 0;

    let mut dl = UiDrawList::new();
    render_find_bar(
        &mut dl,
        RectF::new(0.0, 0.0, 800.0, 600.0),
        &fb,
        UiInteraction::default(),
        &Theme::default(),
    );
    assert!(
        dl.primitives
            .iter()
            .any(|p| matches!(p, UiPrimitive::Text { text, .. } if text == "1/5")),
        "must render clamped '1/5' instead of '0/5'"
    );

    fb.set_invalid_regex(Some("unclosed group".into()));
    assert!(matches!(
        fb.match_summary(),
        FindMatchSummary::InvalidRegex(_)
    ));
    let mut dl2 = UiDrawList::new();
    render_find_bar(
        &mut dl2,
        RectF::new(0.0, 0.0, 800.0, 600.0),
        &fb,
        UiInteraction::default(),
        &Theme::default(),
    );
    assert!(
        dl2.primitives
            .iter()
            .any(|p| matches!(p, UiPrimitive::Text { text, .. } if text == "ERR")),
        "invalid regex must display 'ERR'"
    );
}

#[test]
fn diagnostics_and_shortcuts_help_scroll_are_strictly_bounded() {
    let snap = DiagnosticsSnapshot {
        app_version: "0.1".into(),
        vt_version: "0.1".into(),
        gpu_adapter: "TestGPU".into(),
        gpu_backend: "Vulkan".into(),
        frame_times_us: vec![4_000; 10],
        avg_frame_ms: 4.0,
        p95_frame_ms: 4.5,
        max_frame_ms: 5.0,
        last_draw_calls: 1,
        last_quads: 10,
        last_glyphs: 20,
        hosts: vec![DiagnosticsHostRow {
            label: "local".into(),
            status: "online".into(),
            tailscale_summary: "off".into(),
            dropped_events: 0,
            active_streams: 1,
        }],
        keymap_warnings: vec![],
        active_ports: vec![],
        active_tunnels: vec![],
        resume_records: vec![],
    };
    let expected_max = diagnostics_max_scroll(&snap);
    let mut diag = ModalState::open_diagnostics(snap);
    for _ in 0..500 {
        diag.handle_key(ModalKey::Down);
    }
    if let ModalContent::Diagnostics { scroll_row, .. } = &diag.content {
        assert_eq!(*scroll_row, expected_max);
    } else {
        panic!("expected Diagnostics");
    }

    let mut help = ModalState::open_shortcuts_help();
    for _ in 0..200 {
        help.handle_key(ModalKey::Down);
    }
    let key_max = match &help.content {
        ModalContent::ShortcutsHelp { scroll_row } => *scroll_row,
        _ => panic!("expected ShortcutsHelp"),
    };
    assert!(
        !help.scroll_by(10),
        "wheel scroll must share keyboard max bound"
    );
    let wheel_max = match &help.content {
        ModalContent::ShortcutsHelp { scroll_row } => *scroll_row,
        _ => panic!("expected ShortcutsHelp"),
    };
    assert_eq!(key_max, wheel_max);
}

#[test]
fn stale_settings_keys_rejected_and_ios_busy_gated() {
    let mut snap = SettingsViewSnapshot::from_config(
        &ui_chrome::ChromeLayoutConfig::default(),
        omarchy_theme::MaterialStyle::default(),
        true,
        true,
        true,
    )
    .with_server_status(ServerSettingsSnapshot {
        state: LocalServerState::Stopped,
        confirm_stop: true, // invalid in Stopped state!
        ..ServerSettingsSnapshot::default()
    })
    .with_ios_pairing(IosPairingSnapshot {
        state: TailscalePairState::Disabled { error: None },
        busy: true,
        ..IosPairingSnapshot::default()
    });
    assert!(
        !snap.server.is_confirming_stop(),
        "Stopped server must never report confirming_stop"
    );
    let mut modal = ModalState::open_settings_category(snap.clone(), SettingsCategory::Server);
    // Stale click on `server_stop` while Stopped must be rejected (not arm confirm_stop or dispatch).
    assert_eq!(
        modal.activate_setting_key("server_stop"),
        ModalKeyOutcome::Consumed
    );
    assert_eq!(
        modal.activate_setting_key("ios_allow_tailnet_members"),
        ModalKeyOutcome::Consumed
    );
    // Busy iOS toggle must be gated!
    assert_eq!(
        modal.activate_setting_key("ios_toggle_tailscale"),
        ModalKeyOutcome::Consumed
    );
    // Once not busy, toggle dispatches!
    snap.ios_pairing.busy = false;
    let mut modal2 = ModalState::open_settings_category(snap, SettingsCategory::ConnectIos);
    assert_eq!(
        modal2.activate_setting_key("ios_toggle_tailscale"),
        ModalKeyOutcome::Action(UiAction::UpdateSetting(SettingChange::IosToggleTailscale))
    );
}

#[test]
fn qr_matrix_and_file_location_reject_invalid_inputs() {
    assert!(QrMatrix::new(0, vec![]).is_none());
    assert!(QrMatrix::new(2, vec![true, false]).is_none());
    let qr = QrMatrix::new(2, vec![true, false, false, true]).unwrap();
    assert!(qr.get(0, 0));
    assert!(!qr.get(2, 0), "x == size must not wrap into row 1");
    assert!(!qr.get(0, 2));

    assert_eq!(FileLocation::from_raw(Some(0), None, None), None);
    assert_eq!(
        FileLocation::from_raw(Some(20), Some(10), None),
        Some(FileLocation::LineRange {
            start: std::num::NonZeroU32::new(10).unwrap(),
            end: std::num::NonZeroU32::new(20).unwrap(),
        })
    );
}

#[test]
fn pdf_loading_indicator_renders_and_viewer_metrics_do_not_clobber_wrong_variant() {
    let mut viewer = ViewerState::new();
    let mut pdf = PdfViewerState::new(1, 1, 5, 612, 792, Some(2048), None);
    let req = pdf.begin_page_load(2);
    assert!(pdf.loading_page);
    let tab_id = viewer.open_or_focus_tab("/work/spec.pdf", None, ViewerContent::Pdf(pdf));
    let split = ui_chrome::layout_workspace_with_viewer(
        RectF::new(0.0, 0.0, 1200.0, 700.0),
        true,
        false,
        0.5,
        &ui_chrome::ChromeLayoutConfig::default(),
    )
    .unwrap();
    let mut dl = UiDrawList::new();
    let out = render_viewer(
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
    dl.validate_invariants().unwrap();
    assert!(
        dl.primitives
            .iter()
            .any(|p| matches!(p, UiPrimitive::Text { text, .. } if text.contains("Loading"))),
        "PDF loading state must render loading indicator"
    );
    assert_eq!(out.metrics.active_tab_id, Some(tab_id));

    // Feeding stale Text metrics with wrong active_tab_id must not mutate PDF tab.
    let mut stale_metrics = ViewerRenderMetrics::default();
    stale_metrics.active_tab_id = Some(tab_id + 99);
    viewer.sync_render_metrics(&stale_metrics);
    if let Some(ViewerContent::Pdf(pdf_after)) = viewer.tab_by_id(tab_id).map(|t| &t.content) {
        assert!(pdf_after.loading_page);
        assert!(matches!(
            pdf_after.load_state(),
            ui_chrome::PdfPageLoadState::Loading { request_gen, .. } if request_gen == req
        ));
    } else {
        panic!("expected Pdf tab");
    }
    assert_eq!(
        viewer.tab_by_id(tab_id).unwrap().resolved_kind(),
        ViewerTabKind::Pdf
    );
}

#[test]
fn expired_rex_prompt_modal_other_row_and_checkbox_close_instead_of_mutating() {
    use tr3x_bridge::prompts::{PromptBody, PromptItem, PromptRequest, PromptSession, PromptSpec};

    // 1. Expired PickSingle with allow_other: clicking ModalOtherRow closes modal & returns CloseModal.
    let expired_start = Instant::now() - Duration::from_secs(10);
    let pick_req = PromptRequest {
        call_id: "call-other".to_owned(),
        action: None,
        timeout_ms: 1_000,
        prompt: PromptSpec {
            kind: "pick".to_owned(),
            title: "Snooze".to_owned(),
            placeholder: Some("Type duration…".to_owned()),
            value: None,
            confirm: Some("Snooze".to_owned()),
            multiple: false,
            allow_other: true,
            items: Some(vec![PromptItem {
                id: "15m".to_owned(),
                title: "15 minutes".to_owned(),
                subtitle: None,
                detail: None,
                icon: None,
                selected: false,
            }]),
        },
    };
    let mut sess = PromptSession::from_request(pick_req, expired_start).expect("valid prompt");
    sess.set_input_text("45m");
    let mut tree = UiTree::new();
    tree.open_rex_prompt(sess);
    let mut dl = UiDrawList::new();
    dl.push_hit(
        RectF::new(0.0, 0.0, 100.0, 40.0),
        HitTarget::ModalOtherRow,
        ui_chrome::z_layer::MODAL + 1,
    );
    let action = tree.handle_click(&dl, 50.0, 20.0, false);
    assert_eq!(
        action,
        UiAction::CloseModal,
        "expired ModalOtherRow click must close modal instead of staying stuck"
    );
    assert!(tree.modal.is_none());

    // 2. PickMultiple: non-expired toggle_checkbox_row_at toggles cleanly; expired returns Closed without mutating.
    let t0 = Instant::now();
    let multi_req = PromptRequest {
        call_id: "call-multi".to_owned(),
        action: None,
        timeout_ms: 5_000,
        prompt: PromptSpec {
            kind: "pick".to_owned(),
            title: "Select".to_owned(),
            placeholder: Some("Filter…".to_owned()),
            value: None,
            confirm: Some("Apply".to_owned()),
            multiple: true,
            allow_other: false,
            items: Some(vec![
                PromptItem {
                    id: "a".to_owned(),
                    title: "Alpha".to_owned(),
                    subtitle: None,
                    detail: None,
                    icon: None,
                    selected: false,
                },
                PromptItem {
                    id: "b".to_owned(),
                    title: "Beta".to_owned(),
                    subtitle: None,
                    detail: None,
                    icon: None,
                    selected: false,
                },
            ]),
        },
    };
    let multi_sess = PromptSession::from_request(multi_req, t0).expect("valid multi prompt");
    let mut modal = ModalState::open_rex_prompt(multi_sess);
    assert_eq!(
        modal.toggle_checkbox_row_at(1, t0 + Duration::from_millis(100)),
        ModalKeyOutcome::Consumed
    );
    if let ModalContent::RexPrompt { session, .. } = &modal.content {
        assert!(matches!(
            session.body(),
            PromptBody::PickMultiple { focused_row: 1, checked_ids, .. } if checked_ids.contains("b")
        ));
    } else {
        panic!("expected RexPrompt");
    }

    // After timeout, toggling checkbox must return Closed and MUST NOT mutate row 0!
    assert_eq!(
        modal.toggle_checkbox_row_at(0, t0 + Duration::from_secs(10)),
        ModalKeyOutcome::Closed
    );
    if let ModalContent::RexPrompt { session, .. } = &modal.content {
        assert!(matches!(
            session.body(),
            PromptBody::PickMultiple { focused_row: 1, checked_ids, .. } if !checked_ids.contains("a") && checked_ids.contains("b")
        ));
    } else {
        panic!("expected RexPrompt");
    }
}

#[test]
fn pdf_complete_page_load_rejects_stale_and_post_idle_deliveries() {
    let mut pdf = PdfViewerState::new(1, 1, 10, 612, 792, Some(2048), None);
    let g1 = pdf.begin_page_load(2);
    let g2 = pdf.begin_page_load(5);

    // g2 completes first -> transitions to Idle on page 5.
    assert!(pdf.complete_page_load(g2, 20, 5, 10, 612, 792, None, None));
    assert_eq!(pdf.current_page, 5);
    assert!(!pdf.loading_page);

    // Late g1 arrival after Idle MUST be rejected and MUST NOT clobber page 5!
    assert!(
        !pdf.complete_page_load(g1, 10, 2, 10, 612, 792, None, None),
        "stale g1 arriving after Idle must be rejected"
    );
    assert_eq!(pdf.current_page, 5);
    assert_eq!(pdf.texture_key, 20);

    // Duplicate g2 delivery while Idle MUST also be rejected.
    assert!(
        !pdf.complete_page_load(g2, 99, 6, 10, 612, 792, None, None),
        "duplicate completion while Idle must be rejected"
    );
    assert_eq!(pdf.current_page, 5);
    assert_eq!(pdf.texture_key, 20);
}

#[test]
fn file_picker_request_delivery_rejected_after_ready_or_failed() {
    let mut fp = ModalState::open_file_picker(
        FilePickerPurpose::InsertPath,
        "/dir/0",
        Some("remote".to_owned()),
        vec![],
        false,
    );
    let r1 = fp.begin_file_picker_navigate("/dir/1").unwrap();
    assert!(fp.set_file_picker_entries_for_request(
        r1,
        "/dir/1",
        vec![FilePickerEntry {
            name: "ok.rs".to_owned(),
            path: "/dir/1/ok.rs".to_owned(),
            is_dir: false,
            is_symlink: false,
        }],
        None,
    ));
    // Duplicate/late delivery for same r1 after Ready must be rejected!
    assert!(
        !fp.set_file_picker_entries_for_request(r1, "/dir/clobber", vec![], None),
        "duplicate entries delivery after Ready must be rejected"
    );
    assert!(
        !fp.set_file_picker_error_for_request(r1, "stale error"),
        "late error delivery after Ready must be rejected"
    );
    assert!(matches!(
        fp.file_picker_phase(),
        Some(FilePickerPhase::Ready { current_dir, entry_count: 1, nav_error: None }) if current_dir == "/dir/1"
    ));
}

#[test]
fn programmatic_open_find_bar_and_focus_viewer_never_steal_focus_from_modal_or_menu() {
    let mut tree = UiTree::new();
    tree.viewer.open_or_focus_tab(
        "/work/a.rs",
        None,
        ViewerContent::Text(TextViewerState::new("hello\n", Some("rust".into()), false)),
    );
    tree.open_modal(ModalState::open_shortcuts_help());
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp)
    );

    tree.open_find_bar();
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp),
        "open_find_bar must not steal focus from open Modal"
    );

    tree.focus_viewer();
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::Modal(ui_chrome::ModalKind::ShortcutsHelp),
        "focus_viewer must not steal focus from open Modal"
    );

    tree.open_context_menu(ContextMenuState::for_pane(10.0, 10.0, "b1", false, false));
    assert_eq!(tree.focus.owner(), FocusOwner::ContextMenu);
    tree.open_find_bar();
    tree.focus_viewer();
    assert_eq!(
        tree.focus.owner(),
        FocusOwner::ContextMenu,
        "open_find_bar / focus_viewer must not steal focus from open ContextMenu"
    );
}
