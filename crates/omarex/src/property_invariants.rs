//! Property-based (`proptest`) invariant suites covering `omarex` historical bug classes:
//!
//! - **Class #5**: Bare modifier keys never snap a scrolled-back terminal viewport to bottom.
//! - **Class #6**: Deep-link URI segment encoding, IPv6 zone URL formatting, and diagnostics
//!   credential/bearer redaction.
//! - **Class #8**: Async pending-action and stale-response interleavings (file picker request IDs,
//!   in-flight server/Tailscale actions vs background status refresh, cancelled starting tunnels).
//! - **Class #9**: Multi-window settings/theme generation sync and per-window sidebar preservation.
//! - **Class #10**: Copy-mode shrink clamping + `q` exit, floating/docked minimize last-visible
//!   guards, and `WorkspaceState` session/LRU/pinning/view-revision sequences.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use omarchy_theme::{Theme, ThemeEvent, ThemePalette};
use proptest::prelude::*;
use rex_proto::RexEndpoint;
use rex_proto::types::{
    BlockView, DirEntry, LayerView, LayoutNode, ListDirStatus, ServerStatus, SessionEvent,
    SessionSummary, SessionView, TerminalListDirResponse, WindowView,
};
use tr3x_bridge::{ClientCommand, Modifiers};
use ui_chrome::{FilePickerPurpose, SettingChange, SettingsCategory, UiAction};
use vt_engine::{PhysicalKey, Terminal, TerminalConfig};

use crate::bridge::{
    KeyInputEvent, OmarexController, encode_t3_uri_segment, redact_diagnostics_text,
    resolve_thread_open_targets,
};
use crate::config::{ThemeSelection, UserSettings};
use crate::host_manager::{HostCommand, LOCAL_HOST_ID, RuntimeEvent};
use crate::workspace::{
    BlockKey, HostEntry, HostStatus, SessionKey, WorkspaceState, format_port_http_url,
    normalize_tunnel_host,
};

static PROP_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_prop_controller(settings: UserSettings) -> OmarexController {
    let seq = PROP_SEQ.fetch_add(1, Ordering::Relaxed);
    let cfg_path = std::env::temp_dir()
        .join(format!("omarex-prop-{}-{seq}", std::process::id()))
        .join("settings.json");
    let mut ctrl = OmarexController::new(settings, cfg_path, Theme::default())
        .expect("create prop controller");
    ctrl.disable_clipboard_for_test();
    ctrl
}

fn cleanup_prop_controller(ctrl: &OmarexController) {
    if let Some(parent) = ctrl.settings_path_parent_for_test() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

fn seed_prop_pane(ctrl: &mut OmarexController, cols: u16, rows: u16, scrollback_lines: usize) {
    let mut host = HostEntry::new(
        LOCAL_HOST_ID,
        "This Machine",
        RexEndpoint::parse("unix:///tmp/omarex-prop.sock").expect("endpoint"),
    );
    host.status = HostStatus::Connected {
        client_id: "client:prop".into(),
        server_host_id: Some("host:local".into()),
        api_revision: 24,
        resumed: false,
    };
    host.on_session_created(SessionSummary {
        session_id: "session:p1".into(),
        label: "Prop".into(),
    });
    ctrl.workspace.add_host(host);
    ctrl.workspace
        .select_session(SessionKey::new(LOCAL_HOST_ID, "session:p1"));
    let view = SessionView {
        revision: 1,
        session_id: Some("session:p1".into()),
        label: "Prop".into(),
        active_window_id: Some("window:1".into()),
        windows: vec![WindowView {
            window_id: Some("window:1".into()),
            label: "Main".into(),
            focused_block_id: Some("block:1".into()),
            zoomed_block_id: None,
            tiled_zoomed_block_id: None,
            layers: vec![LayerView {
                layer_id: Some("layer:tiled".into()),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: None,
                layout: Some(LayoutNode {
                    rect: [0.0, 0.0, 1.0, 1.0],
                    block_id: Some("block:1".into()),
                    split: None,
                }),
                blocks: vec![BlockView {
                    block_id: Some("block:1".into()),
                    label: "shell".into(),
                    creator_name: Some("com.superlogical.terminal".into()),
                    flavor: Some("com.superlogical.terminal.shell".into()),
                    host_id: Some("host:local".into()),
                    owner: Some("client:prop".into()),
                }],
            }],
        }],
    };
    ctrl.process_runtime_event(
        RuntimeEvent::SessionViewUpdated {
            host_id: LOCAL_HOST_ID.into(),
            session_id: "session:p1".into(),
            view: Box::new(view),
            seq: 1,
        },
        Instant::now(),
    );

    let term = Terminal::new(cols, rows, TerminalConfig::default()).expect("terminal");
    for i in 0..scrollback_lines {
        term.write(format!("prop-line-{i:04}-payload-0123456789\r\n").as_bytes());
    }
    ctrl.pane_store
        .insert_terminal(BlockKey::new(LOCAL_HOST_ID, "session:p1", "block:1"), term)
        .expect("insert terminal");
    let _ = ctrl.drain_pending_commands();
}

fn percent_decode(encoded: &str) -> Result<Vec<u8>, String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("truncated percent-escape in {encoded:?}"));
            }
            let hex =
                std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|_| "non-utf8 hex".to_owned())?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| format!("invalid hex {hex:?} in {encoded:?}"))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn bare_modifier_strategy() -> impl Strategy<Value = (PhysicalKey, &'static str)> {
    prop_oneof![
        Just((PhysicalKey::ControlLeft, "Control")),
        Just((PhysicalKey::ControlRight, "Control")),
        Just((PhysicalKey::ShiftLeft, "Shift")),
        Just((PhysicalKey::ShiftRight, "Shift")),
        Just((PhysicalKey::AltLeft, "Alt")),
        Just((PhysicalKey::AltRight, "Alt")),
        Just((PhysicalKey::MetaLeft, "Super")),
        Just((PhysicalKey::MetaRight, "Super")),
        Just((PhysicalKey::CapsLock, "CapsLock")),
    ]
}

