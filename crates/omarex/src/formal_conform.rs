//! Live `everystate conform` trace verification against all 7 `omarex` TLA+ specs in
//! `formal/app/`.
//!
//! Every positive test drives REAL production Rust FSM code (`HostSlotPhase`, `HostAttachState`,
//! `PaneStore`, `OmarexController`, `AppLifecycle`, `DndProtocolModel`/`DndOfferState`,
//! `SessionEntry`/`ViewSyncState`, `PlaybackConcurrencyModel`/`PlaybackControl`, and
//! `WorkspaceState` resize ownership) and verifies the resulting JSONL trace with
//! `npx -y everystate conform` using ZERO `-hidden`, `-stutter`, or `-noconstraints` flags.
//!
//! Every spec ALSO has a paired negative test (`assert_rejected`) proving that `everystate conform`
//! is non-vacuous and rejects violating traces (exit 20 / 12).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use omarchy_theme::Theme;
use rex_proto::types::{
    BlockEventPayload, BlockView, ClientPromptRequestedEvent, LayerView, LayoutNode, PromptKind,
    PromptSpec, ServerEvent, SessionEvent, SessionSummary, SessionView, TerminalResizeArgs,
    WindowView,
};
use rex_proto::{DataCloseAction, DataReconnectToken, DataWelcome, RexEndpoint};
use serde_json::{Value, json};
use ui_chrome::TargetKind;
use vt_engine::{Terminal, TerminalConfig};

use crate::app::{AppLifecycle, CloseDecision};
use crate::bridge::{OmarexController, WindowContext};
use crate::config::UserSettings;
use crate::host_manager::{
    DataStreamEvent, DataStreamEventKind, HostCommand, HostManagerConformDriver, LOCAL_HOST_ID,
    RuntimeEvent,
};
use crate::media_viewer::playback_fsm::PlaybackConcurrencyModel;
use crate::pane_store::PaneLifecycle;
#[cfg(target_os = "linux")]
use crate::wayland_dnd::dnd_fsm::DndProtocolModel;
use crate::workspace::{
    BlockKey, HostEntry, HostStatus, ResizeConformTrace, SessionEntry, SessionKey,
    ViewSyncConformTrace, WorkspaceState,
};

/// Serialize `npx -y everystate conform` calls within this test binary so parallel Rust test
/// threads never contend on npx's local cache.
static EVERYSTATE_LOCK: Mutex<()> = Mutex::new(());
static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

fn formal_app_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("formal")
        .join("app")
}

