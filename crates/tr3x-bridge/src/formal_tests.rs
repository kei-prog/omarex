//! Formal conformance (`everystate conform`), regression, and `proptest` property tests for
//! `tr3x-bridge`'s explicit Rust enum state machines against `formal/proto/*.tla`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use serde_json::{Value, json};

use crate::ActionRegistry;
use crate::keymap::{
    ClientKeymapResponse, KeyBinding, KeyChord, KeyMode, KeyResolution, KeymapConfigMeta,
    KeymapEngine, KeymapInputState, KeymapSyncState, Modifiers, WhichKeyHint, WhichKeyTarget,
    WireKeyBinding,
};
use crate::perform::{
    ClientCallRequest, ClientPrincipal, ProxyCallTracker, authorize_principal, plan_remote_call,
};
use crate::prompts::{
    ClientReplyBody, PromptBody, PromptEndedEvent, PromptItem, PromptManager, PromptManagerState,
    PromptOpenOutcome, PromptRequest, PromptSession, PromptSpec,
};
use crate::t3_session::{
    BlockedKind, PriorityDot, ProgramActivity, ProgramState, ProgramStatusRecord, ProgressPct,
    WorkingIndicator, build_tab_card, rollup_records, sanitize_status_text,
};

static EVERYSTATE_LOCK: Mutex<()> = Mutex::new(());
static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

fn formal_proto_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("formal")
        .join("proto")
}

struct TraceRecorder {
    lines: Vec<String>,
}

impl TraceRecorder {
    fn new(initial_state: Value) -> Self {
        Self {
            lines: vec![json!({ "state": initial_state }).to_string()],
        }
    }

    fn record(&mut self, action: &str, state: Value) {
        self.lines
            .push(json!({ "action": action, "state": state }).to_string());
    }

    fn record_with_params(&mut self, action: &str, params: Value, state: Value) {
        self.lines
            .push(json!({ "action": action, "params": params, "state": state }).to_string());
    }