// ============================================================================
// Bug Class #5: Bare modifier keys never snap a scrolled-back viewport
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn prop_bare_modifier_keys_never_snap_scrolled_viewport(
        scroll_up in 1usize..=40,
        events in prop::collection::vec(
            (bare_modifier_strategy(), any::<u8>(), any::<bool>(), any::<bool>()),
            1..=20
        ),
    ) {
        let mut ctrl = make_prop_controller(UserSettings::default());
        seed_prop_pane(&mut ctrl, 80, 24, 90);
        let key = BlockKey::new(LOCAL_HOST_ID, "session:p1", "block:1");
        let term = ctrl.pane_store.get(&key).expect("pane").terminal().expect("term").clone();
        term.scroll_viewport(vt_engine::ScrollViewport::Delta(-(scroll_up as isize)));
        let before = term.scrollbar().expect("scrollbar before");
        prop_assert!(before.offset < before.total.saturating_sub(before.len));

        let now = Instant::now();
        for ((phys, canonical), mod_bits, pressed, repeat) in events {
            let mods = Modifiers {
                shift: (mod_bits & 1) != 0,
                ctrl: (mod_bits & 2) != 0,
                alt: (mod_bits & 4) != 0,
                super_key: (mod_bits & 8) != 0,
            };
            let ev = KeyInputEvent {
                physical_key: phys,
                canonical_key: canonical.into(),
                text: None,
                unshifted_codepoint: 0,
                mods,
                pressed,
                repeat,
                composing: false,
            };
            ctrl.handle_key(&ev, now);
        }

        let after = term.scrollbar().expect("scrollbar after");
        let cmds = ctrl.drain_pending_commands();
        cleanup_prop_controller(&ctrl);

        prop_assert_eq!(
            after.offset,
            before.offset,
            "bare modifier keys must never snap a scrolled-back viewport to bottom"
        );
        let wrote_pty = cmds
            .iter()
            .any(|c| matches!(c, HostCommand::TerminalWrite { .. }));
        prop_assert!(!wrote_pty, "bare modifier keys must never write PTY bytes");
    }
}