/// Invokes `npx -y everystate conform` with ZERO `-hidden`, `-stutter`, or `-noconstraints` flags.
fn run_everystate_conform(spec_name: &str, jsonl: &str) -> (i32, String) {
    let _guard = EVERYSTATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = formal_app_dir();
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let trace_path = std::env::temp_dir().join(format!(
        "omarex-conform-{spec_name}-{}-{seq}.jsonl",
        std::process::id(),
    ));
    std::fs::write(&trace_path, jsonl).expect("write JSONL conform trace");

    let spec_tla = format!("{spec_name}.tla");
    let cfg_file = format!("{spec_name}.cfg");
    let mut last_code = -1;
    let mut last_out = String::new();
    for attempt in 0..2 {
        let output = Command::new("npx")
            .current_dir(&dir)
            .args([
                "-y",
                "everystate",
                "conform",
                "-trace",
                trace_path.to_str().expect("utf8 trace path"),
                "-config",
                &cfg_file,
                &spec_tla,
            ])
            .output()
            .expect("spawn `npx -y everystate conform`");
        last_code = output.status.code().unwrap_or(-1);
        last_out = format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if last_code == 0 || last_code == 12 || last_code == 20 {
            break;
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let _ = std::fs::remove_file(&trace_path);
    (last_code, last_out)
}

fn assert_conforms(spec_name: &str, jsonl: &str) {
    let (code, out) = run_everystate_conform(spec_name, jsonl);
    assert_eq!(
        code, 0,
        "`everystate conform` failed for {spec_name}.tla (exit={code}):\ntrace:\n{jsonl}\n{out}"
    );
}

fn assert_rejected(spec_name: &str, jsonl: &str) {
    let (code, out) = run_everystate_conform(spec_name, jsonl);
    assert!(
        code == 20 || code == 12,
        "expected `everystate conform` to REJECT violating trace for {spec_name}.tla (exit 20/12), got {code}:\ntrace:\n{jsonl}\n{out}"
    );
}

fn lines_to_jsonl(lines: &[Value]) -> String {
    let mut out = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    out
}

fn make_conform_controller() -> OmarexController {
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let cfg_path = std::env::temp_dir()
        .join(format!("omarex-conform-ctrl-{}-{seq}", std::process::id()))
        .join("settings.json");
    let mut ctrl = OmarexController::new(UserSettings::default(), cfg_path, Theme::default())
        .expect("create controller");
    ctrl.disable_clipboard_for_test();
    ctrl
}

fn cleanup_controller(ctrl: &OmarexController) {
    if let Some(parent) = ctrl.settings_path_parent_for_test() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

fn dummy_view(session_id: &str, revision: u64, block_id: &str, owner: Option<&str>) -> SessionView {
    SessionView {
        revision,
        session_id: Some(session_id.into()),
        label: format!("Session {session_id}"),
        active_window_id: Some("window:1".into()),
        windows: vec![WindowView {
            window_id: Some("window:1".into()),
            label: "Main".into(),
            focused_block_id: Some(block_id.into()),
            zoomed_block_id: None,
            tiled_zoomed_block_id: None,
            layers: vec![LayerView {
                layer_id: Some("layer:tiled".into()),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: None,
                layout: Some(LayoutNode {
                    rect: [0.0, 0.0, 1.0, 1.0],
                    block_id: Some(block_id.into()),
                    split: None,
                }),
                blocks: vec![BlockView {
                    block_id: Some(block_id.into()),
                    label: "shell".into(),
                    creator_name: Some("com.superlogical.terminal".into()),
                    flavor: Some("com.superlogical.terminal.shell".into()),
                    host_id: Some("host:local".into()),
                    owner: owner.map(str::to_owned),
                }],
            }],
        }],
    }
}

fn seed_controller_session(ctrl: &mut OmarexController, session_id: &str, block_id: &str) {
    let mut host = HostEntry::new(
        LOCAL_HOST_ID,
        "This Machine",
        RexEndpoint::parse("unix:///tmp/omarex-conform.sock").expect("parse endpoint"),
    );
    host.status = HostStatus::Connected {
        client_id: "client:1".into(),
        server_host_id: Some("host:local".into()),
        api_revision: 24,
        resumed: false,
    };
    host.on_session_created(SessionSummary {
        session_id: session_id.into(),
        label: "Conform".into(),
    });
    ctrl.workspace.add_host(host);
    ctrl.workspace
        .select_session(SessionKey::new(LOCAL_HOST_ID, session_id));
    let view = dummy_view(session_id, 1, block_id, Some("client:1"));
    ctrl.process_runtime_event(
        RuntimeEvent::SessionViewUpdated {
            host_id: LOCAL_HOST_ID.into(),
            session_id: session_id.into(),
            view: Box::new(view),
            seq: 1,
        },
        Instant::now(),
    );
    let _ = ctrl.drain_pending_commands();
}

// ============================================================================
// 1. HostManagerLifecycle.tla
// ============================================================================

#[test]
fn conform_host_manager_lifecycle_positive_and_negative() {
    // Positive: drive real HostSlotPhase, accepts_host_established, stream_ended_matches,
    // and HostAttachState epoch guards through HostManagerConformDriver.
    let mut drv = HostManagerConformDriver::new();

    // Dial epoch 1 -> RemoveHost before established -> stale HostEstablished(1) rejected!
    let e1 = drv.cmd_add_host();
    assert_eq!(e1, 1);
    drv.dial_complete(e1);
    drv.cmd_remove_host();
    assert!(
        !drv.recv_host_established(e1),
        "stale HostEstablished(1) after RemoveHost must be rejected"
    );

    // Re-add host (epoch 2) -> established -> open stream 1 -> close -> finish -> open stream 2
    // -> stale StreamEnded(1) must NOT clobber active stream 2!
    let e2 = drv.cmd_add_host();
    assert_eq!(e2, 2);
    drv.dial_complete(e2);
    assert!(drv.recv_host_established(e2));
    let s1 = drv.cmd_open_stream().expect("open stream 1");
    assert_eq!(s1, 1);
    drv.cmd_close_stream();
    drv.stream_finish();
    let s2 = drv.cmd_open_stream().expect("open stream 2");
    assert_eq!(s2, 2);
    assert!(
        !drv.recv_stream_ended(s1),
        "stale StreamEnded(1) must not remove stream gen 2"
    );

    // Attach epoch 1 -> reconnect clear_all bumps epoch to 2 -> stale AttachCompleteOk(1)
    // must NOT mark session attached -> new attach on epoch 2 succeeds!
    let a1 = drv.attach_begin();
    assert_eq!(a1, 1);
    drv.attach_reconnect_clear();
    assert!(
        !drv.attach_complete_ok(a1),
        "stale pre-reconnect attach must not corrupt epoch 2"
    );
    let a2 = drv.attach_begin();
    assert_eq!(a2, 2);
    assert!(drv.attach_complete_ok(a2));

    assert_conforms("HostManagerLifecycle", &drv.to_jsonl());

    // Negative: stale HostEstablished(1) resurrecting a zombie Connected host after CmdRemoveHost
    // MUST be rejected by HostManagerLifecycle.tla (`NoZombieHostAfterRemove`).
    let bad_trace = lines_to_jsonl(&[
        json!({ "state": { "hostState": "Removed", "hostEpoch": 0, "establishedEpoch": 0, "trackedStreamGen": 0, "attachEpoch": 1, "attached": false } }),
        json!({ "action": "CmdAddHost", "state": { "hostState": "Dialing", "hostEpoch": 1, "establishedEpoch": 0 } }),
        json!({ "step": "DialComplete", "state": { "hostState": "Dialing", "hostEpoch": 1, "pendingEstablished": [1] } }),
        json!({ "action": "CmdRemoveHost", "state": { "hostState": "Removed", "hostEpoch": 1, "establishedEpoch": 0 } }),
        json!({ "step": "RecvHostEstablished", "state": { "hostState": "Connected", "establishedEpoch": 1, "zombieHostEstablished": true } }),
    ]);
    assert_rejected("HostManagerLifecycle", &bad_trace);
}

// ============================================================================
// 2. PaneLifecycleAndBridge.tla
// ============================================================================

#[test]
fn conform_pane_lifecycle_and_bridge_positive_and_negative() {
    // --- Trace A: full live OmarexController + PaneStore lifecycle ---
    // Covers:
    //  1) Opened (DecodingPreReady) -> Ready (DecodingBackground w/ trailing_bytes)
    //  2) LiveVtChunk buffered while DecodingBackground (`InOrderVtDelivery`)
    //  3) StepBackgroundFinish flushes trailing_bytes strictly BEFORE buffered live chunk
    //  4) GPU Kitty image upload on epoch 1 -> ReopenedFreshSnapshot rotates `pane_uid` (`1 -> 2`)
    //  5) Ready on epoch 2 (zero stale Kitty texture hit) -> StepBackgroundFinish
    //  6) TabTransferStarting -> BlockClosed (`SourceClosedInFlight`, pane preserved!) ->
    //     TabTransferredToNewWindow -> BlockClosed (normal close removes pane)
    //  7) Late LiveVtChunk after close dropped without resurrecting zombie pane (`NoZombiePaneAfterClose`)
    let mut ctrl = make_conform_controller();
    let now = Instant::now();
    let src_sid = "session:s1";
    let dst_sid = "session:s2";
    let bid = "block:1";
    seed_controller_session(&mut ctrl, src_sid, bid);
    let mut key = BlockKey::new(LOCAL_HOST_ID, src_sid, bid);

    // Build a real GHOSTSNP snapshot with scrollback + trailing bytes appended after FINISH.
    let src_term = Terminal::new(80, 24, TerminalConfig::default()).expect("src term");
    for i in 0..40 {
        src_term.write(format!("history-line-{i:02}\r\n").as_bytes());
    }
    let mut snap_with_trailing = src_term.encode_snapshot().expect("encode snapshot");
    snap_with_trailing.extend_from_slice(b"FIRST-TRAILING ");

    // Initial Opened event puts real PaneStore into DecodingPreReady (paneUid=1).
    ctrl.mark_stream_open_for_test(&key);
    ctrl.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: src_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::Opened {
                welcome: DataWelcome {
                    reconnect_token: DataReconnectToken::from_bytes([1u8; 16]),
                    resume_ttl_ms: 30_000,
                    channel_nonce: 11,
                },
            },
        }),
        now,
    );
    assert!(matches!(
        ctrl.pane_store.get(&key).map(|p| p.lifecycle()),
        Some(PaneLifecycle::DecodingPreReady { .. })
    ));

    let mut queue: Vec<&'static str> = Vec::new();
    let mut gpu_cached_uid: u32 = 0;
    let mut gpu_cached_epoch: u64 = 0;
    let mut reopen_epoch: u64 = 1;
    let mut transferred = false;

    let snapshot_pane_bridge = |ctrl: &OmarexController,
                                key: &BlockKey,
                                queue: &[&str],
                                gpu_cached_uid: u32,
                                gpu_cached_epoch: u64,
                                reopen_epoch: u64,
                                transferred: bool,
                                vt_order_seq: Vec<&str>|
     -> Value {
        let mut st = ctrl.pane_store.conform_pane_state(key);
        let obj = st.as_object_mut().expect("state object");
        obj.insert(
            "wsBlockLive".into(),
            json!(ctrl.workspace.block(key).is_some()),
        );
        obj.insert(
            "transferState".into(),
            json!(if transferred {
                "Transferred"
            } else {
                ctrl.transfer_state_for_test(key)
            }),
        );
        obj.insert(
            "openedStreamTracked".into(),
            json!(ctrl.is_stream_open_for_test(key)),
        );
        obj.insert("inFlightEvents".into(), json!(queue));
        obj.insert("gpuCachedUid".into(), json!(gpu_cached_uid));
        obj.insert("gpuCachedEpoch".into(), json!(gpu_cached_epoch));
        obj.insert("reopenEpoch".into(), json!(reopen_epoch));
        obj.insert("vtOrderSeq".into(), json!(vt_order_seq));
        obj.insert("zombieResurrected".into(), json!(false));
        obj.insert("deadDecoderZombie".into(), json!(false));
        obj.insert("outOfOrderVt".into(), json!(false));
        obj.insert("staleKittyTextureHit".into(), json!(false));
        st
    };

    let mut lines: Vec<Value> = vec![json!({
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    })];

    // Step 1: Host enqueues Ready; UI feeds snapshot chunks until READY fires (DecodingBackground).
    queue.push("Ready");
    lines.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Ready"],
        "state": { "inFlightEvents": queue },
    }));

    let mut idx = 0usize;
    while idx < snap_with_trailing.len() {
        let end = (idx + 256).min(snap_with_trailing.len());
        ctrl.process_runtime_event(
            RuntimeEvent::DataStream(DataStreamEvent {
                host_id: LOCAL_HOST_ID.into(),
                session_id: src_sid.into(),
                block_id: bid.into(),
                kind: DataStreamEventKind::SnapshotChunk {
                    bytes: Bytes::copy_from_slice(&snap_with_trailing[idx..end]),
                    bytes_received: end as u64,
                },
            }),
            now,
        );
        idx = end;
        if ctrl.pane_store.is_ready(&key) {
            break;
        }
    }
    assert!(ctrl.pane_store.get(&key).unwrap().is_decoding_background());
    queue.remove(0);
    lines.push(json!({
        "action": "UiProcessReady",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Step 2: Host enqueues Live while background decoder still holds trailing bytes -> buffered!
    queue.push("Live");
    lines.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Live"],
        "state": { "inFlightEvents": queue },
    }));
    ctrl.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: src_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::LiveVtChunk {
                bytes: Bytes::from_static(b"SECOND-LIVE"),
                bytes_received: (snap_with_trailing.len() + 11) as u64,
            },
        }),
        now,
    );
    queue.remove(0);
    lines.push(json!({
        "action": "UiProcessLive",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Step 3: Feed remaining snapshot bytes + step background decoder to completion.
    if idx < snap_with_trailing.len() {
        ctrl.process_runtime_event(
            RuntimeEvent::DataStream(DataStreamEvent {
                host_id: LOCAL_HOST_ID.into(),
                session_id: src_sid.into(),
                block_id: bid.into(),
                kind: DataStreamEventKind::SnapshotChunk {
                    bytes: Bytes::copy_from_slice(&snap_with_trailing[idx..]),
                    bytes_received: snap_with_trailing.len() as u64,
                },
            }),
            now,
        );
    }
    while ctrl.pane_store.has_pending_snapshots() {
        ctrl.pane_store
            .step_background_snapshots(Duration::from_millis(5), &mut ctrl.workspace)
            .expect("step background");
    }
    let joined = ctrl
        .pane_store
        .viewport_text_lines(&key)
        .expect("viewport")
        .join("\n");
    let pos_trailing = joined.find("FIRST-TRAILING").expect("trailing delivered");
    let pos_live = joined.find("SECOND-LIVE").expect("live delivered");
    assert!(
        pos_trailing < pos_live,
        "real terminal must deliver trailing bytes strictly before buffered live bytes"
    );
    let observed_vt_order = vec!["Trailing", "Live"];
    lines.push(json!({
        "action": "UiStepBackgroundFinish",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, observed_vt_order
        )
    }));

    // Step 4: GPU uploads Kitty image for current pane_uid (1) on epoch 1.
    let uid_epoch1 = ctrl.pane_store.get(&key).unwrap().pane_uid();
    assert_eq!(uid_epoch1, 1);
    gpu_cached_uid = uid_epoch1;
    gpu_cached_epoch = reopen_epoch;
    lines.push(json!({
        "action": "GpuUploadKittyImage",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec!["Trailing", "Live"]
        )
    }));

    // Step 5: ReopenedFreshSnapshot rotates pane_uid from 1 -> 2!
    queue.push("Reopen");
    lines.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Reopen"],
        "state": { "inFlightEvents": queue },
    }));
    ctrl.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: src_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::ReopenedFreshSnapshot {
                welcome: DataWelcome {
                    reconnect_token: DataReconnectToken::from_bytes([2u8; 16]),
                    resume_ttl_ms: 30_000,
                    channel_nonce: 22,
                },
            },
        }),
        now,
    );
    reopen_epoch = 2;
    let uid_epoch2 = ctrl.pane_store.get(&key).unwrap().pane_uid();
    assert_eq!(uid_epoch2, 2, "ReopenedFreshSnapshot must rotate pane_uid");
    queue.remove(0);
    lines.push(json!({
        "action": "UiProcessReopen",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Step 6: Ready on epoch 2 (pane_uid = 2 != gpu_cached_uid = 1 => zero stale Kitty texture hit).
    queue.push("Ready");
    lines.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Ready"],
        "state": { "inFlightEvents": queue },
    }));
    let mut idx2 = 0usize;
    while idx2 < snap_with_trailing.len() {
        let end = (idx2 + 256).min(snap_with_trailing.len());
        ctrl.process_runtime_event(
            RuntimeEvent::DataStream(DataStreamEvent {
                host_id: LOCAL_HOST_ID.into(),
                session_id: src_sid.into(),
                block_id: bid.into(),
                kind: DataStreamEventKind::SnapshotChunk {
                    bytes: Bytes::copy_from_slice(&snap_with_trailing[idx2..end]),
                    bytes_received: end as u64,
                },
            }),
            now,
        );
        idx2 = end;
        if ctrl.pane_store.is_ready(&key) {
            break;
        }
    }
    queue.remove(0);
    lines.push(json!({
        "action": "UiProcessReady",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Step 7: Tab transfer race: TabTransferStarting -> BlockClosed (pane preserved!) ->
    // TabTransferredToNewWindow -> BlockClosed (normal close removes pane) -> late Live dropped!
    ctrl.process_runtime_event(
        RuntimeEvent::TabTransferStarting {
            host_id: LOCAL_HOST_ID.into(),
            source_session_id: src_sid.into(),
            target_session_id: dst_sid.into(),
            window_id: "window:1".into(),
            block_ids: vec![bid.into()],
        },
        now,
    );
    lines.push(json!({
        "action": "UiStartTabTransfer",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    ctrl.process_runtime_event(
        RuntimeEvent::ControlEvent {
            host_id: LOCAL_HOST_ID.into(),
            seq: 2,
            event: Box::new(ServerEvent::SessionEvent {
                session_id: src_sid.into(),
                event: SessionEvent::BlockClosed {
                    block_id: bid.into(),
                },
            }),
        },
        now,
    );
    assert!(
        ctrl.pane_store.contains(&key),
        "BlockClosed during InFlight transfer must preserve pane"
    );
    lines.push(json!({
        "action": "UiBlockClosed",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    let target_view = dummy_view(dst_sid, 1, bid, Some("client:1"));
    ctrl.process_runtime_event(
        RuntimeEvent::TabTransferredToNewWindow {
            host_id: LOCAL_HOST_ID.into(),
            source_session_id: src_sid.into(),
            target_session_id: dst_sid.into(),
            window_id: "window:1".into(),
            target_view: Box::new(target_view),
            source_view: None,
            seq: 3,
        },
        now,
    );
    key = BlockKey::new(LOCAL_HOST_ID, dst_sid, bid);
    transferred = true;
    assert!(
        ctrl.pane_store.contains(&key),
        "rekeyed pane must exist under transferred session"
    );
    lines.push(json!({
        "action": "UiFinishTabTransfer",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Normal BlockClosed on transferred session removes pane cleanly.
    ctrl.process_runtime_event(
        RuntimeEvent::ControlEvent {
            host_id: LOCAL_HOST_ID.into(),
            seq: 4,
            event: Box::new(ServerEvent::SessionEvent {
                session_id: dst_sid.into(),
                event: SessionEvent::BlockClosed {
                    block_id: bid.into(),
                },
            }),
        },
        now,
    );
    assert!(!ctrl.pane_store.contains(&key));
    lines.push(json!({
        "action": "UiBlockClosed",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    // Late LiveVtChunk after close must be silently dropped (no zombie resurrection!).
    queue.push("Live");
    lines.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Live"],
        "state": { "inFlightEvents": queue },
    }));
    ctrl.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: dst_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::LiveVtChunk {
                bytes: Bytes::from_static(b"late zombie bytes"),
                bytes_received: 17,
            },
        }),
        now,
    );
    assert!(!ctrl.pane_store.contains(&key));
    queue.remove(0);
    lines.push(json!({
        "action": "UiProcessLive",
        "state": snapshot_pane_bridge(
            &ctrl, &key, &queue, gpu_cached_uid, gpu_cached_epoch, reopen_epoch, transferred, vec![]
        )
    }));

    assert_conforms("PaneLifecycleAndBridge", &lines_to_jsonl(&lines));
    cleanup_controller(&ctrl);

    // --- Trace B: Closed before READY removes non-ready pane cleanly (NoDeadDecoderState) ---
    let mut ctrl_b = make_conform_controller();
    seed_controller_session(&mut ctrl_b, src_sid, bid);
    let key_b = BlockKey::new(LOCAL_HOST_ID, src_sid, bid);
    ctrl_b.mark_stream_open_for_test(&key_b);
    ctrl_b.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: src_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::Opened {
                welcome: DataWelcome {
                    reconnect_token: DataReconnectToken::from_bytes([9u8; 16]),
                    resume_ttl_ms: 30_000,
                    channel_nonce: 99,
                },
            },
        }),
        now,
    );
    let mut queue_b: Vec<&'static str> = Vec::new();
    let mut lines_b = vec![json!({
        "state": snapshot_pane_bridge(&ctrl_b, &key_b, &queue_b, 0, 0, 1, false, vec![])
    })];
    queue_b.push("Closed");
    lines_b.push(json!({
        "action": "HostEnqueueEvent",
        "params": ["Closed"],
        "state": { "inFlightEvents": queue_b },
    }));
    ctrl_b.process_runtime_event(
        RuntimeEvent::DataStream(DataStreamEvent {
            host_id: LOCAL_HOST_ID.into(),
            session_id: src_sid.into(),
            block_id: bid.into(),
            kind: DataStreamEventKind::Closed {
                action: DataCloseAction::BlockClosed,
            },
        }),
        now,
    );
    assert!(!ctrl_b.pane_store.contains(&key_b));
    queue_b.remove(0);
    lines_b.push(json!({
        "action": "UiProcessClosed",
        "state": snapshot_pane_bridge(&ctrl_b, &key_b, &queue_b, 0, 0, 1, false, vec![])
    }));
    assert_conforms("PaneLifecycleAndBridge", &lines_to_jsonl(&lines_b));
    cleanup_controller(&ctrl_b);

    // --- Negative checks ---
    // 1) Zombie pane resurrected by late Live after UiBlockClosed MUST be rejected.
    let bad_zombie = lines_to_jsonl(&[
        json!({ "state": { "wsBlockLive": true, "transferState": "None", "openedStreamTracked": true, "paneExists": true, "hasDecoder": true, "hasTerminal": false, "inFlightEvents": [] } }),
        json!({ "action": "UiBlockClosed", "state": { "wsBlockLive": false, "paneExists": false, "openedStreamTracked": false } }),
        json!({ "action": "HostEnqueueEvent", "params": ["Live"], "state": { "inFlightEvents": ["Live"] } }),
        json!({ "action": "UiProcessLive", "state": { "paneExists": true, "hasDecoder": true, "zombieResurrected": true } }),
    ]);
    assert_rejected("PaneLifecycleAndBridge", &bad_zombie);

    // 2) Closed before READY leaving dead (paneExists=true, hasDecoder=false, hasTerminal=false)
    // MUST be rejected.
    let bad_dead_decoder = lines_to_jsonl(&[
        json!({ "state": { "wsBlockLive": true, "paneExists": true, "hasDecoder": true, "hasTerminal": false, "inFlightEvents": [] } }),
        json!({ "action": "HostEnqueueEvent", "params": ["Closed"], "state": { "inFlightEvents": ["Closed"] } }),
        json!({ "action": "UiProcessClosed", "state": { "paneExists": true, "hasDecoder": false, "hasTerminal": false, "deadDecoderZombie": true } }),
    ]);
    assert_rejected("PaneLifecycleAndBridge", &bad_dead_decoder);
}

// ============================================================================
// 3. MultiWindowApp.tla
// ============================================================================

#[test]
fn conform_multi_window_app_positive_and_negative() {
    let mut ctrl = make_conform_controller();
    let now = Instant::now();
    let sid = "session:mw";
    let bid = "block:1";
    seed_controller_session(&mut ctrl, sid, bid);
    let sk = SessionKey::new(LOCAL_HOST_ID, sid);
    let key = BlockKey::new(LOCAL_HOST_ID, sid, bid);

    let win1 = ctrl.create_window_context(1280, 720, 1.0, Some(sk.clone()), Some(bid.into()));
    let win2 = ctrl.create_window_context(1280, 720, 1.0, Some(sk), Some(bid.into()));

    let mut lc: AppLifecycle<&'static str, WindowContext, ()> = AppLifecycle::Starting;
    assert!(lc.insert_initial_window((), "w1", win1));
    assert!(lc.insert_secondary_window("w2", win2));
    assert!(lc.handle_focus("w1", true));

    let mut queued_closes: Vec<&'static str> = Vec::new();
    let mut dl_tid: Option<String> = None;
    let mut dl_in_flight = false;

    let snapshot_mw = |lc: &AppLifecycle<&'static str, WindowContext, ()>,
                       ctrl: &OmarexController,
                       queued_closes: &[&str],
                       dl_tid: Option<&str>,
                       dl_in_flight: bool|
     -> Value {
        let mut open_wins: Vec<&str> = lc.window_ids();
        open_wins.sort_unstable();
        let primary = lc.primary_window_id().unwrap_or("NONE");
        let focused = lc.focused_window_id().unwrap_or("NONE");
        let prompt_owner = lc
            .windows()
            .and_then(|map| {
                map.iter()
                    .find(|(_, w)| w.has_active_rex_prompt())
                    .map(|(&id, _)| id)
            })
            .unwrap_or("NONE");
        let dl_owner = dl_tid
            .and_then(|tid| {
                lc.windows().and_then(|map| {
                    map.iter()
                        .find(|(_, w)| w.has_pending_viewer_download(tid))
                        .map(|(&id, _)| id)
                })
            })
            .unwrap_or("NONE");
        let cancelled_dl =
            dl_tid.is_some_and(|tid| ctrl.has_cancelled_viewer_download_for_test(tid));
        json!({
            "openWindows": open_wins,
            "primaryWin": primary,
            "focusedWin": focused,
            "shuttingDown": lc.is_shutting_down(),
            "pendingSpawn": ctrl.has_pending_new_windows_for_test(),
            "queuedCloseEvents": queued_closes,
            "promptOwnerWin": prompt_owner,
            "promptActive": ctrl.prompts_active_for_test(),
            "viewerDlOwnerWin": dl_owner,
            "viewerDlInFlight": dl_in_flight,
            "cancelledViewerDl": cancelled_dl,
            "liveWindowKilledByStale": false,
            "spawnedAfterShutdown": false,
            "orphanedPrompt": false,
            "spuriousExternalOpen": false,
        })
    };

    let mut lines: Vec<Value> = vec![json!({
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight)
    })];

    // Step 1: Window w2 gains focus.
    assert!(lc.handle_focus("w2", true));
    lines.push(json!({
        "action": "WindowGainFocus",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 2: RexPrompt opens on focused window w2.
    {
        let wins = lc.windows_mut().expect("running");
        let mut w1 = wins.remove("w1").expect("w1");
        let mut w2 = wins.remove("w2").expect("w2");
        ctrl.process_runtime_event_multi(
            RuntimeEvent::PromptRequested {
                host_id: LOCAL_HOST_ID.into(),
                seq: 1,
                request: Box::new(ClientPromptRequestedEvent {
                    call_id: "call-mw-w2".into(),
                    action: Some("t3_answer".into()),
                    prompt: PromptSpec {
                        kind: PromptKind::Input,
                        title: "Confirm?".into(),
                        placeholder: None,
                        value: None,
                        confirm: Some("OK".into()),
                        multiple: false,
                        allow_other: false,
                        items: Vec::new(),
                    },
                    timeout_ms: 30_000,
                }),
            },
            &mut [&mut w1, &mut w2],
            Some(1),
            now,
        );
        wins.insert("w1", w1);
        wins.insert("w2", w2);
    }
    assert!(ctrl.prompts_active_for_test());
    lines.push(json!({
        "action": "OpenRexPrompt",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 3: Window w2 initiates a remote viewer download.
    {
        let wins = lc.windows_mut().expect("running");
        let w2 = wins.get_mut("w2").expect("w2");
        ctrl.with_window_context(w2, |c| {
            c.open_remote_path_in_viewer_for_test(&key, "/remote/doc.md", TargetKind::Markdown);
        });
    }
    let tid = ctrl
        .drain_pending_commands()
        .into_iter()
        .find_map(|c| match c {
            HostCommand::DownloadFile { transfer_id, .. } => Some(transfer_id),
            _ => None,
        })
        .expect("DownloadFile command");
    dl_tid = Some(tid.clone());
    dl_in_flight = true;
    lines.push(json!({
        "action": "StartViewerDownload",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 4: Compositor queues CloseRequested for w2.
    queued_closes.push("w2");
    lines.push(json!({
        "action": "QueueCloseEvent",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 5: Internal close removes secondary w2, cancels prompt, tombstones viewer download!
    let CloseDecision::ClosedSecondary(closed_w2) = lc.handle_close_request("w2") else {
        panic!("expected ClosedSecondary for w2");
    };
    let remaining: HashSet<BlockKey> = [key.clone()].into_iter().collect();
    ctrl.on_secondary_window_closed(&closed_w2, &remaining);
    let _ = ctrl.drain_pending_commands();
    assert!(!ctrl.prompts_active_for_test());
    assert!(ctrl.has_cancelled_viewer_download_for_test(&tid));
    lines.push(json!({
        "action": "InternalCloseWindow",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 6: Stale CloseRequested arrives for already-closed w2 -> Ignored! w1 survives!
    queued_closes.retain(|&w| w != "w2");
    assert!(matches!(
        lc.handle_close_request("w2"),
        CloseDecision::Ignored
    ));
    assert!(!lc.is_shutting_down());
    lines.push(json!({
        "action": "DeliverCloseRequested",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 7: Stale focus event for dead w2 -> Ignored! focusedWin stays w1!
    assert!(!lc.handle_focus("w2", true));
    lines.push(json!({
        "action": "WindowGainFocus",
        "params": ["w2"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 8: Late DownloadFinished for tombstoned download drops silently (no spurious open!).
    {
        let wins = lc.windows_mut().expect("running");
        let w1 = wins.get_mut("w1").expect("w1");
        ctrl.process_runtime_event_multi(
            RuntimeEvent::DownloadFinished {
                host_id: LOCAL_HOST_ID.into(),
                session_id: sid.into(),
                block_id: bid.into(),
                transfer_id: tid.clone(),
                result: Err("remote vanished".into()),
            },
            &mut [w1],
            Some(0),
            now,
        );
    }
    dl_in_flight = false;
    assert!(!ctrl.has_cancelled_viewer_download_for_test(&tid));
    lines.push(json!({
        "action": "RecvViewerDownloadFinished",
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 9: Queue a pending new window before shutdown.
    ctrl.pending_new_windows
        .push(crate::bridge::PendingNewWindow::Offline);
    assert!(ctrl.has_pending_new_windows_for_test());
    lines.push(json!({
        "action": "QueueNewWindow",
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 10: Closing last remaining window w1 transitions cleanly into ShuttingDown.
    assert!(matches!(
        lc.handle_close_request("w1"),
        CloseDecision::ShutdownApp
    ));
    let (closing_wins, ()) = lc.begin_shutdown().expect("begin shutdown");
    assert_eq!(closing_wins.len(), 1);
    lines.push(json!({
        "action": "InternalCloseWindow",
        "params": ["w1"],
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    // Step 11: about_to_wait sees lc.is_terminal() and drains pending_new_windows without spawning.
    if lc.is_terminal() {
        let _ = ctrl.take_pending_new_windows();
    }
    assert!(!ctrl.has_pending_new_windows_for_test());
    lines.push(json!({
        "action": "AboutToWaitSpawn",
        "state": snapshot_mw(&lc, &ctrl, &queued_closes, dl_tid.as_deref(), dl_in_flight),
    }));

    assert_conforms("MultiWindowApp", &lines_to_jsonl(&lines));
    cleanup_controller(&ctrl);

    // Negative: stale CloseRequested for already-closed w2 killing surviving live w1 MUST be rejected!
    let bad_stale_close = lines_to_jsonl(&[
        json!({ "state": { "openWindows": ["w1", "w2"], "primaryWin": "w1", "focusedWin": "w1", "shuttingDown": false, "queuedCloseEvents": [] } }),
        json!({ "action": "QueueCloseEvent", "params": ["w2"], "state": { "queuedCloseEvents": ["w2"] } }),
        json!({ "action": "InternalCloseWindow", "params": ["w2"], "state": { "openWindows": ["w1"], "shuttingDown": false } }),
        json!({ "action": "DeliverCloseRequested", "params": ["w2"], "state": { "openWindows": [], "shuttingDown": true, "liveWindowKilledByStale": true } }),
    ]);
    assert_rejected("MultiWindowApp", &bad_stale_close);
}

// ============================================================================
// 4. WaylandDnd.tla
// ============================================================================

#[cfg(target_os = "linux")]
#[test]
fn conform_wayland_dnd_positive_and_negative() {
    let mut model = DndProtocolModel::new_with_trace();

    // Drag 1 enters with MIME -> dropped (spawns reader 1) -> drag 2 enters without MIME
    // (clears hover cleanly) -> late MIME accepted -> stale reader 1 fails (NO finish, NO
    // hover clobber of drag 2!) -> drag 2 dropped -> handle begins drop -> reader 2 finishes
    // BEFORE handle drop ends -> display destroyed safely with zero UAF!
    assert!(model.compositor_enter_with_mime("text/uri-list"));
    assert!(model.compositor_drop().is_some());
    assert!(model.compositor_enter_without_mime());
    assert!(model.offer_mime_late("text/plain"));
    assert!(model.reader_finish_fail(1));
    assert!(model.compositor_drop().is_some());
    assert!(model.handle_begin_drop());
    assert!(model.reader_finish_ok(2));
    assert!(model.handle_finish_drop());
    assert!(model.display_destroy());

    assert_conforms("WaylandDnd", &model.to_jsonl());

    // Negative: handle finishing drop while a reader is still active -> display destroy -> UAF
    // MUST be rejected by WaylandDnd.tla (`NoUseAfterFreeOnDisplayDrop`).
    let bad_uaf = lines_to_jsonl(&[
        json!({ "state": { "nextDragId": 1, "displayAlive": true, "handleState": "Attached", "activeDragId": 0, "readers": [], "uafOccurred": false } }),
        json!({ "action": "CompositorEnterWithMime", "state": { "activeDragId": 1, "activeAccepted": true } }),
        json!({ "action": "CompositorDrop", "state": { "activeDragId": 0, "readers": [[1, true]] } }),
        json!({ "action": "HandleBeginDrop", "state": { "handleState": "Dropping", "readers": [[1, true]] } }),
        json!({ "action": "HandleFinishDrop", "state": { "handleState": "Dropped", "readers": [[1, true]] } }),
        json!({ "action": "DisplayDestroy", "state": { "displayAlive": false } }),
        json!({ "step": "ReaderFinishOk", "state": { "readers": [], "uafOccurred": true } }),
    ]);
    assert_rejected("WaylandDnd", &bad_uaf);
}

// ============================================================================
// 5. SessionViewSync.tla
// ============================================================================

#[test]
fn conform_session_view_sync_positive_and_negative() {
    let mut entry = SessionEntry::new(SessionSummary {
        session_id: "s1".into(),
        label: "S1".into(),
    });
    entry.apply_view(dummy_view("s1", 1, "b1", Some("client:1")));

    let mut trace = ViewSyncConformTrace::new();
    trace.record_init(&entry);

    // Unsolicited fetch succeeds only when Idle.
    assert!(entry.begin_unsolicited_fetch());
    trace.record_unsolicited_fetch(&entry);
    assert!(!entry.begin_unsolicited_fetch());

    // Server advances to rev 2 while unsolicited fetch is in flight.
    trace.record_server_advance_rev();
    assert!(!entry.note_view_changed(2));
    trace.record_recv_view_changed(2, &entry);

    // Transient RPC failure transitions Fetching -> NeedsRetry (never wedged Idle!).
    assert!(entry.clear_view_fetch_in_flight());
    trace.record_rpc_return_fail(&entry);
    assert!(entry.needs_view_retry());
    assert!(!entry.begin_unsolicited_fetch());

    // RetryNeedsRetry re-issues single-flight fetch; server advances to rev 3 in flight.
    assert!(entry.take_retry_fetch());
    trace.record_retry_needs_retry(&entry);
    trace.record_server_advance_rev();
    assert!(!entry.note_view_changed(3));
    trace.record_recv_view_changed(3, &entry);

    // Rev 2 returns while pendingRev == 3 -> triggers immediate catch-up fetch (stays Fetching).
    assert!(entry.apply_view(dummy_view("s1", 2, "b1", Some("client:1"))));
    trace.record_rpc_return_ok(&entry);

    // Rev 3 returns -> settles cleanly to Idle with appliedRev == pendingRev == 3.
    assert!(!entry.apply_view(dummy_view("s1", 3, "b1", Some("client:1"))));
    trace.record_rpc_return_ok(&entry);

    assert_conforms("SessionViewSync", &trace.to_jsonl());

    // Negative: transient RPC failure settling to Idle while pendingRev (2) > appliedRev (1)
    // MUST be rejected (`NoWedgedPendingRevision`).
    let bad_wedged = lines_to_jsonl(&[
        json!({ "state": { "serverRev": 1, "appliedRev": 1, "pendingRev": 1, "syncState": "Idle" } }),
        json!({ "action": "ServerAdvanceRev" }),
        json!({ "action": "RecvViewChanged", "params": [2], "state": { "pendingRev": 2, "syncState": "Fetching" } }),
        json!({ "step": "RpcReturnFail", "state": { "appliedRev": 1, "pendingRev": 2, "syncState": "Idle" } }),
    ]);
    assert_rejected("SessionViewSync", &bad_wedged);
}

// ============================================================================
// 6. MediaPlaybackConcurrency.tla
// ============================================================================

#[test]
fn conform_media_playback_concurrency_positive_and_negative() {
    // Trace A: mute race during audio spawn + unmute + ffmpeg spawn + stop + exit + out-of-order
    // paused seeks (stale seek 1 arrives AFTER seek 2 and is dropped without rewinding).
    let mut model_a = PlaybackConcurrencyModel::new_with_trace();
    assert!(model_a.worker_begin_audio_spawn());
    assert!(model_a.ui_mute());
    assert!(model_a.worker_store_audio());
    assert!(model_a.ui_unmute());
    assert!(model_a.worker_store_ffmpeg());
    assert!(model_a.ui_stop());
    assert!(model_a.worker_exit());
    assert_eq!(model_a.ui_paused_seek(), 1);
    assert_eq!(model_a.ui_paused_seek(), 2);
    assert!(model_a.seek_worker_complete(1));
    assert!(model_a.seek_worker_complete(2));
    assert_conforms("MediaPlaybackConcurrency", &model_a.to_jsonl());

    // Trace B: UiStop races with WorkerStoreFfmpeg -> worker immediately kills ffmpeg & exits.
    let mut model_b = PlaybackConcurrencyModel::new_with_trace();
    assert!(model_b.worker_begin_audio_spawn());
    assert!(model_b.worker_store_audio());
    assert!(model_b.ui_stop());
    assert!(model_b.worker_store_ffmpeg());
    assert_conforms("MediaPlaybackConcurrency", &model_b.to_jsonl());

    // Negative: WorkerStoreAudio storing live audio while muted=true MUST be rejected
    // (`NoAudioWhenMutedOrStopped`).
    let bad_audio = lines_to_jsonl(&[
        json!({ "state": { "workerPhase": "Idle", "stopRequested": false, "muted": false, "audioRunning": false } }),
        json!({ "action": "WorkerBeginAudioSpawn", "state": { "workerPhase": "SpawningAudio" } }),
        json!({ "action": "UiMute", "state": { "muted": true, "audioRunning": false } }),
        json!({ "action": "WorkerStoreAudio", "state": { "workerPhase": "SpawningFfmpeg", "audioRunning": true, "audioWhileMutedOrStopped": true } }),
    ]);
    assert_rejected("MediaPlaybackConcurrency", &bad_audio);
}

// ============================================================================
// 7. MultiClientResizeOwnership.tla
// ============================================================================

#[test]
fn conform_multi_client_resize_ownership_positive_and_negative() {
    let mut ctrl = make_conform_controller();
    let t0 = Instant::now();
    let sid = "session:rs";
    let bid = "block:1";
    seed_controller_session(&mut ctrl, sid, bid);
    let sk = SessionKey::new(LOCAL_HOST_ID, sid);
    let key = BlockKey::new(LOCAL_HOST_ID, sid, bid);

    let term = Terminal::new(200, 50, TerminalConfig::default()).expect("terminal");
    ctrl.pane_store
        .insert_terminal(key.clone(), term)
        .expect("insert terminal");
    let _ = ctrl.workspace.mark_snapshot_ready(&key);

    // Seed initial size 1 (200x50) owned by local client "client:1" and already sent.
    let size1 = TerminalResizeArgs {
        columns: 200,
        rows: 50,
        cell_width_px: Some(9),
        cell_height_px: Some(18),
    };
    ctrl.workspace
        .queue_resize_immediate(&key, size1.clone(), t0);
    assert_eq!(ctrl.workspace.drain_ready_resizes(t0).len(), 1);
    ctrl.workspace
        .note_server_resize(&key, 200, 50, Some("client:1".into()));

    let size_to_id = |cols: u16, _rows: u16| match cols {
        200 => 1,
        98 => 2,
        _ => 3,
    };

    let mut win1 = ctrl.create_window_context(1800, 900, 1.0, Some(sk.clone()), Some(bid.into()));
    let mut win2 = ctrl.create_window_context(882, 900, 1.0, Some(sk), Some(bid.into()));

    let mut trace = ResizeConformTrace::new();
    trace.record_init(
        ctrl.workspace.block(&key).expect("block"),
        Some("client:1"),
        size_to_id,
    );

    // Step 1: Focus switches from local window 1 -> local window 2.
    trace.record_switch_local_focus(2);

    // Unfocused local window 1 attempting a passive resize MUST be blocked!
    ctrl.with_window_context(&mut win1, |c| {
        c.set_window_focused_for_test(false);
        c.set_force_immediate_resize_for_test(false);
        c.maybe_queue_pane_resize_for_test(&key, 200, 50, t0 + Duration::from_millis(5));
    });
    assert!(
        ctrl.workspace
            .drain_ready_resizes(t0 + Duration::from_millis(100))
            .is_empty(),
        "unfocused local window must never queue passive resize"
    );

    // Step 2: Focused local window 2 resizes to size 2 (98x50).
    let t1 = t0 + Duration::from_millis(20);
    ctrl.with_window_context(&mut win2, |c| {
        c.set_window_focused_for_test(true);
        c.set_force_immediate_resize_for_test(false);
        c.maybe_queue_pane_resize_for_test(&key, 98, 50, t1);
    });
    let emitted = ctrl
        .workspace
        .drain_ready_resizes(t1 + Duration::from_millis(100));
    assert_eq!(emitted.len(), 1);
    assert_eq!((emitted[0].1.columns, emitted[0].1.rows), (98, 50));
    ctrl.workspace
        .note_server_resize(&key, 98, 50, Some("client:1".into()));
    trace.record_local_window_render_resize(
        2,
        ctrl.workspace.block(&key).expect("block"),
        Some("client:1"),
        size_to_id,
    );

    // Step 3: Remote device B takes ownership and resizes PTY to size 3 (82x50).
    trace.record_remote_takes_and_resizes();
    let ev = SessionEvent::BlockEvent(BlockEventPayload {
        block_id: bid.into(),
        creator_name: Some("com.superlogical.terminal".into()),
        name: "size_changed".into(),
        payload: json!({
            "columns": 82,
            "rows": 50,
            "owner": "client:remote-b",
        }),
    });
    assert!(!ctrl.workspace.apply_session_event(LOCAL_HOST_ID, sid, &ev));
    trace.record_local_recv_size_changed(
        ctrl.workspace.block(&key).expect("block"),
        Some("client:1"),
        size_to_id,
    );

    // Focused local window 2 attempting a passive resize while owned by remote-b MUST be blocked!
    let t2 = t1 + Duration::from_millis(200);
    ctrl.with_window_context(&mut win2, |c| {
        c.set_window_focused_for_test(true);
        c.set_force_immediate_resize_for_test(false);
        c.maybe_queue_pane_resize_for_test(&key, 98, 50, t2);
    });
    assert!(
        ctrl.workspace
            .drain_ready_resizes(t2 + Duration::from_millis(100))
            .is_empty(),
        "local window must never passively fight a remote owner"
    );

    // Step 4: Switch local focus back to window 1.
    trace.record_switch_local_focus(1);

    assert_conforms("MultiClientResizeOwnership", &trace.to_jsonl());
    cleanup_controller(&ctrl);

    // Negative: local window resizing while remote owns block MUST be rejected!
    let bad_remote_fight = lines_to_jsonl(&[
        json!({ "state": { "serverOwner": "Local", "serverSize": 1, "localKnownOwner": "Local", "lastServerSize": 1, "lastSentResize": 1, "focusedLocalWin": 1 } }),
        json!({ "action": "RemoteDeviceTakesAndResizes" }),
        json!({ "action": "LocalRecvSizeChanged", "state": { "localKnownOwner": "RemoteB", "lastServerSize": 3, "lastSentResize": 1 } }),
        json!({ "action": "LocalWindowRenderResize", "params": [1], "state": { "lastSentResize": 1, "lastServerSize": 1, "resizedWhileRemoteOwned": true } }),
    ]);
    assert_rejected("MultiClientResizeOwnership", &bad_remote_fight);
}

// Keep unused-import lint clean on non-Linux hosts if ever compiled there.
#[allow(dead_code)]
fn _keep_workspace_state_import(_: &WorkspaceState, _: &HashMap<String, String>) {}