    fn run_conform(&self, spec_tla: &str, cfg_file: &str) -> (i32, String) {
        let _guard = EVERYSTATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = formal_proto_dir();
        let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let trace_path = std::env::temp_dir().join(format!(
            "omarex-conform-{}-{}-{seq}.jsonl",
            spec_tla,
            std::process::id()
        ));
        std::fs::write(&trace_path, self.lines.join("\n") + "\n")
            .expect("write JSONL conform trace");

        let mut last_code = -1;
        let mut last_out = String::new();
        for attempt in 0..2 {
            let output = Command::new("npx")
                .current_dir(&dir)
                .arg("-y")
                .arg("everystate")
                .arg("conform")
                .arg("-trace")
                .arg(&trace_path)
                .arg("-config")
                .arg(cfg_file)
                .arg(spec_tla)
                .output()
                .expect("spawn npx -y everystate conform");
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

    fn assert_conforms(&self, spec_tla: &str, cfg_file: &str) {
        let (code, out) = self.run_conform(spec_tla, cfg_file);
        assert_eq!(
            code,
            0,
            "everystate conform failed for {spec_tla} ({cfg_file}):\ntrace:\n{}\n{out}",
            self.lines.join("\n")
        );
    }

    fn assert_rejected(&self, spec_tla: &str, cfg_file: &str) {
        let (code, out) = self.run_conform(spec_tla, cfg_file);
        assert!(
            code == 20 || code == 12,
            "expected everystate conform to reject broken trace (exit 20/12), got {code}:\n{out}"
        );
    }
}

fn make_pick_allow_other(call_id: &str, timeout_ms: u64) -> PromptRequest {
    PromptRequest {
        call_id: call_id.to_owned(),
        action: Some("t3_snooze".to_owned()),
        timeout_ms,
        prompt: PromptSpec {
            kind: "pick".to_owned(),
            title: "Snooze".to_owned(),
            placeholder: None,
            value: Some("45m".to_owned()),
            confirm: None,
            multiple: false,
            allow_other: true,
            items: Some(vec![PromptItem {
                id: "1h".to_owned(),
                title: "1 hour".to_owned(),
                subtitle: None,
                icon: None,
                detail: None,
                selected: false,
            }]),
        },
    }
}

// ============================================================================
// 1. PromptAndProxyLifecycle.tla — Conformance & Regression Tests
// ============================================================================

#[test]
fn conform_prompt_and_proxy_lifecycle_auto_expire_single_reply_and_linear_proxy() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    let mut mgr = PromptManager::new();
    let mut tracker = ProxyCallTracker::new();

    let mut trace = TraceRecorder::new(json!({
        "clock": 0,
        "activePrompt": "None",
        "proxyState": "Idle",
        "proxyReplies": 0
    }));

    // 1. Open p1 with 1s timeout at t0 (clock = 0)
    assert_eq!(
        mgr.on_prompt_requested(make_pick_allow_other("p1", 1000), t0),
        PromptOpenOutcome::Opened
    );
    assert!(matches!(mgr.state(), PromptManagerState::Open(_)));
    trace.record_with_params(
        "ServerRequestPrompt",
        json!(["p1"]),
        json!({ "activePrompt": "p1", "activeDeadline": 1 }),
    );

    // 2. Clock advances to t1 (clock = 1 >= deadline of p1)
    trace.record("TickClock", json!({ "clock": 1 }));

    // 3. p2 arrives at t1 BEFORE check_timeout was polled -> p1 auto-expires, p2 opens cleanly!
    assert_eq!(
        mgr.on_prompt_requested(make_pick_allow_other("p2", 1000), t1),
        PromptOpenOutcome::Opened
    );
    assert_eq!(mgr.active().map(|s| s.call_id.as_str()), Some("p2"));
    trace.record_with_params(
        "ServerRequestPrompt",
        json!(["p2"]),
        json!({
            "activePrompt": "p2",
            "activeDeadline": 2,
            "spuriousBusyOnExpired": false
        }),
    );

    // 4. User submits custom `allow_other` text via PromptManager::submit_other_text_at(t1):
    //    consumes Open -> Idle atomically!
    let r2 = mgr
        .submit_other_text_at(t1)
        .expect("allow_other reply produced");
    assert_eq!(r2.call_id, "p2");
    assert!(matches!(r2.body(), Ok(ClientReplyBody::Ok(_))));
    assert!(matches!(mgr.state(), PromptManagerState::Idle));
    // Attempting a second submit/cancel MUST return None (at-most-once reply!)
    assert!(mgr.submit_enter_at(t1).is_none());
    assert!(mgr.cancel_at(t1).is_none());
    trace.record(
        "UserSubmitOtherDirect",
        json!({
            "activePrompt": "None",
            "promptReplies": { "p1": 0, "p2": 1 }
        }),
    );

    // 5. Multi-server proxy call: register -> complete_ok -> subsequent timeout produces 0 replies!
    let plan = plan_remote_call(
        ClientCallRequest {
            call_id: "proxy-1".to_owned(),
            server: "mac".to_owned(),
            method: "session.list".to_owned(),
            args: None,
        },
        &["local", "mac"],
    )
    .expect("valid proxy plan");
    tracker.register(plan, t1).expect("registered");
    assert_eq!(tracker.in_flight_count(), 1);
    trace.record(
        "ServerRequestProxyCall",
        json!({ "proxyState": "InFlight", "proxyReplies": 0 }),
    );

    let proxy_reply = tracker
        .complete_ok("proxy-1", json!({ "sessions": [] }))
        .expect("single reply");
    assert_eq!(proxy_reply.call_id, "proxy-1");
    assert_eq!(tracker.in_flight_count(), 0);
    // Racing timeout after completion emits ZERO duplicate replies!
    assert!(
        tracker
            .expire_timed_out(t1 + Duration::from_secs(30))
            .is_empty()
    );
    assert!(
        tracker
            .complete_error("proxy-1", "timeout", "late")
            .is_none()
    );
    trace.record(
        "ProxyRemoteReplyOk",
        json!({ "proxyState": "Done", "proxyReplies": 1 }),
    );

    trace.assert_conforms(
        "PromptAndProxyLifecycle.tla",
        "PromptAndProxyLifecycle_Fixed.cfg",
    );

    // Negative conform check ("See it fail"): a broken trace where p2 gets busy after p1 expired
    // must be rejected by everystate conform!
    let mut bad = TraceRecorder::new(json!({ "clock": 0, "activePrompt": "None" }));
    bad.record_with_params(
        "ServerRequestPrompt",
        json!(["p1"]),
        json!({ "activePrompt": "p1" }),
    );
    bad.record("TickClock", json!({ "clock": 1 }));
    bad.record_with_params(
        "ServerRequestPrompt",
        json!(["p2"]),
        json!({ "activePrompt": "p1", "spuriousBusyOnExpired": true }),
    );
    bad.assert_rejected(
        "PromptAndProxyLifecycle.tla",
        "PromptAndProxyLifecycle_Fixed.cfg",
    );
}

#[test]
fn prompt_session_handles_u64_max_timeout_without_panic_and_enforces_body_invariants() {
    let now = Instant::now();
    // Huge timeout_ms = u64::MAX must NOT panic Instant::add!
    let req = make_pick_allow_other("huge-to", u64::MAX);
    let session = PromptSession::from_request(req, now).expect("clamped safely");
    assert!(matches!(
        session.body(),
        PromptBody::PickSingle {
            allow_other: true,
            ..
        }
    ));

    // Pick with multiple=true & allow_other=true silently enforces allow_other=false via PickMultiple!
    let mut multi_req = make_pick_allow_other("multi-no-other", 10_000);
    multi_req.prompt.multiple = true;
    let multi_sess = PromptSession::from_request(multi_req, now).expect("valid multi");
    assert!(matches!(multi_sess.body(), PromptBody::PickMultiple { .. }));
    assert!(!multi_sess.has_other_row());
    assert!(multi_sess.submit_other_text_at(now).is_none());
}

#[test]
fn authorize_principal_fails_closed_when_peer_uid_missing() {
    let missing_uid = ClientPrincipal {
        kind: "peer".to_owned(),
        transport: "unix".to_owned(),
        uid: None,
        ..Default::default()
    };
    assert!(
        authorize_principal(&missing_uid, Some(1000)).is_err(),
        "peer principal with missing UID MUST fail closed when local_uid is known"
    );

    let matching_uid = ClientPrincipal {
        kind: "peer".to_owned(),
        transport: "unix".to_owned(),
        uid: Some(1000),
        ..Default::default()
    };
    assert!(authorize_principal(&matching_uid, Some(1000)).is_ok());
    assert!(authorize_principal(&matching_uid, Some(1001)).is_err());
}

// ============================================================================
// 2. KeymapEngine.tla — Conformance, Reload Pruning & Registry Coherency
// ============================================================================

#[test]
fn conform_keymap_engine_prunes_removed_modes_dedupes_stack_and_syncs_hash() {
    let mut engine = KeymapEngine::default();
    let initial_resp = ClientKeymapResponse {
        bindings: vec![
            WireKeyBinding {
                keys: vec!["ctrl+b>c".to_owned()],
                action: "client.tab.new".to_owned(),
                args: None,
                mode: None,
                source: Some("init.lua:1".to_owned()),
            },
            WireKeyBinding {
                keys: vec!["resize/g>d".to_owned()],
                action: "pane.balance".to_owned(),
                args: None,
                mode: None,
                source: Some("init.lua:2".to_owned()),
            },
        ],
        actions: vec![],
        modes: vec![
            KeyMode {
                name: "resize".to_owned(),
                exclusive: true,
                blocked: vec![],
            },
            KeyMode {
                name: "triage".to_owned(),
                exclusive: false,
                blocked: vec![],
            },
        ],
        diagnostics: vec![],
        config: KeymapConfigMeta {
            generation: 1,
            hash: "h1".to_owned(),
            ..Default::default()
        },
    };
    engine.apply_server_keymap(&initial_resp);
    assert_eq!(
        engine.sync_state(),
        &KeymapSyncState::Synced {
            generation: 1,
            hash: Some("h1".to_owned()),
            instance_id: String::new(),
        }
    );

    let mut trace = TraceRecorder::new(json!({
        "registeredModes": ["resize", "triage"],
        "modeStack": [],
        "pendingSeq": "None",
        "syncGen": 1,
        "syncHash": "h1"
    }));

    // Enter "resize", then enter "resize" a SECOND time -> deduplicated! Stack stays ["resize"].
    let _ = engine.enter_mode("resize");
    trace.record_with_params(
        "EnterMode",
        json!(["resize"]),
        json!({ "modeStack": ["resize"], "pendingSeq": "None" }),
    );
    let _ = engine.enter_mode("resize");
    assert!(matches!(
        engine.input_state(),
        KeymapInputState::InMode { stack, .. } if stack == &vec!["resize".to_owned()]
    ));
    trace.record_with_params(
        "EnterMode",
        json!(["resize"]),
        json!({ "modeStack": ["resize"], "pendingSeq": "None" }),
    );

    // Start pending mode sequence `g` inside "resize"
    assert!(matches!(
        engine.resolve_key(KeyChord::new(Modifiers::NONE, "g")),
        KeyResolution::PendingSequence { .. }
    ));
    assert_eq!(engine.pending_sequence().len(), 1);
    trace.record(
        "StartModeSeq",
        json!({ "modeStack": ["resize"], "pendingSeq": "ModePrefix" }),
    );

    // Server hot-reload removes "resize" mode, removes sequences, sends empty hash with gen=2!
    let reloaded = ClientKeymapResponse {
        bindings: vec![],
        actions: vec![],
        modes: vec![KeyMode {
            name: "triage".to_owned(),
            exclusive: false,
            blocked: vec![],
        }],
        diagnostics: vec![],
        config: KeymapConfigMeta {
            generation: 2,
            hash: String::new(),
            ..Default::default()
        },
    };
    engine.apply_server_keymap(&reloaded);

    // Verify all 3 invariants:
    // 1. Removed "resize" was pruned -> input_state is Normal
    assert_eq!(engine.input_state(), &KeymapInputState::Normal);
    assert_eq!(engine.active_mode(), None);
    // Attempting to enter removed or empty modes MUST be rejected without mutating input_state!
    assert!(engine.enter_mode("resize").is_empty());
    assert!(engine.enter_mode("").is_empty());
    assert!(engine.enter_mode("nonexistent").is_empty());
    assert_eq!(engine.input_state(), &KeymapInputState::Normal);
    // 2. Pending sequence cleared
    assert!(engine.pending_sequence().is_empty());
    // 3. Empty hash cleared stale "h1" -> hash is None (not stale "h1"!)
    assert_eq!(
        engine.sync_state(),
        &KeymapSyncState::Synced {
            generation: 2,
            hash: None,
            instance_id: String::new(),
        }
    );
    assert!(engine.needs_refresh("h1"));

    trace.record_with_params(
        "ApplyServerKeymapReload",
        json!([true]),
        json!({
            "registeredModes": ["triage"],
            "modeStack": [],
            "pendingSeq": "None",
            "syncGen": 2,
            "syncHash": "None"
        }),
    );

    trace.assert_conforms("KeymapEngine.tla", "KeymapEngine_Fixed.cfg");

    // Negative conform check: retaining stale "resize" after reload must be rejected!
    let mut bad = TraceRecorder::new(json!({
        "registeredModes": ["resize", "triage"],
        "modeStack": [],
        "syncGen": 1,
        "syncHash": "h1"
    }));
    bad.record_with_params(
        "EnterMode",
        json!(["resize"]),
        json!({ "modeStack": ["resize"] }),
    );
    bad.record_with_params(
        "ApplyServerKeymapReload",
        json!([false]),
        json!({ "registeredModes": ["triage"], "modeStack": ["resize"] }),
    );
    bad.assert_rejected("KeymapEngine.tla", "KeymapEngine_Fixed.cfg");
}

#[test]
fn action_registry_keeps_shortcut_hints_coherent_and_which_key_target_exact() {
    let mut reg = ActionRegistry::default();
    reg.set_user_overrides(vec![KeyBinding {
        keys: vec![KeyChord::new(Modifiers::CTRL_ALT, "z")],
        mode: None,
        action: "client.palette.toggle".to_owned(),
        args: None,
        source: Some("user".to_owned()),
        aliased_from_ctrl_cmd: false,
    }]);
    assert_eq!(
        reg.get("client.palette.toggle")
            .and_then(|e| e.shortcut_hint.as_deref()),
        Some("Ctrl+Alt+Z")
    );

    let act_hint = WhichKeyHint::action(KeyChord::new(Modifiers::NONE, "a"), "pane.zoom");
    assert_eq!(
        act_hint.target(),
        WhichKeyTarget::Action("pane.zoom".into())
    );
    let pfx_hint = WhichKeyHint::prefix(KeyChord::new(Modifiers::NONE, "g"));
    assert_eq!(pfx_hint.target(), WhichKeyTarget::Prefix);
}

// ============================================================================
// 3. proptest Suites (Sanitization, Auth Fail-Closed, ProgramActivity, Stateful FSMs)
// ============================================================================

#[derive(Debug, Clone)]
enum PromptOp {
    Request {
        id: u8,
        timeout_ms: u64,
        allow_other: bool,
        multiple: bool,
    },
    TickMs(u64),
    SubmitEnter,
    SubmitConfirm,
    SubmitOther,
    Cancel,
    Ended(u8),
    CheckTimeout,
}

fn prompt_op_strategy() -> impl Strategy<Value = PromptOp> {
    prop_oneof![
        (0u8..4, 0u64..5000, any::<bool>(), any::<bool>()).prop_map(
            |(id, timeout_ms, allow_other, multiple)| PromptOp::Request {
                id,
                timeout_ms,
                allow_other,
                multiple,
            }
        ),
        (0u64..2500).prop_map(PromptOp::TickMs),
        Just(PromptOp::SubmitEnter),
        Just(PromptOp::SubmitConfirm),
        Just(PromptOp::SubmitOther),
        Just(PromptOp::Cancel),
        (0u8..4).prop_map(PromptOp::Ended),
        Just(PromptOp::CheckTimeout),
    ]
}

#[derive(Debug, Clone)]
enum KeymapOp {
    EnterMode(usize),
    ExitMode,
    ExitAll,
    PressKey(usize),
    Reload {
        keep_resize: bool,
        empty_hash: bool,
        generation: u64,
    },
}

fn keymap_op_strategy() -> impl Strategy<Value = KeymapOp> {
    prop_oneof![
        (0usize..4).prop_map(KeymapOp::EnterMode),
        Just(KeymapOp::ExitMode),
        Just(KeymapOp::ExitAll),
        (0usize..5).prop_map(KeymapOp::PressKey),
        (any::<bool>(), any::<bool>(), 1u64..10).prop_map(
            |(keep_resize, empty_hash, generation)| {
                KeymapOp::Reload {
                    keep_resize,
                    empty_hash,
                    generation,
                }
            }
        ),
    ]
}

proptest! {
    /// Bug class #11: sanitize_status_text strips all ASCII controls & Unicode BiDi overrides/isolates.
    #[test]
    fn prop_sanitize_status_text_strips_controls_and_bidi(raw in ".*") {
        let clean = sanitize_status_text(&raw);
        for ch in clean.chars() {
            let cp = ch as u32;
            prop_assert!(!ch.is_control());
            prop_assert!(!(0x202A..=0x202E).contains(&cp));
            prop_assert!(!(0x2066..=0x2069).contains(&cp));
        }
    }

    /// ProgramActivity / ProgressPct / rollup_records make illegal status combinations unrepresentable.
    #[test]
    fn prop_program_activity_and_rollup_invariants(
        raw_progress in any::<Option<u8>>(),
        unseen in any::<bool>(),
        state_idx in 0usize..6,
        kind_idx in 0usize..5,
    ) {
        let state = [
            ProgramState::Blocked,
            ProgramState::Error,
            ProgramState::Waiting,
            ProgramState::Working,
            ProgramState::Done,
            ProgramState::Idle,
        ][state_idx];
        let kind = match kind_idx {
            0 => None,
            1 => Some(BlockedKind::Permission),
            2 => Some(BlockedKind::Question),
            3 => Some(BlockedKind::Auth),
            _ => Some(BlockedKind::Other),
        };
        let rec = ProgramStatusRecord {
            id: "r".into(),
            state,
            kind,
            progress: raw_progress,
            app: Some("claude".into()),
            effective_app: None,
            title: None,
            msg: None,
            unseen,
        };
        let rolled = rollup_records(&[rec]).unwrap();
        let activity = rolled.activity();
        // Progress is always clamped <= 100 and only present for Working/Blocked
        if let Some(p) = rolled.progress {
            prop_assert!(p <= 100);
            prop_assert!(matches!(rolled.state, ProgramState::Working | ProgramState::Blocked));
        }
        // BlockedKind is ONLY present when state == Blocked
        if rolled.kind.is_some() {
            prop_assert_eq!(rolled.state, ProgramState::Blocked);
        }
        // Tab card priority_dot & working_indicator match ProgramActivity 1-to-1
        let card = build_tab_card("Thread", Some("repo"), None, Some(&rolled), None);
        prop_assert_eq!(card.priority_dot, activity.priority_dot());
        prop_assert_eq!(card.working_indicator, activity.working_indicator());
        if let Some(p) = raw_progress {
            prop_assert!(ProgressPct::new(p).get() <= 100);
        }
        if matches!(activity, ProgramActivity::Idle) {
            prop_assert_eq!(card.priority_dot, PriorityDot::None);
            prop_assert_eq!(card.working_indicator, WorkingIndicator::None);
        }
    }

    /// authorize_principal NEVER fails open for Unix peer missing/mismatched UID, anonymous, or tagged tailscale.
    #[test]
    fn prop_authorize_principal_fail_closed(
        local_uid in 0u32..100_000,
        peer_uid in any::<Option<u32>>(),
        tag in "[a-z:_-]{1,16}",
    ) {
        let peer = ClientPrincipal {
            kind: "peer".to_owned(),
            transport: "unix".to_owned(),
            uid: peer_uid,
            ..Default::default()
        };
        let auth = authorize_principal(&peer, Some(local_uid));
        prop_assert_eq!(auth.is_ok(), peer_uid == Some(local_uid));

        let anon = ClientPrincipal {
            kind: "anonymous".to_owned(),
            ..Default::default()
        };
        prop_assert!(authorize_principal(&anon, Some(local_uid)).is_err());

        let tagged_ts = ClientPrincipal {
            kind: "tailscale".to_owned(),
            tags: vec![tag],
            ..Default::default()
        };
        prop_assert!(authorize_principal(&tagged_ts, Some(local_uid)).is_err());
    }

    /// Stateful PromptManager property: across arbitrary request/tick/submit/cancel/ended sequences,
    /// every call_id receives AT MOST ONE reply, expired prompts NEVER block new prompts with `busy`,
    /// and NO reply is ever produced past a prompt's deadline!
    #[test]
    fn prop_prompt_manager_stateful_invariants(ops in prop::collection::vec(prompt_op_strategy(), 1..40)) {
        let mut mgr = PromptManager::new();
        let mut now = Instant::now();
        let mut next_unique = 0u64;
        let mut replies_per_id: HashMap<String, usize> = HashMap::new();
        let mut active_id_by_slot: HashMap<u8, String> = HashMap::new();

        for op in ops {
            match op {
                PromptOp::Request { id, timeout_ms, allow_other, multiple } => {
                    let was_expired_before = mgr.active().is_some_and(|s| s.is_expired(now));
                    next_unique += 1;
                    let call_id = format!("call-{id}-{next_unique}");
                    let mut req = make_pick_allow_other(&call_id, timeout_ms);
                    req.prompt.allow_other = allow_other;
                    req.prompt.multiple = multiple;
                    match mgr.on_prompt_requested(req, now) {
                        PromptOpenOutcome::Opened => {
                            active_id_by_slot.insert(id, call_id);
                        }
                        PromptOpenOutcome::ImmediateReply(reply) => {
                            // An expired prompt MUST NEVER cause a `busy` rejection!
                            if reply.error.as_ref().is_some_and(|e| e.code == "busy") {
                                prop_assert!(!was_expired_before);
                            }
                            let cnt = replies_per_id.entry(reply.call_id).or_insert(0);
                            *cnt += 1;
                            prop_assert!(*cnt <= 1);
                        }
                    }
                }
                PromptOp::TickMs(ms) => {
                    now += Duration::from_millis(ms);
                }
                PromptOp::SubmitEnter => {
                    let was_expired = mgr.active().is_some_and(|s| s.is_expired(now));
                    if let Some(reply) = mgr.submit_enter_at(now) {
                        prop_assert!(!was_expired, "must never reply to expired prompt");
                        let cnt = replies_per_id.entry(reply.call_id).or_insert(0);
                        *cnt += 1;
                        prop_assert!(*cnt <= 1);
                        prop_assert!(!mgr.is_open());
                    }
                }
                PromptOp::SubmitConfirm => {
                    let was_expired = mgr.active().is_some_and(|s| s.is_expired(now));
                    if let Some(reply) = mgr.submit_confirm_at(now) {
                        prop_assert!(!was_expired, "must never reply to expired prompt");
                        let cnt = replies_per_id.entry(reply.call_id).or_insert(0);
                        *cnt += 1;
                        prop_assert!(*cnt <= 1);
                        prop_assert!(!mgr.is_open());
                    }
                }
                PromptOp::SubmitOther => {
                    let was_expired = mgr.active().is_some_and(|s| s.is_expired(now));
                    if let Some(reply) = mgr.submit_other_text_at(now) {
                        prop_assert!(!was_expired, "must never reply to expired prompt");
                        let cnt = replies_per_id.entry(reply.call_id).or_insert(0);
                        *cnt += 1;
                        prop_assert!(*cnt <= 1);
                        prop_assert!(!mgr.is_open());
                    }
                }
                PromptOp::Cancel => {
                    let was_expired = mgr.active().is_some_and(|s| s.is_expired(now));
                    if let Some(reply) = mgr.cancel_at(now) {
                        prop_assert!(!was_expired, "must never emit cancel reply after expiry");
                        let cnt = replies_per_id.entry(reply.call_id).or_insert(0);
                        *cnt += 1;
                        prop_assert!(*cnt <= 1);
                        prop_assert!(!mgr.is_open());
                    }
                }
                PromptOp::Ended(slot) => {
                    if let Some(cid) = active_id_by_slot.get(&slot) {
                        let _ = mgr.on_prompt_ended(&PromptEndedEvent {
                            call_id: cid.clone(),
                            reason: "answered".to_owned(),
                        });
                    }
                }
                PromptOp::CheckTimeout => {
                    let _ = mgr.check_timeout(now);
                }
            }
        }
    }

    /// Stateful KeymapEngine property: across arbitrary mode entries, key presses, and server
    /// hot-reloads, mode_stack never contains duplicates, active modes always exist after reload,
    /// and sync hash/generation stay strictly consistent.
    #[test]
    fn prop_keymap_engine_stateful_invariants(ops in prop::collection::vec(keymap_op_strategy(), 1..40)) {
        let mut engine = KeymapEngine::default();
        let mode_names = ["resize", "triage", "", "unregistered_mode"];
        let keys = [
            KeyChord::new(Modifiers::NONE, "escape"),
            KeyChord::new(Modifiers::CTRL, "b"),
            KeyChord::new(Modifiers::NONE, "c"),
            KeyChord::new(Modifiers::NONE, "g"),
            KeyChord::new(Modifiers::NONE, "x"),
        ];

        for op in ops {
            match op {
                KeymapOp::EnterMode(idx) => {
                    let _ = engine.enter_mode(mode_names[idx]);
                }
                KeymapOp::ExitMode => {
                    let _ = engine.exit_mode();
                }
                KeymapOp::ExitAll => {
                    engine.exit_all_modes();
                }
                KeymapOp::PressKey(idx) => {
                    let _ = engine.resolve_key(keys[idx].clone());
                }
                KeymapOp::Reload {
                    keep_resize,
                    empty_hash,
                    generation,
                } => {
                    let mut modes = vec![KeyMode {
                        name: "triage".to_owned(),
                        exclusive: false,
                        blocked: vec![],
                    }];
                    let mut bindings = vec![WireKeyBinding {
                        keys: vec!["ctrl+b>c".to_owned()],
                        action: "client.tab.new".to_owned(),
                        args: None,
                        mode: None,
                        source: None,
                    }];
                    if keep_resize {
                        modes.push(KeyMode {
                            name: "resize".to_owned(),
                            exclusive: true,
                            blocked: vec![],
                        });
                        bindings.push(WireKeyBinding {
                            keys: vec!["resize/g>c".to_owned()],
                            action: "pane.balance".to_owned(),
                            args: None,
                            mode: None,
                            source: None,
                        });
                    }
                    let hash = if empty_hash {
                        String::new()
                    } else {
                        format!("h-{generation}-{keep_resize}")
                    };
                    engine.apply_server_keymap(&ClientKeymapResponse {
                        bindings,
                        actions: vec![],
                        modes,
                        diagnostics: vec![],
                        config: KeymapConfigMeta {
                            generation,
                            hash: hash.clone(),
                            ..Default::default()
                        },
                    });

                    // After reload: pending_sequence is cleared!
                    prop_assert!(engine.pending_sequence().is_empty());
                    // Removed "resize" cannot remain on mode_stack!
                    if !keep_resize
                        && let KeymapInputState::InMode { stack, .. } = engine.input_state()
                    {
                        prop_assert!(!stack.iter().any(|m| m == "resize"));
                    }
                    // Sync hash consistency
                    if empty_hash {
                        prop_assert_eq!(
                            engine.sync_state(),
                            &KeymapSyncState::Synced {
                                generation,
                                hash: None,
                                instance_id: String::new(),
                            }
                        );
                    }
                }
            }

            // Global invariants checked after EVERY step (`KeymapEngine.tla`):
            // - InMode stack is non-empty
            // - No duplicate modes on stack (`NoDuplicateModeInStack`)
            // - Every active mode exists in registry (`ActiveModesExistInRegistry`)
            if let KeymapInputState::InMode { stack, .. } = engine.input_state() {
                prop_assert!(!stack.is_empty());
                let unique: std::collections::HashSet<&String> = stack.iter().collect();
                prop_assert_eq!(unique.len(), stack.len());
                for m in stack {
                    prop_assert!(
                        engine.is_known_mode(m),
                        "ActiveModesExistInRegistry violated: unknown mode {m:?} in stack {stack:?}"
                    );
                }
            }
        }
    }
}