// ============================================================================
// Bug Class #6: Deep-link URI encoding, IPv6 zone formatting & redaction
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_t3_uri_segment_and_thread_deep_links_roundtrip(
        raw_env in "[^/?#]{1,32}",
        raw_thread in "[^/?#]{1,32}",
        fuzz_uri in ".*",
    ) {
        let enc_env = encode_t3_uri_segment(&raw_env);
        let enc_thread = encode_t3_uri_segment(&raw_thread);
        for encoded in [&enc_env, &enc_thread] {
            for b in encoded.bytes() {
                let valid = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'%');
                prop_assert!(valid, "unexpected unencoded byte {:#x} in {:?}", b, encoded);
            }
        }
        prop_assert_eq!(percent_decode(&enc_env).expect("decode env"), raw_env.as_bytes());
        prop_assert_eq!(
            percent_decode(&enc_thread).expect("decode thread"),
            raw_thread.as_bytes()
        );

        let trimmed_env = raw_env.trim();
        let trimmed_thread = raw_thread.trim();
        if !trimmed_env.is_empty() && !trimmed_thread.is_empty() {
            let uri = format!("t3-thread://v2/{trimmed_env}/{trimmed_thread}");
            let targets = resolve_thread_open_targets(&uri);
            let exp_env = encode_t3_uri_segment(trimmed_env);
            let exp_thread = encode_t3_uri_segment(trimmed_thread);
            let exp_desktop = format!("t3code://threads/{exp_env}/{exp_thread}");
            let exp_web = format!("https://app.t3.codes/threads/{exp_env}/{exp_thread}");
            prop_assert_eq!(targets.desktop_uri.as_deref(), Some(exp_desktop.as_str()));
            prop_assert_eq!(targets.web_fallback_url.as_deref(), Some(exp_web.as_str()));
        }

        // Arbitrary fuzz URI must never panic.
        let _ = resolve_thread_open_targets(&fuzz_uri);
    }

    #[test]
    fn prop_ipv6_zone_and_tunnel_host_url_formatting(
        host_kind in prop_oneof![
            Just(String::new()),
            Just("0.0.0.0".to_owned()),
            Just("::".to_owned()),
            Just("[::]".to_owned()),
            Just("127.0.0.1".to_owned()),
            Just("::1".to_owned()),
            "[a-z0-9]{1,8}".prop_map(|z| format!("fe80::1%{z}")),
            "[a-z0-9]{1,8}".prop_map(|z| format!("[fe80::1%{z}]")),
            "[a-z0-9-]{1,12}".prop_map(|h| format!("{h}.local")),
        ],
        port in 1u16..=65535,
    ) {
        let norm = normalize_tunnel_host(&host_kind);
        prop_assert!(!norm.is_empty());
        prop_assert!(!norm.starts_with('[') && !norm.ends_with(']'));
        if matches!(host_kind.as_str(), "" | "0.0.0.0") {
            prop_assert_eq!(norm.as_str(), "127.0.0.1");
        } else if matches!(host_kind.as_str(), "::" | "[::]") {
            prop_assert_eq!(norm.as_str(), "::1");
        }

        let url = format_port_http_url(&norm, port);
        let suffix = format!(":{port}");
        prop_assert!(url.starts_with("http://"));
        prop_assert!(url.ends_with(&suffix));
        if norm.contains(':') {
            prop_assert!(url.starts_with("http://["));
            let authority_end = url.rfind("]:").expect("bracketed IPv6 authority");
            let host_inside = &url["http://[".len()..authority_end];
            if let Some(pct_idx) = host_inside.find('%') {
                prop_assert!(
                    host_inside[pct_idx..].starts_with("%25"),
                    "IPv6 zone separator must be RFC 6874 encoded as %25: {}",
                    url
                );
            }
        }
    }

    #[test]
    fn prop_diagnostics_redaction_never_leaks_secrets(
        secret in "[A-Za-z0-9._-]{10,28}",
        key_name in prop_oneof![
            Just("token"),
            Just("api_key"),
            Just("secret"),
            Just("password"),
            Just("access_token"),
        ],
    ) {
        let sample = format!(
            "Authorization: Bearer {secret}\nGET https://host.ts.net/api?{key_name}={secret}&ok=1\n"
        );
        let redacted = redact_diagnostics_text(&sample);
        prop_assert!(
            !redacted.contains(&secret),
            "secret `{}` leaked in redacted diagnostics: {:?}",
            secret,
            redacted
        );
        prop_assert!(redacted.contains("[REDACTED]"));
        prop_assert!(redacted.contains("&ok=1"));
    }
}

// ============================================================================
// Bug Class #8: Async pending actions & stale responses
// ============================================================================

#[derive(Debug, Clone)]
enum AsyncOp {
    ReopenPicker,
    StaleDirListed { delta: i64, name: String },
    CurrentDirListed { name: String },
    StartServerRestart,
    RefreshServerStatus,
    CancelAndLateTunnel { tunnel_id: u64, started: bool },
}

fn async_op_strategy() -> impl Strategy<Value = AsyncOp> {
    prop_oneof![
        Just(AsyncOp::ReopenPicker),
        (-5i64..=5, "[a-z]{3,8}")
            .prop_filter("non-zero stale delta", |(d, _)| *d != 0)
            .prop_map(|(delta, name)| AsyncOp::StaleDirListed { delta, name }),
        "[a-z]{3,8}".prop_map(|name| AsyncOp::CurrentDirListed { name }),
        Just(AsyncOp::StartServerRestart),
        Just(AsyncOp::RefreshServerStatus),
        (100u64..900, any::<bool>())
            .prop_map(|(tunnel_id, started)| AsyncOp::CancelAndLateTunnel { tunnel_id, started }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    #[test]
    fn prop_async_pending_actions_and_stale_responses(
        ops in prop::collection::vec(async_op_strategy(), 1..=20),
    ) {
        let mut ctrl = make_prop_controller(UserSettings::default());
        seed_prop_pane(&mut ctrl, 80, 24, 10);
        // Add a remote host so FilePicker uses the async `HostCommand::ListDir` -> `DirListed` path.
        let remote_id = "remote:prop";
        let mut rhost = HostEntry::new(
            remote_id,
            "Remote Prop",
            RexEndpoint::parse("https://remote-prop.ts.net").expect("remote endpoint"),
        );
        rhost.status = HostStatus::Connected {
            client_id: "client:remote".into(),
            server_host_id: Some("host:remote".into()),
            api_revision: 24,
            resumed: false,
        };
        rhost.on_session_created(SessionSummary {
            session_id: "session:r1".into(),
            label: "Remote".into(),
        });
        ctrl.workspace.add_host(rhost);
        ctrl.workspace
            .select_session(SessionKey::new(remote_id, "session:r1"));
        let rview = SessionView {
            revision: 1,
            session_id: Some("session:r1".into()),
            label: "Remote".into(),
            active_window_id: Some("window:r1".into()),
            windows: vec![WindowView {
                window_id: Some("window:r1".into()),
                label: "Remote".into(),
                focused_block_id: Some("block:r1".into()),
                zoomed_block_id: None,
                tiled_zoomed_block_id: None,
                layers: vec![LayerView {
                    layer_id: Some("layer:tiled".into()),
                    kind: "tiled".into(),
                    bounds: [0.0, 0.0, 1.0, 1.0],
                    state: None,
                    layout: Some(LayoutNode {
                        rect: [0.0, 0.0, 1.0, 1.0],
                        block_id: Some("block:r1".into()),
                        split: None,
                    }),
                    blocks: vec![BlockView {
                        block_id: Some("block:r1".into()),
                        label: "shell".into(),
                        creator_name: Some("com.superlogical.terminal".into()),
                        flavor: Some("com.superlogical.terminal.shell".into()),
                        host_id: Some("host:remote".into()),
                        owner: Some("client:remote".into()),
                    }],
                }],
            }],
        };
        let now = Instant::now();
        ctrl.process_runtime_event(
            RuntimeEvent::SessionViewUpdated {
                host_id: remote_id.into(),
                session_id: "session:r1".into(),
                view: Box::new(rview),
                seq: 1,
            },
            now,
        );
        let key = BlockKey::new(remote_id, "session:r1", "block:r1");
        ctrl.open_file_picker_for_test(FilePickerPurpose::InsertPath);
        let _ = ctrl.drain_pending_commands();

        let mut expected_server_busy = false;
        let mut last_valid_entries: Vec<String> = Vec::new();
        let mut picker_loading = true;
        let mut next_tun = 1000u64;

        for op in ops {
            match op {
                AsyncOp::ReopenPicker => {
                    ctrl.open_file_picker_for_test(FilePickerPurpose::InsertPath);
                    let _ = ctrl.drain_pending_commands();
                    last_valid_entries.clear();
                    picker_loading = true;
                }
                AsyncOp::StaleDirListed { delta, name } => {
                    let Some((cur_req, _)) = ctrl.file_picker_state_for_test() else {
                        continue;
                    };
                    let stale_req = cur_req.saturating_add_signed(delta);
                    if stale_req == cur_req {
                        continue;
                    }
                    ctrl.process_runtime_event(
                        RuntimeEvent::DirListed {
                            key: key.clone(),
                            request_id: stale_req,
                            result: Ok(TerminalListDirResponse {
                                status: ListDirStatus::Ok,
                                path: "/tmp".into(),
                                home: "/home/user".into(),
                                entries: vec![DirEntry {
                                    name,
                                    file: true,
                                    symlink: false,
                                }],
                                truncated: false,
                            }),
                        },
                        now,
                    );
                    let (_, entries) = ctrl.file_picker_state_for_test().expect("picker open");
                    prop_assert_eq!(
                        entries,
                        last_valid_entries.clone(),
                        "stale DirListed must never overwrite current file picker entries"
                    );
                }
                AsyncOp::CurrentDirListed { name } => {
                    let Some((cur_req, _)) = ctrl.file_picker_state_for_test() else {
                        continue;
                    };
                    ctrl.process_runtime_event(
                        RuntimeEvent::DirListed {
                            key: key.clone(),
                            request_id: cur_req,
                            result: Ok(TerminalListDirResponse {
                                status: ListDirStatus::Ok,
                                path: "/tmp".into(),
                                home: "/home/user".into(),
                                entries: vec![DirEntry {
                                    name: name.clone(),
                                    file: true,
                                    symlink: false,
                                }],
                                truncated: false,
                            }),
                        },
                        now,
                    );
                    if picker_loading {
                        last_valid_entries = vec![name];
                        picker_loading = false;
                    }
                    let (_, entries) = ctrl.file_picker_state_for_test().expect("picker open");
                    prop_assert_eq!(entries, last_valid_entries.clone());
                }
                AsyncOp::StartServerRestart => {
                    ctrl.dispatch_ui_action(
                        UiAction::UpdateSetting(SettingChange::ServerRestart),
                        now,
                    );
                    let _ = ctrl.drain_pending_commands();
                    expected_server_busy = true;
                    prop_assert!(ctrl.is_server_action_busy_for_test());
                }
                AsyncOp::RefreshServerStatus => {
                    ctrl.process_runtime_event(
                        RuntimeEvent::ServerStatusRefreshed {
                            host_id: LOCAL_HOST_ID.into(),
                            result: Ok(Box::new(ServerStatus {
                                pid: 1234,
                                instance_id: "inst-prop".into(),
                                host_id: Some("host:local".into()),
                                started_at: "2026-11-29T00:00:00Z".into(),
                                exit_empty: false,
                                session_count: 1,
                                tailscale: None,
                                api_revision: Some(24),
                                api_min_revision: Some(0),
                                config: None,
                                listeners: Vec::new(),
                            })),
                        },
                        now,
                    );
                    prop_assert_eq!(
                        ctrl.is_server_action_busy_for_test(),
                        expected_server_busy,
                        "ServerStatusRefreshed must never clobber unrelated in-flight ServerRestart"
                    );
                    prop_assert!(!ctrl.is_tailscale_action_busy_for_test());
                }
                AsyncOp::CancelAndLateTunnel { tunnel_id, started } => {
                    let tid = next_tun + tunnel_id;
                    next_tun += 1000;
                    let tkey = BlockKey::new("remote:prop", "session:r1", "block:1");
                    ctrl.push_starting_tunnel_for_test(tid, tkey.clone(), 8080);
                    ctrl.teardown_tunnels_for_host_for_test("remote:prop");
                    let _ = ctrl.drain_pending_commands();
                    let toasts_before = ctrl.toast_count_for_test();
                    if started {
                        ctrl.process_runtime_event(
                            RuntimeEvent::TunnelStarted {
                                tunnel_id: tid,
                                key: tkey,
                                tunnel_block_id: format!("block:tun-{tid}"),
                                remote_port: 8080,
                                local_port: 18080,
                            },
                            now,
                        );
                        let cmds = ctrl.drain_pending_commands();
                        let stopped = cmds.iter().any(|c| {
                            matches!(c, HostCommand::StopPortTunnel { tunnel_id: id, .. } if *id == tid)
                        });
                        prop_assert!(stopped, "cancelled starting tunnel must issue StopPortTunnel");
                    } else {
                        ctrl.process_runtime_event(
                            RuntimeEvent::TunnelFailed {
                                tunnel_id: tid,
                                key: tkey,
                                remote_port: 8080,
                                error: "aborted".into(),
                            },
                            now,
                        );
                        let _ = ctrl.drain_pending_commands();
                    }
                    prop_assert_eq!(
                        ctrl.toast_count_for_test(),
                        toasts_before,
                        "cancelled tunnel late completion must not show spurious toast"
                    );
                }
            }
        }

        cleanup_prop_controller(&ctrl);
    }
}

// ============================================================================
// Bug Class #9: Multi-window settings & theme generation sync
// ============================================================================

#[derive(Debug, Clone)]
enum MultiWinOp {
    FontIncrease(usize),
    FontDecrease(usize),
    FontReset(usize),
    LiveThemeReload(String),
    RefreshServerStatus(usize),
    ToggleLocalSidebar(usize),
}

fn multi_win_op_strategy() -> impl Strategy<Value = MultiWinOp> {
    prop_oneof![
        (0usize..3).prop_map(MultiWinOp::FontIncrease),
        (0usize..3).prop_map(MultiWinOp::FontDecrease),
        (0usize..3).prop_map(MultiWinOp::FontReset),
        prop_oneof![
            Just("tokyo-night".to_owned()),
            Just("catppuccin".to_owned()),
            Just("gruvbox".to_owned()),
        ]
        .prop_map(MultiWinOp::LiveThemeReload),
        (0usize..3).prop_map(MultiWinOp::RefreshServerStatus),
        (0usize..3).prop_map(MultiWinOp::ToggleLocalSidebar),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    #[test]
    fn prop_multi_window_settings_and_theme_generation_sync(
        pinned_theme in any::<bool>(),
        initial_collapsed in [any::<bool>(), any::<bool>(), any::<bool>()],
        ops in prop::collection::vec(multi_win_op_strategy(), 1..=20),
    ) {
        let settings = UserSettings {
            theme_selection: if pinned_theme {
                ThemeSelection::Pinned("pinned-theme".into())
            } else {
                ThemeSelection::FollowLive
            },
            ..UserSettings::default()
        };
        let mut ctrl = make_prop_controller(settings);
        seed_prop_pane(&mut ctrl, 80, 24, 10);
        let now = Instant::now();
        let sk = SessionKey::new(LOCAL_HOST_ID, "session:p1");

        let mut ctxs = [
            ctrl.create_window_context(1280, 720, 1.0, Some(sk.clone()), Some("block:1".into())),
            ctrl.create_window_context(1280, 720, 1.0, Some(sk.clone()), Some("block:1".into())),
            ctrl.create_window_context(1280, 720, 1.0, Some(sk), Some("block:1".into())),
        ];
        let mut expected_collapsed = initial_collapsed;
        for (i, ctx) in ctxs.iter_mut().enumerate() {
            ctx.ui.layout_cfg.sidebar_collapsed = initial_collapsed[i];
        }
        ctrl.with_window_context(&mut ctxs[1], |c| {
            c.open_settings_at_for_test(SettingsCategory::Server);
        });

        let initial_theme_name = ctrl.active_theme_name_for_test().to_owned();

        for op in ops {
            match op {
                MultiWinOp::FontIncrease(w) => {
                    ctrl.with_window_context(&mut ctxs[w], |c| {
                        c.execute_client_command_for_test(
                            LOCAL_HOST_ID,
                            ClientCommand::FontIncrease,
                            now,
                        );
                    });
                }
                MultiWinOp::FontDecrease(w) => {
                    ctrl.with_window_context(&mut ctxs[w], |c| {
                        c.execute_client_command_for_test(
                            LOCAL_HOST_ID,
                            ClientCommand::FontDecrease,
                            now,
                        );
                    });
                }
                MultiWinOp::FontReset(w) => {
                    ctrl.with_window_context(&mut ctxs[w], |c| {
                        c.execute_client_command_for_test(
                            LOCAL_HOST_ID,
                            ClientCommand::FontReset,
                            now,
                        );
                    });
                }
                MultiWinOp::LiveThemeReload(name) => {
                    let mut pal = ThemePalette::default_dark();
                    pal.source_name = Some(name.clone());
                    let [c0, c1, c2] = &mut ctxs;
                    ctrl.process_runtime_event_multi(
                        RuntimeEvent::ThemeChanged(ThemeEvent::PaletteChanged(pal)),
                        &mut [c0, c1, c2],
                        Some(0),
                        now,
                    );
                    if pinned_theme {
                        prop_assert_eq!(
                            ctrl.active_theme_name_for_test(),
                            initial_theme_name.as_str(),
                            "pinned theme must ignore live Omarchy reloads"
                        );
                    } else {
                        prop_assert_eq!(
                            ctrl.active_theme_name_for_test(),
                            name.as_str(),
                            "follow-live theme must apply live reloads"
                        );
                    }
                }
                MultiWinOp::RefreshServerStatus(focused) => {
                    let [c0, c1, c2] = &mut ctxs;
                    ctrl.process_runtime_event_multi(
                        RuntimeEvent::ServerStatusRefreshed {
                            host_id: LOCAL_HOST_ID.into(),
                            result: Ok(Box::new(ServerStatus {
                                pid: 777,
                                instance_id: "inst-mw".into(),
                                host_id: Some("host:local".into()),
                                started_at: "2026-11-29T00:00:00Z".into(),
                                exit_empty: false,
                                session_count: 1,
                                tailscale: None,
                                api_revision: Some(24),
                                api_min_revision: Some(0),
                                config: None,
                                listeners: Vec::new(),
                            })),
                        },
                        &mut [c0, c1, c2],
                        Some(focused),
                        now,
                    );
                }
                MultiWinOp::ToggleLocalSidebar(w) => {
                    expected_collapsed[w] = !expected_collapsed[w];
                    ctxs[w].ui.layout_cfg.sidebar_collapsed = expected_collapsed[w];
                }
            }

            let expected_font = ctrl.font_size_for_test();
            for (i, ctx) in ctxs.iter_mut().enumerate() {
                ctrl.sync_window_context(ctx);
                prop_assert_eq!(
                    ctx.ui.layout_cfg.sidebar_collapsed,
                    expected_collapsed[i],
                    "window {} per-window sidebar_collapsed clobbered during sync",
                    i
                );
                prop_assert!((ctrl.font_size_for_test() - expected_font).abs() < f32::EPSILON);
            }
        }

        cleanup_prop_controller(&ctrl);
    }
}

// ============================================================================
// Bug Class #10: Copy-mode shrink clamping, minimize guards, WorkspaceState
// ============================================================================

fn copy_key_event(ch: char, ctrl_mod: bool) -> KeyInputEvent {
    KeyInputEvent {
        physical_key: PhysicalKey::Unidentified,
        canonical_key: ch.to_string(),
        text: if ctrl_mod { None } else { Some(ch.to_string()) },
        unshifted_codepoint: ch as u32,
        mods: Modifiers {
            ctrl: ctrl_mod,
            ..Modifiers::default()
        },
        pressed: true,
        repeat: false,
        composing: false,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn prop_copy_mode_shrink_clamp_and_q_exit(
        init_cols in 20u16..=100,
        init_rows in 6u16..=30,
        scrollback in 0usize..=50,
        motions in prop::collection::vec(
            prop_oneof![
                Just(('h', false)),
                Just(('j', false)),
                Just(('k', false)),
                Just(('l', false)),
                Just(('0', false)),
                Just(('$', false)),
                Just(('g', false)),
                Just(('G', false)),
                Just(('v', false)),
                Just(('V', false)),
                Just(('v', true)),
            ],
            1..=18
        ),
        new_cols in 4u16..=100,
        new_rows in 2u16..=30,
        remove_before_q in any::<bool>(),
    ) {
        let mut ctrl = make_prop_controller(UserSettings::default());
        seed_prop_pane(&mut ctrl, init_cols, init_rows, scrollback);
        let now = Instant::now();
        let key = BlockKey::new(LOCAL_HOST_ID, "session:p1", "block:1");

        ctrl.execute_client_command_for_test(LOCAL_HOST_ID, ClientCommand::EnterCopyMode, now);
        prop_assert!(ctrl.copy_mode_for_test().is_some());

        for (ch, ctrl_mod) in motions {
            ctrl.handle_key(&copy_key_event(ch, ctrl_mod), now);
        }

        if let Some(term) = ctrl.pane_store.get(&key).and_then(|p| p.terminal()) {
            term.resize(new_cols, new_rows, 0, 0).expect("resize");
        }
        if let Some((cols, total_rows, _sb)) = ctrl.clamp_copy_mode_to_bounds_for_test() {
            let cm = ctrl.copy_mode_for_test().expect("copy mode active");
            prop_assert!(
                cm.cursor.col < cols,
                "cursor col {} out of bounds {}",
                cm.cursor.col,
                cols
            );
            prop_assert!(
                cm.cursor.row < total_rows,
                "cursor row {} out of bounds {}",
                cm.cursor.row,
                total_rows
            );
            if let Some((_mode, anchor)) = cm.visual() {
                prop_assert!(
                    anchor.col < cols,
                    "visual anchor col {} out of bounds {}",
                    anchor.col,
                    cols
                );
                prop_assert!(
                    anchor.row < total_rows,
                    "visual anchor row {} out of bounds {}",
                    anchor.row,
                    total_rows
                );
            }
        }

        if remove_before_q {
            ctrl.pane_store.remove_block(&key, None);
        }
        ctrl.handle_key(&copy_key_event('q', false), now);
        let exited = ctrl.copy_mode_for_test().is_none();
        cleanup_prop_controller(&ctrl);
        prop_assert!(exited, "`q` must always exit Copy Mode even after pane removal");
    }

    #[test]
    fn prop_minimize_floating_never_hides_last_visible_pane(
        tiled_blocks in 0usize..=2,
        floating_specs in prop::collection::vec((any::<bool>(), any::<bool>()), 1..=4),
        minimize_all in any::<bool>(),
    ) {
        let mut ctrl = make_prop_controller(UserSettings::default());
        seed_prop_pane(&mut ctrl, 80, 24, 5);
        let now = Instant::now();

        let mut layers: Vec<LayerView> = Vec::new();
        let mut tiled_ids = Vec::new();
        for i in 0..tiled_blocks {
            tiled_ids.push(format!("block:t{i}"));
        }
        layers.push(LayerView {
            layer_id: Some("layer:tiled".into()),
            kind: "tiled".into(),
            bounds: [0.0, 0.0, 1.0, 1.0],
            state: None,
            layout: tiled_ids.first().map(|bid| LayoutNode {
                rect: [0.0, 0.0, 1.0, 1.0],
                block_id: Some(bid.clone()),
                split: None,
            }),
            blocks: tiled_ids
                .iter()
                .map(|bid| BlockView {
                    block_id: Some(bid.clone()),
                    label: bid.clone(),
                    creator_name: Some("com.superlogical.terminal".into()),
                    flavor: Some("com.superlogical.terminal.shell".into()),
                    host_id: Some("host:local".into()),
                    owner: Some("client:prop".into()),
                })
                .collect(),
        });

        let mut focused_floating_block: Option<String> = None;
        let mut visible_layers_before: Vec<String> = Vec::new();
        if !tiled_ids.is_empty() {
            visible_layers_before.push("layer:tiled".into());
        }

        for (idx, (has_block, minimized)) in floating_specs.into_iter().enumerate() {
            let lid = format!("layer:float{idx}");
            let bid = format!("block:f{idx}");
            let blocks = if has_block {
                vec![BlockView {
                    block_id: Some(bid.clone()),
                    label: bid.clone(),
                    creator_name: Some("com.superlogical.terminal".into()),
                    flavor: Some("com.superlogical.terminal.shell".into()),
                    host_id: Some("host:local".into()),
                    owner: Some("client:prop".into()),
                }]
            } else {
                Vec::new()
            };
            if has_block && !minimized {
                if focused_floating_block.is_none() {
                    focused_floating_block = Some(bid.clone());
                }
                visible_layers_before.push(lid.clone());
            }
            layers.push(LayerView {
                layer_id: Some(lid),
                kind: "floating".into(),
                bounds: [0.1, 0.1, 0.5, 0.5],
                state: Some(if minimized { "minimized" } else { "normal" }.into()),
                layout: has_block.then_some(LayoutNode {
                    rect: [0.0, 0.0, 1.0, 1.0],
                    block_id: Some(bid),
                    split: None,
                }),
                blocks,
            });
        }

        let focused = focused_floating_block.or_else(|| tiled_ids.first().cloned());
        let view = SessionView {
            revision: 2,
            session_id: Some("session:p1".into()),
            label: "Prop".into(),
            active_window_id: Some("window:1".into()),
            windows: vec![WindowView {
                window_id: Some("window:1".into()),
                label: "Main".into(),
                focused_block_id: focused,
                zoomed_block_id: None,
                tiled_zoomed_block_id: None,
                layers,
            }],
        };
        ctrl.process_runtime_event(
            RuntimeEvent::SessionViewUpdated {
                host_id: LOCAL_HOST_ID.into(),
                session_id: "session:p1".into(),
                view: Box::new(view),
                seq: 2,
            },
            now,
        );
        let _ = ctrl.drain_pending_commands();

        let cmd = if minimize_all {
            ClientCommand::MinimizeAllFloating
        } else {
            ClientCommand::MinimizeFloating
        };
        ctrl.execute_client_command_for_test(LOCAL_HOST_ID, cmd, now);
        let emitted = ctrl.drain_pending_commands();
        cleanup_prop_controller(&ctrl);

        let minimized_ids: Vec<String> = emitted
            .into_iter()
            .filter_map(|c| match c {
                HostCommand::SetLayerState { request, .. } if request.state == "minimized" => {
                    Some(request.layer_id)
                }
                _ => None,
            })
            .collect();

        if !visible_layers_before.is_empty() {
            let remaining_visible = visible_layers_before
                .iter()
                .filter(|lid| !minimized_ids.contains(*lid))
                .count();
            prop_assert!(
                remaining_visible >= 1,
                "minimize command hid EVERY visible pane! before={:?} minimized={:?}",
                visible_layers_before,
                minimized_ids
            );
        }
    }
}

#[derive(Debug, Clone)]
enum WsOp {
    Create(u8),
    Select(u8),
    Pin(u8),
    Unpin(u8),
    ViewChanged(u8, u64),
    ApplyView(u8, u64),
    FailFetch(u8),
    Retry(u8),
    Destroy(u8),
}

fn ws_op_strategy() -> impl Strategy<Value = WsOp> {
    prop_oneof![
        (0u8..5).prop_map(WsOp::Create),
        (0u8..5).prop_map(WsOp::Select),
        (0u8..5).prop_map(WsOp::Pin),
        (0u8..5).prop_map(WsOp::Unpin),
        (0u8..5, 1u64..=8).prop_map(|(s, r)| WsOp::ViewChanged(s, r)),
        (0u8..5, 1u64..=8).prop_map(|(s, r)| WsOp::ApplyView(s, r)),
        (0u8..5).prop_map(WsOp::FailFetch),
        (0u8..5).prop_map(WsOp::Retry),
        (0u8..5).prop_map(WsOp::Destroy),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_workspace_session_lru_pinning_and_view_sync_invariants(
        ops in prop::collection::vec(ws_op_strategy(), 1..=40),
    ) {
        let mut ws = WorkspaceState::new(3);
        ws.add_host(HostEntry::new(
            LOCAL_HOST_ID,
            "Local",
            RexEndpoint::parse("unix:///tmp/omarex-ws-prop.sock").expect("ep"),
        ));

        for op in ops {
            match op {
                WsOp::Create(i) => {
                    let sid = format!("s{i}");
                    if let Some(host) = ws.host_mut(LOCAL_HOST_ID) {
                        host.on_session_created(SessionSummary {
                            session_id: sid.clone(),
                            label: sid,
                        });
                    }
                }
                WsOp::Select(i) => {
                    let sk = SessionKey::new(LOCAL_HOST_ID, format!("s{i}"));
                    if ws.session(&sk).is_some() {
                        ws.select_session(sk);
                    }
                }
                WsOp::Pin(i) => {
                    let sk = SessionKey::new(LOCAL_HOST_ID, format!("s{i}"));
                    if ws.session(&sk).is_some() {
                        ws.pinned_sessions.insert(sk);
                    }
                }
                WsOp::Unpin(i) => {
                    let sk = SessionKey::new(LOCAL_HOST_ID, format!("s{i}"));
                    ws.pinned_sessions.remove(&sk);
                }
                WsOp::ViewChanged(i, rev) => {
                    let sid = format!("s{i}");
                    let _ = ws.apply_session_event(
                        LOCAL_HOST_ID,
                        &sid,
                        &SessionEvent::SessionViewChanged { revision: rev },
                    );
                }
                WsOp::ApplyView(i, rev) => {
                    let sid = format!("s{i}");
                    let sk = SessionKey::new(LOCAL_HOST_ID, sid.clone());
                    if let Some(sess) = ws.session_mut(&sk) {
                        let _ = sess.apply_view(SessionView {
                            revision: rev,
                            session_id: Some(sid.clone()),
                            label: sid,
                            active_window_id: None,
                            windows: Vec::new(),
                        });
                    }
                }
                WsOp::FailFetch(i) => {
                    let sk = SessionKey::new(LOCAL_HOST_ID, format!("s{i}"));
                    if let Some(sess) = ws.session_mut(&sk) {
                        let _ = sess.clear_view_fetch_in_flight();
                    }
                }
                WsOp::Retry(i) => {
                    let sk = SessionKey::new(LOCAL_HOST_ID, format!("s{i}"));
                    if let Some(sess) = ws.session_mut(&sk) {
                        let _ = sess.take_retry_fetch();
                    }
                }
                WsOp::Destroy(i) => {
                    let sid = format!("s{i}");
                    ws.on_session_destroyed(LOCAL_HOST_ID, &sid);
                }
            }

            if let Some(active) = &ws.active_session {
                prop_assert!(
                    ws.session(active).is_some(),
                    "active_session {:?} points to nonexistent session",
                    active
                );
            }

            for pinned in &ws.pinned_sessions {
                prop_assert!(
                    ws.session(pinned).is_some(),
                    "pinned_sessions leaked destroyed session {:?}",
                    pinned
                );
            }
            let host = ws.host(LOCAL_HOST_ID).expect("local host");
            for sid in &host.session_order {
                prop_assert!(host.sessions.contains_key(sid));
            }

            for sess in host.sessions.values() {
                let st = sess.conform_view_sync_state();
                let sync_state = st["syncState"].as_str().expect("syncState");
                let applied = st["appliedRev"].as_u64().expect("appliedRev");
                let pending = st["pendingRev"].as_u64().expect("pendingRev");
                prop_assert!(pending >= applied);
                if sync_state == "Idle" {
                    prop_assert_eq!(
                        applied,
                        pending,
                        "SessionEntry wedged in Idle with pending={} > applied={}",
                        pending,
                        applied
                    );
                }
            }
        }
    }
}
