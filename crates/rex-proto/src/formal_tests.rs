//! Formal conformance (`everystate conform`), regression, and `proptest` property tests for
//! `rex-proto`'s explicit Rust enum state machines against `formal/proto/*.tla`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsReq, Response as WsResp};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role};
use uuid::Uuid;

use crate::control::{ConnectionStatus, ControlClient, ControlConfig, ControlNotification};
use crate::data_stream::{
    BytesDataStream, BytesStreamPhase, DataCloseAction, DataReconnectToken, DataWelcome,
    FramedChunk, RexApcFramer, RexControlMessage, TerminalCloseReason, TerminalDataStream,
    TerminalStreamChunk, TerminalStreamPhase, decode_ticket_16, encode_ticket_16,
};
use crate::endpoint::RexEndpoint;
use crate::transfer::{
    DEFAULT_MAX_DOWNLOAD_BYTES, DownloadResult, UploadBatch, download_file,
    sanitize_upload_filename, upload_file,
};
use crate::transport::RexWsStream;
use crate::types::{
    CONTROL_SUBPROTOCOL, ClipboardPayload, ClipboardWrittenEvent, ControlResponseBody,
    ControlResponseFrame, DATA_BYTES_SUBPROTOCOL, DATA_TERMINAL_SUBPROTOCOL, DirEntry,
    DirEntryKind, HostsListResponse, LayoutNode, LayoutNodeKind, ProgramResumeRecord,
    ReconnectToken, RpcError, SessionListResponse, TailscaleHttps, TailscaleHttpsState,
    TailscaleState, TailscaleStatus, TerminalListDirResponse,
};

/// Serialize `npx -y everystate conform` calls within this test binary so parallel Rust test
/// threads never contend on npx's local cache.
static EVERYSTATE_LOCK: Mutex<()> = Mutex::new(());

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

    fn run_conform(&self, spec_tla: &str, cfg_file: &str, extra_args: &[&str]) -> (i32, String) {
        let _guard = EVERYSTATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = formal_proto_dir();
        let trace_path = std::env::temp_dir().join(format!(
            "omarex-conform-{}-{}.jsonl",
            spec_tla,
            Uuid::new_v4()
        ));
        std::fs::write(&trace_path, self.lines.join("\n") + "\n")
            .expect("write JSONL conform trace");

        let mut last_code = -1;
        let mut last_out = String::new();
        for attempt in 0..2 {
            let mut cmd = Command::new("npx");
            cmd.current_dir(&dir)
                .arg("-y")
                .arg("everystate")
                .arg("conform")
                .args(extra_args)
                .arg("-trace")
                .arg(&trace_path)
                .arg("-config")
                .arg(cfg_file)
                .arg(spec_tla);
            let output = cmd.output().expect("spawn npx -y everystate conform");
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
        let (code, out) = self.run_conform(spec_tla, cfg_file, &[]);
        assert_eq!(
            code,
            0,
            "everystate conform failed for {spec_tla} ({cfg_file}):\ntrace:\n{}\n{out}",
            self.lines.join("\n")
        );
    }

    fn assert_rejected(&self, spec_tla: &str, cfg_file: &str) {
        let (code, out) = self.run_conform(spec_tla, cfg_file, &[]);
        assert!(
            code == 20 || code == 12,
            "expected everystate conform to reject broken trace (exit 20/12), got {code}:\n{out}"
        );
    }
}

/// Accept a WebSocket TCP connection echoing the requested `Sec-WebSocket-Protocol`.
#[allow(clippy::result_large_err)]
async fn accept_ws_with_subprotocol(
    stream: tokio::net::TcpStream,
    expected_proto: &'static str,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    tokio_tungstenite::accept_hdr_async(stream, move |req: &WsReq, mut resp: WsResp| {
        if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol")
            && proto.to_str().ok() == Some(expected_proto)
        {
            resp.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(expected_proto),
            );
        }
        Ok(resp)
    })
    .await
    .expect("accept WS with subprotocol")
}

fn make_welcome_frame(token: [u8; 16], ttl_ms: u32, nonce: u64) -> Vec<u8> {
    let mut raw = vec![0u8; 32];
    raw[0] = 0x81;
    raw[1..17].copy_from_slice(&token);
    raw[20..24].copy_from_slice(&ttl_ms.to_le_bytes());
    raw[24..32].copy_from_slice(&nonce.to_le_bytes());
    raw
}

// ============================================================================
// 1. ControlReconnect.tla — Conformance & Reconnect Bug-Fix Verification
// ============================================================================

#[tokio::test]
async fn conform_control_reconnect_preserves_token_resets_revisions_and_shuts_down() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let observed_tokens: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let tokens_srv = Arc::clone(&observed_tokens);
    let attempt1_accepted = Arc::new(tokio::sync::Notify::new());
    let attempt1_accepted_srv = Arc::clone(&attempt1_accepted);
    let attempt1_failed = Arc::new(tokio::sync::Notify::new());
    let attempt1_failed_srv = Arc::clone(&attempt1_failed);
    let attempt2_accepted = Arc::new(tokio::sync::Notify::new());
    let attempt2_accepted_srv = Arc::clone(&attempt2_accepted);

    let server = tokio::spawn(async move {
        // Conn 1: initial connect, issue token "tok-epoch-1", then drop abruptly.
        let (tcp1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_ws_with_subprotocol(tcp1, CONTROL_SUBPROTOCOL).await;
        let hello1 = ws1.next().await.unwrap().unwrap();
        let h1: Value = serde_json::from_str(hello1.to_text().unwrap()).unwrap();
        tokens_srv.lock().unwrap().push(
            h1.get("reconnect_token")
                .and_then(Value::as_str)
                .map(String::from),
        );
        ws1.send(Message::Text(
            json!({
                "type": "welcome",
                "protocol": "rex.control.v1",
                "limits": { "max_message_bytes": 1048576 },
                "carriers": [],
                "client": {
                    "id": "client:e1",
                    "reconnect_token": "tok-epoch-1",
                    "resumed": false
                },
                "features": [],
                "api_revision": 24,
                "api_server_revision": 24,
                "api_min_revision": 0
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // Wait for r1 RPC on epoch 1, reply with seq=1, then simulate disconnect.
        let req1 = ws1.next().await.unwrap().unwrap();
        let r1_json: Value = serde_json::from_str(req1.to_text().unwrap()).unwrap();
        let r1_id = r1_json["id"].as_str().unwrap().to_string();
        ws1.send(Message::Text(
            json!({ "type": "response", "id": r1_id, "seq": 1, "payload": { "ok": true } })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        drop(ws1);

        // Reconnect attempt 1: read hello (MUST carry "tok-epoch-1") then close with transient
        // 1013 TryAgainLater during handshake -> client MUST preserve reconnect_token!
        let (tcp2, _) = listener.accept().await.unwrap();
        attempt1_accepted_srv.notify_one();
        let mut ws2 = accept_ws_with_subprotocol(tcp2, CONTROL_SUBPROTOCOL).await;
        let hello2 = ws2.next().await.unwrap().unwrap();
        let h2: Value = serde_json::from_str(hello2.to_text().unwrap()).unwrap();
        tokens_srv.lock().unwrap().push(
            h2.get("reconnect_token")
                .and_then(Value::as_str)
                .map(String::from),
        );
        let _ = ws2
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Again,
                reason: "server restarting".into(),
            })))
            .await;
        drop(ws2);
        attempt1_failed_srv.notify_one();

        // Reconnect attempt 2: read hello (MUST STILL carry "tok-epoch-1"!), reply with
        // resumed=false simulating server restart (generation 2, revision reset to 1).
        let (tcp3, _) = listener.accept().await.unwrap();
        attempt2_accepted_srv.notify_one();
        let mut ws3 = accept_ws_with_subprotocol(tcp3, CONTROL_SUBPROTOCOL).await;
        let hello3 = ws3.next().await.unwrap().unwrap();
        let h3: Value = serde_json::from_str(hello3.to_text().unwrap()).unwrap();
        tokens_srv.lock().unwrap().push(
            h3.get("reconnect_token")
                .and_then(Value::as_str)
                .map(String::from),
        );
        ws3.send(Message::Text(
            json!({
                "type": "welcome",
                "protocol": "rex.control.v1",
                "limits": { "max_message_bytes": 1048576 },
                "carriers": [],
                "client": {
                    "id": "client:e2",
                    "reconnect_token": "tok-epoch-2",
                    "resumed": false
                },
                "features": [],
                "api_revision": 24,
                "api_server_revision": 24,
                "api_min_revision": 0
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        // Wait for clean shutdown Close frame.
        while let Some(Ok(msg)) = ws3.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    });

    let mut cfg = ControlConfig::new(RexEndpoint::parse(&format!("http://{addr}")).unwrap());
    cfg.auto_reconnect = true;
    cfg.rpc_timeout = Duration::from_secs(2);
    cfg.reconnect_grace = Duration::from_secs(60);

    let (client, _welcome, mut events) = ControlClient::connect(cfg).await.unwrap();
    let mut status_rx = client.subscribe_status();
    client.record_view_revision("session:1", 2);
    assert!(!client.should_fetch_view("session:1", 1));

    // Initial Connected notification
    assert!(matches!(
        events.recv().await.unwrap(),
        ControlNotification::Connected { .. }
    ));

    let mut trace = TraceRecorder::new(json!({
        "actorState": "Connected",
        "epoch": 1,
        "recordedViewRev": 2,
        "hasToken": true
    }));

    // Execute r1 on epoch 1
    let res = client.call_raw("ping", Some(json!({}))).await.unwrap();
    assert_eq!(res.seq, 1);
    trace.record_with_params(
        "CallerEnqueueRpc",
        json!(["r1"]),
        json!({ "actorState": "Connected" }),
    );
    trace.record_with_params(
        "ActorSendRpc",
        json!(["r1"]),
        json!({ "actorState": "Connected" }),
    );
    trace.record_with_params(
        "ServerHandleRpc",
        json!(["r1"]),
        json!({ "actorState": "Connected" }),
    );
    trace.record_with_params(
        "ActorRecvResponse",
        json!(["r1"]),
        json!({ "actorState": "Connected" }),
    );

    // Observe disconnect -> Reconnecting
    let disc = events.recv().await.unwrap();
    assert!(matches!(
        disc,
        ControlNotification::Disconnected {
            will_reconnect: true,
            ..
        }
    ));
    assert!(matches!(
        client.status(),
        ConnectionStatus::Reconnecting { .. }
    ));
    // Verify fail-fast while reconnecting (no stale queuing across reconnect!)
    let err_while_reconn = client.call_raw("stale.op", Some(json!({}))).await;
    assert!(matches!(
        err_while_reconn,
        Err(crate::ProtoError::Closed(_))
    ));

    trace.record(
        "ActorDisconnect",
        json!({ "actorState": "ReconnectingBackoff", "epoch": 1 }),
    );
    trace.record_with_params(
        "CallerEnqueueRpc",
        json!(["r2"]),
        json!({ "actorState": "ReconnectingBackoff" }),
    );

    // Observe REAL attempt 1 dial & transient 1013 close before recording each step!
    tokio::time::timeout(Duration::from_secs(3), attempt1_accepted.notified())
        .await
        .expect("reconnect attempt 1 dialed");
    trace.record(
        "ReconnectDialStart",
        json!({ "actorState": "ReconnectingDialing" }),
    );
    tokio::time::timeout(Duration::from_secs(3), attempt1_failed.notified())
        .await
        .expect("reconnect attempt 1 failed transiently");
    // Wait until status_rx reflects Reconnecting with attempt >= 1 (after attempt 1 failure).
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                *status_rx.borrow(),
                ConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1
            ) {
                break;
            }
            if status_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .expect("observed Reconnecting status after transient error");
    trace.record(
        "ReconnectHandshakeTransientErr",
        json!({ "actorState": "ReconnectingBackoff", "hasToken": true }),
    );
    trace.record(
        "ServerRestart",
        json!({ "serverGeneration": 2, "serverViewRev": 1 }),
    );

    // Observe REAL attempt 2 dial -> Connected(epoch=2)
    tokio::time::timeout(Duration::from_secs(3), attempt2_accepted.notified())
        .await
        .expect("reconnect attempt 2 dialed");
    trace.record(
        "ReconnectDialStart",
        json!({ "actorState": "ReconnectingDialing" }),
    );

    // Wait for epoch 2 Connected notification
    let reconn = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("reconnect within 5s")
        .unwrap();
    assert!(matches!(
        reconn,
        ControlNotification::Connected { resumed: false, .. }
    ));
    assert!(matches!(
        client.status(),
        ConnectionStatus::Connected { epoch: 2, .. }
    ));

    // Verify `session_revisions` was cleared on unresumed reconnect -> rev 1 accepted!
    assert!(
        client.should_fetch_view("session:1", 1),
        "fresh view rev=1 MUST be fetched after unresumed reconnect"
    );
    client.record_view_revision("session:1", 1);

    trace.record(
        "ReconnectHandshakeOk",
        json!({ "actorState": "Connected", "epoch": 2, "recordedViewRev": 0 }),
    );
    trace.record(
        "ServerEmitViewChanged",
        json!({ "actorState": "Connected", "recordedViewRev": 1, "droppedFreshView": false }),
    );

    // Shutdown cleanly
    client.shutdown();
    trace.record(
        "CallerRequestShutdown",
        json!({ "shutdownRequested": true }),
    );

    let final_ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        final_ev,
        ControlNotification::Disconnected {
            will_reconnect: false,
            ..
        }
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(*status_rx.borrow(), ConnectionStatus::Closed { .. }) {
            if status_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .expect("observed Closed status");
    assert!(matches!(client.status(), ConnectionStatus::Closed { .. }));
    trace.record("ActorHandleShutdown", json!({ "actorState": "Closed" }));

    server.await.unwrap();

    // Confirm transient 1013 close did NOT wipe reconnect_token on attempt 2!
    let toks = observed_tokens.lock().unwrap().clone();
    assert_eq!(
        toks,
        vec![
            None,
            Some("tok-epoch-1".to_string()),
            Some("tok-epoch-1".to_string()),
        ],
        "reconnect_token must survive transient 1013/transport/timeout errors within grace"
    );

    // Verify trace conforms to ControlReconnect.tla (Fixed.cfg)!
    trace.assert_conforms("ControlReconnect.tla", "ControlReconnect_Fixed.cfg");

    // Negative conform check ("See it fail"): a broken trace where recordedViewRev stays 2
    // after unresumed reconnect must be rejected by everystate conform!
    let mut bad_trace = TraceRecorder::new(json!({
        "actorState": "Connected",
        "epoch": 1,
        "recordedViewRev": 2
    }));
    bad_trace.record(
        "ActorDisconnect",
        json!({ "actorState": "ReconnectingBackoff" }),
    );
    bad_trace.record("ServerRestart", json!({ "serverGeneration": 2 }));
    bad_trace.record(
        "ReconnectDialStart",
        json!({ "actorState": "ReconnectingDialing" }),
    );
    bad_trace.record(
        "ReconnectHandshakeOk",
        json!({ "actorState": "Connected", "epoch": 2, "recordedViewRev": 2 }),
    );
    bad_trace.assert_rejected("ControlReconnect.tla", "ControlReconnect_Fixed.cfg");
}

#[tokio::test]
async fn control_shutdown_interrupts_inflight_reconnecting_dial_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let dial_stalled = Arc::new(tokio::sync::Notify::new());
    let dial_stalled_srv = Arc::clone(&dial_stalled);
    let release_srv = Arc::new(tokio::sync::Notify::new());
    let release_srv_task = Arc::clone(&release_srv);

    let server = tokio::spawn(async move {
        // Conn 1: welcome then disconnect immediately.
        let (tcp1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_ws_with_subprotocol(tcp1, CONTROL_SUBPROTOCOL).await;
        let _hello1 = ws1.next().await.unwrap().unwrap();
        ws1.send(Message::Text(
            json!({
                "type": "welcome",
                "protocol": "rex.control.v1",
                "limits": { "max_message_bytes": 1048576 },
                "carriers": [],
                "client": { "id": "client:shut", "reconnect_token": "tok-shut", "resumed": false },
                "features": [],
                "api_revision": 24,
                "api_server_revision": 24,
                "api_min_revision": 0
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(ws1);

        // Reconnect attempt 1: accept WS & read hello, then STALL (never send welcome!) so
        // actor sits inside `ReconnectingDialing` racing `perform_control_handshake` vs `shutdown_rx`.
        let (tcp2, _) = listener.accept().await.unwrap();
        let mut ws2 = accept_ws_with_subprotocol(tcp2, CONTROL_SUBPROTOCOL).await;
        let _hello2 = ws2.next().await.unwrap().unwrap();
        dial_stalled_srv.notify_one();
        release_srv_task.notified().await;
        drop(ws2);
    });

    let mut cfg = ControlConfig::new(RexEndpoint::parse(&format!("http://{addr}")).unwrap());
    cfg.auto_reconnect = true;
    let (client, _, mut events) = ControlClient::connect(cfg).await.unwrap();
    assert!(matches!(
        events.recv().await.unwrap(),
        ControlNotification::Connected { .. }
    ));

    let mut trace = TraceRecorder::new(json!({
        "actorState": "Connected",
        "epoch": 1,
        "shutdownRequested": false
    }));

    assert!(matches!(
        events.recv().await.unwrap(),
        ControlNotification::Disconnected {
            will_reconnect: true,
            ..
        }
    ));
    trace.record(
        "ActorDisconnect",
        json!({ "actorState": "ReconnectingBackoff" }),
    );

    // Wait until actor is actively stalled inside ReconnectingDialing handshake!
    tokio::time::timeout(Duration::from_secs(3), dial_stalled.notified())
        .await
        .expect("reconnect dial entered stalled handshake");
    trace.record(
        "ReconnectDialStart",
        json!({ "actorState": "ReconnectingDialing" }),
    );

    // Call shutdown(): MUST interrupt ReconnectingDialing well below the 5s HANDSHAKE_TIMEOUT!
    let t0 = tokio::time::Instant::now();
    client.shutdown();
    trace.record(
        "CallerRequestShutdown",
        json!({ "shutdownRequested": true }),
    );

    let ev = tokio::time::timeout(Duration::from_millis(500), events.recv())
        .await
        .expect("shutdown must interrupt in-flight ReconnectingDialing within 500ms")
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "shutdown took {:?} (expected < 500ms)",
        t0.elapsed()
    );
    assert!(matches!(
        ev,
        ControlNotification::Disconnected {
            will_reconnect: false,
            ..
        }
    ));
    assert!(matches!(client.status(), ConnectionStatus::Closed { .. }));
    trace.record("ActorHandleShutdown", json!({ "actorState": "Closed" }));
    trace.assert_conforms("ControlReconnect.tla", "ControlReconnect_Fixed.cfg");

    release_srv.notify_one();
    server.await.unwrap();
}

// ============================================================================
// 2. DataStreamLifecycle.tla — Conformance & TerminalDataStream Bug Fixes
// ============================================================================

#[tokio::test]
async fn conform_data_stream_lifecycle_resume_reopen_and_permanent_block_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ticket_bytes = [0x42u8; 16];
    let ticket_str = encode_ticket_16(&ticket_bytes);
    let token1 = [0x11u8; 16];
    let token2 = [0x22u8; 16];

    let server = tokio::spawn(async move {
        // 1. Initial HELLO connection: send 1 byte, then drop transiently.
        let (tcp1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_ws_with_subprotocol(tcp1, DATA_TERMINAL_SUBPROTOCOL).await;
        let hello = ws1.next().await.unwrap().unwrap();
        assert_eq!(hello.into_data()[0], 0x01);
        ws1.send(Message::Binary(
            make_welcome_frame(token1, 60_000, 1001).into(),
        ))
        .await
        .unwrap();
        ws1.send(Message::Binary(Bytes::from_static(b"A")))
            .await
            .unwrap();
        // Close with 1001 keepalive timeout
        ws1.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: "keepalive timeout".into(),
        })))
        .await
        .unwrap();
        drop(ws1);

        // 2. RESUME connection: assert client sent RESUME with token1 & bytes_received == 1!
        let (tcp2, _) = listener.accept().await.unwrap();
        let mut ws2 = accept_ws_with_subprotocol(tcp2, DATA_TERMINAL_SUBPROTOCOL).await;
        let resume = ws2.next().await.unwrap().unwrap().into_data();
        assert_eq!(resume[0], 0x02);
        assert_eq!(&resume[1..17], &token1);
        assert_eq!(u64::from_le_bytes(resume[17..25].try_into().unwrap()), 1);
        // Reply WELCOME keeping channel_nonce = 1001
        ws2.send(Message::Binary(
            make_welcome_frame(token2, 60_000, 1001).into(),
        ))
        .await
        .unwrap();
        // Send 1 more byte, then 4000 block closed!
        ws2.send(Message::Binary(Bytes::from_static(b"B")))
            .await
            .unwrap();
        ws2.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Library(4000),
            reason: "block closed".into(),
        })))
        .await
        .unwrap();
    });

    let ep = RexEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut stream =
        TerminalDataStream::connect_with_ticket(ep, "s1", "b1", "terminal", &ticket_str)
            .await
            .unwrap();
    assert_eq!(stream.phase(), TerminalStreamPhase::Live);
    assert_eq!(stream.channel_nonce(), 1001);

    let mut trace = TraceRecorder::new(json!({
        "clientPhase": "Live",
        "clientBytes": 0,
        "framerNonce": 1
    }));

    // Read 1 byte
    let c1 = stream.next_chunk().await.unwrap();
    assert!(matches!(c1, TerminalStreamChunk::Bytes(ref b) if b.as_ref() == b"A"));
    assert_eq!(stream.bytes_received(), 1);
    trace.record(
        "ServerSendBytes",
        json!({ "clientPhase": "Live", "clientBytes": 1 }),
    );

    // Observe transient 1001 -> DisconnectedCanResume (old ws dropped immediately!)
    let c2 = stream.next_chunk().await.unwrap();
    assert!(matches!(
        c2,
        TerminalStreamChunk::Closed(DataCloseAction::Resume { .. })
    ));
    assert_eq!(stream.phase(), TerminalStreamPhase::DisconnectedCanResume);
    trace.record(
        "ServerDropTransientHalfOpen",
        json!({ "clientPhase": "Disconnected", "oldWsStillOpenOnServer": false }),
    );

    // Seamless resume
    trace.record("ClientStartRecovery", json!({ "clientPhase": "Resuming" }));
    let resumed_welcome = stream.resume().await.unwrap();
    assert_eq!(resumed_welcome.channel_nonce, 1001);
    assert_eq!(stream.phase(), TerminalStreamPhase::Live);
    trace.record(
        "ServerHandleResumeOkSameNonce",
        json!({ "clientPhase": "Live", "clientBytes": 1, "framerNonce": 1 }),
    );

    // Read 2nd byte
    let c3 = stream.next_chunk().await.unwrap();
    assert!(matches!(c3, TerminalStreamChunk::Bytes(ref b) if b.as_ref() == b"B"));
    assert_eq!(stream.bytes_received(), 2);
    trace.record(
        "ServerSendBytes",
        json!({ "clientPhase": "Live", "clientBytes": 2 }),
    );

    // Observe permanent 4000 BlockClosed -> Closed(BlockClosed)
    let c4 = stream.next_chunk().await.unwrap();
    assert!(matches!(
        c4,
        TerminalStreamChunk::Closed(DataCloseAction::BlockClosed)
    ));
    assert_eq!(
        stream.phase(),
        TerminalStreamPhase::Closed(TerminalCloseReason::BlockClosed)
    );
    trace.record(
        "ServerCloseBlockClosed",
        json!({ "clientPhase": "Closed", "lastCloseAction": "BlockClosed" }),
    );

    // Polling next_chunk() again MUST keep returning BlockClosed (NEVER turn into Resume!)
    let c5 = stream.next_chunk().await.unwrap();
    assert!(matches!(
        c5,
        TerminalStreamChunk::Closed(DataCloseAction::BlockClosed)
    ));
    // Calling resume() on a permanently closed stream MUST fail!
    assert!(matches!(
        stream.resume().await,
        Err(crate::ProtoError::Closed(_))
    ));

    server.await.unwrap();
    trace.assert_conforms("DataStreamLifecycle.tla", "DataStreamLifecycle_Fixed.cfg");

    // Negative conform check: attempting ClientStartRecovery -> Resuming after 1013 overflow
    // violates FixRespectCloseAction and MUST be rejected by DataStreamLifecycle_Fixed.cfg!
    let mut bad_trace = TraceRecorder::new(json!({
        "clientPhase": "Live",
        "clientBytes": 0,
        "framerNonce": 1
    }));
    bad_trace.record(
        "ServerCloseOverflow",
        json!({ "clientPhase": "Disconnected", "lastCloseAction": "ReconnectFreshSnapshot" }),
    );
    bad_trace.record("ClientStartRecovery", json!({ "clientPhase": "Resuming" }));
    bad_trace.assert_rejected("DataStreamLifecycle.tla", "DataStreamLifecycle_Fixed.cfg");
}

#[tokio::test]
async fn data_stream_recover_or_reopen_skips_resume_on_1013_overflow() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ticket1 = encode_ticket_16(&[0x51u8; 16]);
    let ticket2 = encode_ticket_16(&[0x52u8; 16]);
    let ticket2_srv = ticket2.clone();
    let observed_data_opcodes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let opcodes_srv = Arc::clone(&observed_data_opcodes);

    let server = tokio::spawn(async move {
        // 1. Control WS (will handle `session.attach` / `terminal.stream_open` on reopen)
        let (tcp_ctrl, _) = listener.accept().await.unwrap();
        let mut ws_ctrl = accept_ws_with_subprotocol(tcp_ctrl, CONTROL_SUBPROTOCOL).await;
        let _hello_ctrl = ws_ctrl.next().await.unwrap().unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "welcome",
                    "protocol": "rex.control.v1",
                    "limits": { "max_message_bytes": 1048576 },
                    "carriers": [],
                    "client": { "id": "client:ds1013", "resumed": false },
                    "features": [],
                    "api_revision": 24,
                    "api_server_revision": 24,
                    "api_min_revision": 0
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        // 2. Data WS 1: HELLO -> WELCOME(nonce=100) -> Close(1013 overflow)
        let (tcp_d1, _) = listener.accept().await.unwrap();
        let mut ws_d1 = accept_ws_with_subprotocol(tcp_d1, DATA_TERMINAL_SUBPROTOCOL).await;
        let h1 = ws_d1.next().await.unwrap().unwrap().into_data();
        opcodes_srv.lock().unwrap().push(h1[0]);
        ws_d1
            .send(Message::Binary(
                make_welcome_frame([0x31u8; 16], 60_000, 100).into(),
            ))
            .await
            .unwrap();
        ws_d1
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Again,
                reason: "overflow".into(),
            })))
            .await
            .unwrap();
        drop(ws_d1);

        // 3. Control RPC for fresh stream ticket (`block.call` -> `terminal.stream_open`)
        let req_text = ws_ctrl.next().await.unwrap().unwrap();
        let req_json: Value = serde_json::from_str(req_text.to_text().unwrap()).unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "response",
                    "id": req_json["id"],
                    "seq": 1,
                    "payload": {
                        "ticket": ticket2_srv,
                        "expires_in_ms": 30000
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        // 4. Data WS 2: MUST receive fresh HELLO (0x01), NEVER RESUME (0x02)!
        let (tcp_d2, _) = listener.accept().await.unwrap();
        let mut ws_d2 = accept_ws_with_subprotocol(tcp_d2, DATA_TERMINAL_SUBPROTOCOL).await;
        let h2 = ws_d2.next().await.unwrap().unwrap().into_data();
        opcodes_srv.lock().unwrap().push(h2[0]);
        ws_d2
            .send(Message::Binary(
                make_welcome_frame([0x32u8; 16], 60_000, 200).into(),
            ))
            .await
            .unwrap();
    });

    let ep = RexEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut cfg = ControlConfig::new(ep.clone());
    cfg.auto_reconnect = false;
    let (control, _, _) = ControlClient::connect(cfg).await.unwrap();

    let mut stream = TerminalDataStream::connect_with_ticket(ep, "s1", "b1", "terminal", &ticket1)
        .await
        .unwrap();
    assert_eq!(stream.channel_nonce(), 100);

    let mut trace = TraceRecorder::new(json!({
        "clientPhase": "Live",
        "clientBytes": 0,
        "framerNonce": 1
    }));

    let closed = stream.next_chunk().await.unwrap();
    assert!(matches!(
        closed,
        TerminalStreamChunk::Closed(DataCloseAction::ReconnectFreshSnapshot)
    ));
    assert_eq!(stream.phase(), TerminalStreamPhase::DisconnectedNeedsReopen);
    trace.record(
        "ServerCloseOverflow",
        json!({ "clientPhase": "Disconnected", "lastCloseAction": "ReconnectFreshSnapshot" }),
    );

    trace.record("ClientStartRecovery", json!({ "clientPhase": "Reopening" }));
    let outcome = stream.recover_or_reopen(&control).await.unwrap();
    assert!(
        matches!(
            outcome,
            crate::data_stream::RecoveryOutcome::ReopenedFreshSnapshot { welcome }
                if welcome.channel_nonce == 200
        ),
        "1013 overflow MUST take fresh reopen path, got {outcome:?}"
    );
    assert_eq!(stream.phase(), TerminalStreamPhase::Live);
    assert_eq!(stream.channel_nonce(), 200);
    trace.record(
        "ServerHandleFreshReopen",
        json!({ "clientPhase": "Live", "clientBytes": 0, "framerNonce": 2 }),
    );

    control.shutdown();
    server.await.unwrap();

    assert_eq!(
        *observed_data_opcodes.lock().unwrap(),
        vec![0x01, 0x01],
        "recover_or_reopen on 1013 must send fresh HELLO (0x01) and NEVER waste a RESUME (0x02)"
    );
    trace.assert_conforms("DataStreamLifecycle.tla", "DataStreamLifecycle_Fixed.cfg");
}

#[tokio::test]
async fn terminal_stream_resume_rejects_unexpected_channel_nonce_rotation() {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let client_ws =
        tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let _server_ws =
        tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_ws_with_subprotocol(tcp, DATA_TERMINAL_SUBPROTOCOL).await;
        let _resume = ws.next().await.unwrap().unwrap();
        // Buggy server rotates nonce from 1001 -> 9999 during RESUME!
        ws.send(Message::Binary(
            make_welcome_frame([9u8; 16], 60_000, 9999).into(),
        ))
        .await
        .unwrap();
    });

    let ep = RexEndpoint::parse(&format!("http://{addr}")).unwrap();
    let mut stream = TerminalDataStream::from_raw_for_test(
        ep,
        "s1",
        "b1",
        RexWsStream::from_duplex(client_ws),
        DataWelcome {
            reconnect_token: DataReconnectToken::from_bytes([1u8; 16]),
            resume_ttl_ms: 60_000,
            channel_nonce: 1001,
        },
    );
    let err = stream.resume().await.unwrap_err();
    assert!(
        matches!(err, crate::ProtoError::Protocol(_)),
        "expected Protocol error on rotated nonce during RESUME, got {err:?}"
    );
    srv.await.unwrap();
}

// ============================================================================
// 3. RexApcFramer.tla — Conformance & `ESC ESC \` Bug Fix Verification
// ============================================================================

#[test]
fn conform_rex_apc_framer_handles_esc_esc_backslash_and_kitty_graphics() {
    let nonce = 77_u64;
    let mut framer = RexApcFramer::new(nonce);
    let mut trace = TraceRecorder::new(json!({
        "framerState": "Ground",
        "prefixLen": 0,
        "vtSwallowedAfterSt": false
    }));

    // Feed `ESC`, `_`, `rex1;`, `ESC`, `ESC`, `\`, `TXT` byte-by-byte!
    // Before our fix, the second `ESC` in `InPayloadEsc` dropped back to `InPayload`,
    // missing `ESC \` and swallowing `"HELLO"`!
    assert!(framer.feed(b"\x1b").is_empty());
    trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "MatchingPrefix", "prefixLen": 1 }),
    );

    assert!(framer.feed(b"_").is_empty());
    trace.record_with_params(
        "FeedToken",
        json!(["UND"]),
        json!({ "framerState": "MatchingPrefix", "prefixLen": 2 }),
    );

    assert!(framer.feed(b"rex1;").is_empty());
    trace.record_with_params(
        "FeedToken",
        json!(["REX1"]),
        json!({ "framerState": "InPayload", "prefixLen": 0 }),
    );

    assert!(framer.feed(b"\x1b").is_empty());
    trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "InPayloadEsc" }),
    );

    assert!(framer.feed(b"\x1b").is_empty());
    trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "InPayloadEsc" }),
    );

    let after_st = framer.feed(b"\\");
    assert!(after_st.is_empty()); // malformed payload rejected cleanly, returned to Ground
    trace.record_with_params(
        "FeedToken",
        json!(["BSLASH"]),
        json!({ "framerState": "Ground" }),
    );

    let after_vt = framer.feed(b"HELLO");
    assert_eq!(
        after_vt,
        vec![FramedChunk::VtBytes(Bytes::from_static(b"HELLO"))]
    );
    trace.record_with_params(
        "FeedToken",
        json!(["TXT"]),
        json!({ "framerState": "Ground", "vtSwallowedAfterSt": false }),
    );

    assert!(framer.finish().is_empty());
    trace.record("FinishEof", json!({ "framerState": "Finished" }));

    trace.assert_conforms("RexApcFramer.tla", "RexApcFramer_Fixed.cfg");

    // Verify oversized APC discards cleanly up to `ESC \` and resumes VT output!
    let mut big_framer = RexApcFramer::new(nonce);
    let mut oversized = Vec::with_capacity(1024 * 1024 + 64);
    oversized.extend_from_slice(b"\x1b_rex1;");
    oversized.resize(1024 * 1024 + 32, b'X');
    oversized.extend_from_slice(b"\x1b\\VISIBLE");
    let chunks = big_framer.feed(&oversized);
    assert_eq!(
        chunks,
        vec![FramedChunk::VtBytes(Bytes::from_static(b"VISIBLE"))]
    );
    assert_eq!(big_framer.spoofed_apc_count(), 1);

    // Negative conform check ("See it fail"): old bug where second ESC in InPayloadEsc drops
    // back to InPayload MUST be rejected by RexApcFramer_Fixed.cfg!
    let mut bad_trace = TraceRecorder::new(json!({
        "framerState": "Ground",
        "prefixLen": 0,
        "vtSwallowedAfterSt": false
    }));
    bad_trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "MatchingPrefix", "prefixLen": 1 }),
    );
    bad_trace.record_with_params(
        "FeedToken",
        json!(["UND"]),
        json!({ "framerState": "MatchingPrefix", "prefixLen": 2 }),
    );
    bad_trace.record_with_params(
        "FeedToken",
        json!(["REX1"]),
        json!({ "framerState": "InPayload", "prefixLen": 0 }),
    );
    bad_trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "InPayloadEsc" }),
    );
    bad_trace.record_with_params(
        "FeedToken",
        json!(["ESC"]),
        json!({ "framerState": "InPayload" }),
    );
    bad_trace.assert_rejected("RexApcFramer.tla", "RexApcFramer_Fixed.cfg");
}

// ============================================================================
// 4. FileTransfer.tla — Conformance, Cache Poisoning Fix & Strict Upload Ack
// ============================================================================

#[tokio::test]
async fn conform_file_transfer_prevents_cache_poisoning_and_false_upload_success() {
    // 4A. Abrupt WS drop mid-download MUST reject, remove .part, and NEVER poison cache!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let dl_ticket = encode_ticket_16(&[0xAB; 16]);
    let dl_ticket_srv = dl_ticket.clone();

    let ul_growth_close_code: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
    let ul_growth_close_srv = Arc::clone(&ul_growth_close_code);
    let ul_growth_path =
        std::env::temp_dir().join(format!("omarex-ul-grow-{}.txt", Uuid::new_v4()));
    let ul_growth_path_srv = ul_growth_path.clone();

    let server = tokio::spawn(async move {
        // Control WS
        let (tcp_ctrl, _) = listener.accept().await.unwrap();
        let mut ws_ctrl = accept_ws_with_subprotocol(tcp_ctrl, CONTROL_SUBPROTOCOL).await;
        let _hello = ws_ctrl.next().await.unwrap().unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "welcome",
                    "protocol": "rex.control.v1",
                    "limits": { "max_message_bytes": 1048576 },
                    "carriers": [],
                    "client": { "id": "client:xfer", "resumed": false },
                    "features": [],
                    "api_revision": 24,
                    "api_server_revision": 24,
                    "api_min_revision": 0
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        // Request 1: download_begin (abrupt drop after 1 of 2 chunks)
        let req1: Value =
            serde_json::from_str(ws_ctrl.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "response",
                    "id": req1["id"],
                    "seq": 1,
                    "payload": {
                        "ticket": dl_ticket_srv,
                        "expires_in_ms": 30000,
                        "not_modified": false,
                        "path": "/remote/file.bin",
                        "name": "file.bin",
                        "size": 10,
                        "modified_at": "2026-11-29T00:00:00Z",
                        "version": "v1-abc"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        // Data WS 1: send HELLO/WELCOME + ONLY 5 bytes, then abrupt TCP drop (no Close 1000)!
        let (tcp_d1, _) = listener.accept().await.unwrap();
        let mut ws_d1 = accept_ws_with_subprotocol(tcp_d1, DATA_BYTES_SUBPROTOCOL).await;
        let _hello_d1 = ws_d1.next().await.unwrap().unwrap();
        ws_d1
            .send(Message::Binary(
                make_welcome_frame([1u8; 16], 60_000, 500).into(),
            ))
            .await
            .unwrap();
        ws_d1
            .send(Message::Binary(Bytes::from_static(b"12345")))
            .await
            .unwrap();
        drop(ws_d1);

        // Request 2: upload_begin -> abrupt drop after half_close (MUST return Err, NOT Ok!)
        let ul_ticket = encode_ticket_16(&[0xCD; 16]);
        let req2: Value =
            serde_json::from_str(ws_ctrl.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "response",
                    "id": req2["id"],
                    "seq": 2,
                    "payload": { "ticket": ul_ticket, "expires_in_ms": 30000 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        let (tcp_d2, _) = listener.accept().await.unwrap();
        let mut ws_d2 = accept_ws_with_subprotocol(tcp_d2, DATA_BYTES_SUBPROTOCOL).await;
        let _hello_d2 = ws_d2.next().await.unwrap().unwrap();
        ws_d2
            .send(Message::Binary(
                make_welcome_frame([2u8; 16], 60_000, 501).into(),
            ))
            .await
            .unwrap();
        let chunk1 = ws_d2.next().await.unwrap().unwrap().into_data();
        let chunk2 = ws_d2.next().await.unwrap().unwrap().into_data();
        assert_eq!(chunk1.len() + chunk2.len(), 70 * 1024);
        let half = ws_d2.next().await.unwrap().unwrap();
        assert_eq!(half, Message::Binary(Bytes::new()));
        // Server crashes BEFORE sending Close(1000)!
        drop(ws_d2);

        // Request 3: clean download_begin (all 10 bytes + clean 0-byte EOF)
        let dl_ok_ticket = encode_ticket_16(&[0xEF; 16]);
        let req3: Value =
            serde_json::from_str(ws_ctrl.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "response",
                    "id": req3["id"],
                    "seq": 3,
                    "payload": {
                        "ticket": dl_ok_ticket,
                        "expires_in_ms": 30000,
                        "not_modified": false,
                        "path": "/remote/file.bin",
                        "name": "file.bin",
                        "size": 10,
                        "modified_at": "2026-11-29T00:00:00Z",
                        "version": "v1-abc"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        let (tcp_d3, _) = listener.accept().await.unwrap();
        let mut ws_d3 = accept_ws_with_subprotocol(tcp_d3, DATA_BYTES_SUBPROTOCOL).await;
        let _hello_d3 = ws_d3.next().await.unwrap().unwrap();
        ws_d3
            .send(Message::Binary(
                make_welcome_frame([3u8; 16], 60_000, 502).into(),
            ))
            .await
            .unwrap();
        ws_d3
            .send(Message::Binary(Bytes::from_static(b"12345")))
            .await
            .unwrap();
        ws_d3
            .send(Message::Binary(Bytes::from_static(b"67890")))
            .await
            .unwrap();
        ws_d3.send(Message::Binary(Bytes::new())).await.unwrap();
        ws_d3
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            })))
            .await
            .unwrap();

        // Request 4: upload_begin where local file grows mid-upload -> client MUST abort with
        // non-1000 Close(1011 Error), NEVER Close(1000 Normal)!
        let ul_grow_ticket = encode_ticket_16(&[0xEE; 16]);
        let req4: Value =
            serde_json::from_str(ws_ctrl.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap();
        // Grow local file AFTER upload_file read metadata & sent upload_begin, BEFORE data stream reads!
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&ul_growth_path_srv)
            .unwrap();
        std::io::Write::write_all(&mut f, b"-EXTRA-APPENDED").unwrap();
        ws_ctrl
            .send(Message::Text(
                json!({
                    "type": "response",
                    "id": req4["id"],
                    "seq": 4,
                    "payload": { "ticket": ul_grow_ticket, "expires_in_ms": 30000 }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        let (tcp_d4, _) = listener.accept().await.unwrap();
        let mut ws_d4 = accept_ws_with_subprotocol(tcp_d4, DATA_BYTES_SUBPROTOCOL).await;
        let _hello_d4 = ws_d4.next().await.unwrap().unwrap();
        ws_d4
            .send(Message::Binary(
                make_welcome_frame([4u8; 16], 60_000, 503).into(),
            ))
            .await
            .unwrap();
        while let Some(Ok(msg)) = ws_d4.next().await {
            if let Message::Close(Some(cf)) = msg {
                *ul_growth_close_srv.lock().unwrap() = Some(u16::from(cf.code));
                break;
            }
        }
    });

    let mut cfg = ControlConfig::new(RexEndpoint::parse(&format!("http://{addr}")).unwrap());
    cfg.auto_reconnect = false;
    let (client, _, _) = ControlClient::connect(cfg).await.unwrap();

    let cache_dir = std::env::temp_dir().join(format!("omarex-dl-conform-{}", Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&cache_dir);

    let has_part_file = |dir: &Path| -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".part"))
    };

    // 1. Abrupt drop mid-download: drive conform trace LIVE from on_progress + live .part check!
    let mut dl_abort_trace = TraceRecorder::new(json!({
        "mode": "Download",
        "dlState": "Init",
        "dlTempExists": false,
        "dlCachedBytes": -1
    }));
    let mut dl_abort_chunks = 0u64;
    let dl_err = download_file(
        &client,
        "s1",
        "b1",
        "/remote/file.bin",
        &cache_dir,
        None,
        DEFAULT_MAX_DOWNLOAD_BYTES,
        |prog| {
            let part_live = has_part_file(&cache_dir);
            assert!(part_live, ".part file must exist on disk while streaming");
            if dl_abort_chunks == 0 {
                dl_abort_trace.record(
                    "DlBeginStreaming",
                    json!({ "dlState": "Streaming", "dlTempExists": part_live }),
                );
            }
            dl_abort_chunks += 1;
            assert!(prog.bytes_transferred < prog.total_bytes);
            dl_abort_trace.record("DlStreamChunk", json!({ "dlClientRecv": dl_abort_chunks }));
        },
    )
    .await;
    assert!(
        dl_err.is_err(),
        "abrupt EOF mid-download MUST fail, got {dl_err:?}"
    );
    assert_eq!(dl_abort_chunks, 1);
    let remaining_entries: Vec<_> = std::fs::read_dir(&cache_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining_entries.is_empty(),
        "cache_dir must have zero .part or poisoned files after failed download, found {remaining_entries:?}"
    );
    dl_abort_trace.record(
        "DlServerAbruptDisconnect",
        json!({ "dlServerAbruptDrop": true }),
    );
    dl_abort_trace.record(
        "DlClientObserveAbruptDrop",
        json!({
            "dlState": "Aborted",
            "dlTempExists": has_part_file(&cache_dir),
            "dlCachedBytes": -1
        }),
    );
    dl_abort_trace.assert_conforms("FileTransfer.tla", "FileTransfer_Fixed.cfg");

    // 2. Abrupt drop during upload wait_for_server_close: record UlSendChunk LIVE via on_progress!
    let ul_file = cache_dir.join("upload.txt");
    // 2 chunks (TRANSFER_CHUNK_BYTES = 64 KiB -> 70 KiB produces 2 real progress callbacks!)
    std::fs::write(&ul_file, vec![b'U'; 70 * 1024]).unwrap();
    let mut ul_abort_trace = TraceRecorder::new(json!({
        "mode": "Upload",
        "ulState": "Init",
        "ulDiskSize": 2
    }));
    let mut ul_chunks_sent = 0u64;
    let ul_err = upload_file(&client, "s1", "b1", &ul_file, None, |_prog| {
        if ul_chunks_sent == 0 {
            ul_abort_trace.record(
                "UlReadMetadataAndBegin",
                json!({ "ulState": "MetaRead", "ulAnnouncedSize": 2 }),
            );
            ul_abort_trace.record("UlOpenStream", json!({ "ulState": "StreamOpen" }));
        }
        ul_chunks_sent += 1;
        ul_abort_trace.record("UlSendChunk", json!({ "ulSentBytes": ul_chunks_sent }));
    })
    .await;
    assert_eq!(ul_chunks_sent, 2);
    assert!(
        matches!(
            ul_err,
            Err(crate::ProtoError::Closed(_) | crate::ProtoError::Transport(_))
        ),
        "server crash after half_close MUST fail upload, got {ul_err:?}"
    );
    let _ = std::fs::remove_file(&ul_file);
    ul_abort_trace.record("UlSendHalfClose", json!({ "ulState": "HalfClosed" }));
    ul_abort_trace.record("UlServerCrashDrop", json!({ "ulServerAbruptDrop": true }));
    ul_abort_trace.record("UlWaitAbruptDrop", json!({ "ulState": "Aborted" }));
    ul_abort_trace.assert_conforms("FileTransfer.tla", "FileTransfer_Fixed.cfg");

    // 3. Clean download (exact size + clean 0-byte EOF): drive trace LIVE via on_progress!
    let mut dl_ok_trace = TraceRecorder::new(json!({
        "mode": "Download",
        "dlState": "Init",
        "dlTempExists": false,
        "dlCachedBytes": -1
    }));
    let mut dl_ok_chunks = 0u64;
    let dl_ok = download_file(
        &client,
        "s1",
        "b1",
        "/remote/file.bin",
        &cache_dir,
        None,
        DEFAULT_MAX_DOWNLOAD_BYTES,
        |_prog| {
            let part_live = has_part_file(&cache_dir);
            assert!(part_live);
            if dl_ok_chunks == 0 {
                dl_ok_trace.record(
                    "DlBeginStreaming",
                    json!({ "dlState": "Streaming", "dlTempExists": part_live }),
                );
            }
            dl_ok_chunks += 1;
            dl_ok_trace.record("DlStreamChunk", json!({ "dlClientRecv": dl_ok_chunks }));
        },
    )
    .await
    .unwrap();
    assert_eq!(dl_ok_chunks, 2);
    match dl_ok {
        DownloadResult::Downloaded {
            local_path,
            bytes_downloaded,
            ..
        } => {
            assert_eq!(bytes_downloaded, 10);
            assert_eq!(std::fs::read(&local_path).unwrap(), b"1234567890");
            assert!(!has_part_file(&cache_dir));
        }
        other => panic!("expected Downloaded, got {other:?}"),
    }
    dl_ok_trace.record("DlServerSendCleanEof", json!({ "dlServerCleanEof": true }));
    dl_ok_trace.record("DlClientObserveCleanEof", json!({ "dlState": "Flushed" }));
    dl_ok_trace.record(
        "DlRenameOk",
        json!({
            "dlState": "Committed",
            "dlTempExists": has_part_file(&cache_dir),
            "dlCachedBytes": dl_ok_chunks
        }),
    );
    dl_ok_trace.assert_conforms("FileTransfer.tla", "FileTransfer_Fixed.cfg");

    // 4. Aborted upload on concurrent local file growth MUST fail AND send Close(1011), NOT Close(1000)!
    std::fs::write(&ul_growth_path, b"initial").unwrap();
    let grow_err = upload_file(&client, "s1", "b1", &ul_growth_path, None, |_| {}).await;
    assert!(
        matches!(grow_err, Err(crate::ProtoError::Protocol(_))),
        "concurrent file growth during upload MUST fail with Protocol error, got {grow_err:?}"
    );
    let _ = std::fs::remove_file(&ul_growth_path);

    // Negative conform check: committing a truncated download after abrupt drop MUST be rejected!
    let mut bad_dl = TraceRecorder::new(json!({
        "mode": "Download",
        "dlState": "Init",
        "dlTempExists": false,
        "dlCachedBytes": -1
    }));
    bad_dl.record(
        "DlBeginStreaming",
        json!({ "dlState": "Streaming", "dlTempExists": true }),
    );
    bad_dl.record("DlStreamChunk", json!({ "dlClientRecv": 1 }));
    bad_dl.record(
        "DlServerAbruptDisconnect",
        json!({ "dlServerAbruptDrop": true }),
    );
    bad_dl.record(
        "DlClientObserveAbruptDrop",
        json!({ "dlState": "Committed", "dlTempExists": false, "dlCachedBytes": 1 }),
    );
    bad_dl.assert_rejected("FileTransfer.tla", "FileTransfer_Fixed.cfg");

    // Also verify UploadBatch validation rejects invalid bounds
    assert!(
        UploadBatch {
            batch_id: "b1".into(),
            index: 2,
            count: 2
        }
        .validate()
        .is_err()
    );
    assert!(
        UploadBatch {
            batch_id: "".into(),
            index: 0,
            count: 1
        }
        .validate()
        .is_err()
    );

    client.shutdown();
    server.await.unwrap();
    assert_eq!(
        *ul_growth_close_code.lock().unwrap(),
        Some(1011),
        "aborted upload MUST close with 1011 (Error), NEVER 1000 (Normal)"
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

// ============================================================================
// 5. BytesBridgeIo.tla — Conformance, Pre-Cancel Exit, No Ping Deadlock
// ============================================================================

#[tokio::test]
async fn conform_bytes_bridge_io_precancel_ping_and_abrupt_close() {
    let welcome = DataWelcome {
        reconnect_token: DataReconnectToken::from_bytes([7u8; 16]),
        resume_ttl_ms: 60_000,
        channel_nonce: 99,
    };

    // 5A. Pre-cancelled watch channel exits IMMEDIATELY (never hangs!)
    {
        let (ws_c_io, ws_s_io) = tokio::io::duplex(4096);
        let ws_c =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_c_io, Role::Client, None).await;
        let _ws_s =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_s_io, Role::Server, None).await;
        let stream = BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_c), welcome);
        let (local_peer, _test_peer) = tokio::io::duplex(4096);
        let (_tx, cancel_rx) = tokio::sync::watch::channel(true); // ALREADY TRUE!

        let mut trace = TraceRecorder::new(json!({
            "loopState": "PreLoop",
            "cancelVal": true
        }));
        let res = tokio::time::timeout(
            Duration::from_secs(1),
            stream.bridge_io(local_peer, cancel_rx),
        )
        .await
        .expect("pre-cancelled bridge_io MUST NOT hang");
        assert!(res.is_ok());
        trace.record(
            "EnterLoop",
            json!({ "loopState": "Exited", "outcome": "Ok" }),
        );
        trace.assert_conforms("BytesBridgeIo.tla", "BytesBridgeIo_Fixed.cfg");
    }

    // 5B. Abrupt WS EOF without Close(1000) returns Err(Closed), NOT Ok(())!
    {
        let (ws_c_io, ws_s_io) = tokio::io::duplex(4096);
        let ws_c =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_c_io, Role::Client, None).await;
        let ws_s =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_s_io, Role::Server, None).await;
        let stream = BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_c), welcome);
        let (local_peer, _test_peer) = tokio::io::duplex(4096);
        let (_tx, cancel_rx) = tokio::sync::watch::channel(false);

        let mut trace = TraceRecorder::new(json!({
            "loopState": "PreLoop",
            "cancelVal": false
        }));
        drop(ws_s); // Abrupt EOF!
        let res = stream.bridge_io(local_peer, cancel_rx).await;
        assert!(
            matches!(
                res,
                Err(crate::ProtoError::Closed(_) | crate::ProtoError::Transport(_))
            ),
            "abrupt WS EOF must fail bridge_io, got {res:?}"
        );
        trace.record("EnterLoop", json!({ "loopState": "Running" }));
        trace.record(
            "WsRecvAbruptClose",
            json!({ "loopState": "Exited", "outcome": "Err" }),
        );
        trace.assert_conforms("BytesBridgeIo.tla", "BytesBridgeIo_Fixed.cfg");
    }

    // 5C. Saturated data_tx (>64 chunks with paused WS server): Ping->Pong priority & prompt cancel!
    {
        // Tiny WS duplex buffer (2 KiB) so writer_task stalls after ~2 chunks and data_tx (cap 64)
        // genuinely fills completely while the local producer floods 80 separate 1 KiB chunks!
        let (ws_c_io, ws_s_io) = tokio::io::duplex(2048);
        let ws_c =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_c_io, Role::Client, None).await;
        let mut ws_s =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_s_io, Role::Server, None).await;
        let stream = BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_c), welcome);
        let (local_peer, mut test_peer) = tokio::io::duplex(2048);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

        let bridge = tokio::spawn(stream.bridge_io(local_peer, cancel_rx));

        // Flood 80 distinct 1 KiB chunks (> 64 data_tx slots!) from a background producer.
        let producer = tokio::spawn(async move {
            let payload = vec![b'Z'; 1024];
            for _ in 0..80 {
                if test_peer.write_all(&payload).await.is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });

        // Give producer time to completely saturate both the 2 KiB WS buffer and the 64-slot data_tx!
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Send Ping while data_tx is completely full:
        // - bridge_io MUST NOT freeze on data_tx.send().await (reserve_owned is inside select!)
        // - priority ctrl_tx queues Pong ahead of the 64 queued binary chunks!
        ws_s.send(Message::Ping(Bytes::from_static(b"sat-keepalive")))
            .await
            .unwrap();

        let mut binary_before_pong = 0usize;
        let mut saw_pong = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !saw_pong {
            match tokio::time::timeout(Duration::from_millis(500), ws_s.next()).await {
                Ok(Some(Ok(Message::Pong(p)))) if p.as_ref() == b"sat-keepalive" => {
                    saw_pong = true;
                }
                Ok(Some(Ok(Message::Binary(_)))) => {
                    binary_before_pong += 1;
                }
                _ => break,
            }
        }
        assert!(
            saw_pong,
            "Pong must be delivered promptly even when data_tx (cap 64) was completely saturated"
        );
        assert!(
            binary_before_pong < 10,
            "priority ctrl_tx must deliver Pong ahead of queued data chunks (saw {binary_before_pong} binary frames first)"
        );

        // Now pause server reading again so backpressure rebuilds, and fire cancel:
        // bridge_io MUST exit promptly (never hang on data_tx.send or stalled writer_task)!
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = cancel_tx.send(true);
        let bridge_res = tokio::time::timeout(Duration::from_secs(1), bridge)
            .await
            .expect("cancel MUST exit saturated bridge_io within 1s")
            .unwrap();
        assert!(bridge_res.is_ok());
        producer.abort();

        let mut sat_trace = TraceRecorder::new(json!({
            "loopState": "PreLoop",
            "cancelVal": false
        }));
        sat_trace.record("EnterLoop", json!({ "loopState": "Running" }));
        sat_trace.record("LocalReadData", json!({ "txLen": 1 }));
        sat_trace.record("LocalReadData", json!({ "txLen": 2 }));
        sat_trace.record(
            "ServerStallForPong",
            json!({ "writerState": "StalledNeedPong" }),
        );
        sat_trace.record(
            "WsRecvPing",
            json!({ "loopState": "Running", "writerState": "Running" }),
        );
        sat_trace.record("TriggerCancel", json!({ "cancelVal": true }));
        sat_trace.record(
            "HandleCancel",
            json!({ "loopState": "Exited", "outcome": "Ok", "exitedCleanByCancel": true }),
        );
        sat_trace.assert_conforms("BytesBridgeIo.tla", "BytesBridgeIo_Fixed.cfg");
    }

    // 5D. BytesDataStream state guard rejects send_chunk after half_close
    {
        let (ws_c_io, ws_s_io) = tokio::io::duplex(4096);
        let ws_c =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_c_io, Role::Client, None).await;
        let _ws_s =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_s_io, Role::Server, None).await;
        let mut stream =
            BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_c), welcome);
        assert_eq!(stream.phase(), BytesStreamPhase::Open);
        stream.half_close().await.unwrap();
        assert_eq!(stream.phase(), BytesStreamPhase::WriteHalfClosed);
        assert!(matches!(
            stream.send_chunk(Bytes::from_static(b"illegal")).await,
            Err(crate::ProtoError::Protocol(_))
        ));
        assert!(matches!(
            stream.half_close().await,
            Err(crate::ProtoError::Protocol(_))
        ));
    }

    // 5E. WsRecvData after WsRecvHalfClose MUST reject without writing to shut-down io_write!
    {
        let (ws_c_io, ws_s_io) = tokio::io::duplex(4096);
        let ws_c =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_c_io, Role::Client, None).await;
        let mut ws_s =
            tokio_tungstenite::WebSocketStream::from_raw_socket(ws_s_io, Role::Server, None).await;
        let stream = BytesDataStream::from_raw_for_test(RexWsStream::from_duplex(ws_c), welcome);
        let (local_peer, mut test_peer) = tokio::io::duplex(4096);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

        let bridge = tokio::spawn(stream.bridge_io(local_peer, cancel_rx));
        // Server sends normal payload, then 0-byte half-close, then illegal post-EOF payload!
        ws_s.send(Message::Binary(Bytes::from_static(b"before-eof")))
            .await
            .unwrap();
        ws_s.send(Message::Binary(Bytes::new())).await.unwrap();
        ws_s.send(Message::Binary(Bytes::from_static(b"illegal-after-eof")))
            .await
            .unwrap();

        let mut received = Vec::new();
        test_peer.read_to_end(&mut received).await.unwrap();
        assert_eq!(
            received, b"before-eof",
            "zero bytes may be written to io_write after WsRecvHalfClose"
        );

        let bridge_res = tokio::time::timeout(Duration::from_secs(1), bridge)
            .await
            .expect("bridge_io exits on post-EOF data")
            .unwrap();
        assert!(
            matches!(bridge_res, Err(crate::ProtoError::Protocol(_))),
            "expected Protocol error on binary data after server half-close, got {bridge_res:?}"
        );

        let mut eof_trace = TraceRecorder::new(json!({
            "loopState": "PreLoop",
            "cancelVal": false
        }));
        eof_trace.record("EnterLoop", json!({ "loopState": "Running" }));
        eof_trace.record(
            "WsRecvHalfClose",
            json!({ "serverEof": true, "ioWriteShutdown": true }),
        );
        eof_trace.record(
            "WsRecvData",
            json!({ "loopState": "Exited", "outcome": "Err", "wroteAfterShutdown": false }),
        );
        eof_trace.assert_conforms("BytesBridgeIo.tla", "BytesBridgeIo_Fixed.cfg");

        // Negative conform check: writing after shutdown MUST be rejected by BytesBridgeIo_Fixed.cfg!
        let mut bad_eof = TraceRecorder::new(json!({
            "loopState": "PreLoop",
            "cancelVal": false
        }));
        bad_eof.record("EnterLoop", json!({ "loopState": "Running" }));
        bad_eof.record(
            "WsRecvHalfClose",
            json!({ "serverEof": true, "ioWriteShutdown": true }),
        );
        bad_eof.record(
            "WsRecvData",
            json!({ "loopState": "Exited", "outcome": "Err", "wroteAfterShutdown": true }),
        );
        bad_eof.assert_rejected("BytesBridgeIo.tla", "BytesBridgeIo_Fixed.cfg");
    }
}

// ============================================================================
// 6. Wire DTO Validated Enum Tests (`types.rs` PROTO-FSM-7)
// ============================================================================

#[test]
fn validated_wire_enums_reject_illegal_combinations() {
    // ControlResponseFrame rejects (Some(non-null payload), Some(error))
    let both = ControlResponseFrame {
        id: "1".into(),
        seq: 1,
        payload: Some(json!({ "ok": true })),
        error: Some(RpcError {
            code: "err".into(),
            message: "bad".into(),
            status: 500,
        }),
    };
    assert!(both.into_body().is_err());

    let ok_frame = ControlResponseFrame {
        id: "2".into(),
        seq: 2,
        payload: Some(json!({ "v": 1 })),
        error: None,
    };
    assert!(matches!(
        ok_frame.into_body(),
        Ok(ControlResponseBody::Ok(_))
    ));

    // LayoutNode rejects both-Some and both-None
    let empty_node = LayoutNode {
        rect: [0.0; 4],
        block_id: None,
        split: None,
    };
    assert!(empty_node.kind().is_err());
    let leaf = LayoutNode {
        rect: [0.0; 4],
        block_id: Some("b1".into()),
        split: None,
    };
    assert_eq!(leaf.kind(), Ok(LayoutNodeKind::Block("b1")));

    // ClipboardWrittenEvent rejects mixed inline + chunked
    let mixed = ClipboardWrittenEvent {
        text: Some("hi".into()),
        id: Some(1),
        bytes: Some(2),
    };
    assert!(mixed.to_payload().is_err());
    let inline = ClipboardWrittenEvent {
        text: Some("hi".into()),
        id: None,
        bytes: None,
    };
    assert_eq!(
        inline.to_payload(),
        Ok(ClipboardPayload::Inline { text: "hi".into() })
    );

    // DirEntryKind
    let sym = DirEntry {
        name: "l".into(),
        file: true,
        symlink: true,
    };
    assert_eq!(sym.kind(), DirEntryKind::Symlink);

    // TailscaleStatus::parsed_state
    let ts = TailscaleStatus {
        state: "running".into(),
        error: None,
        dns_name: Some("box.ts.net".into()),
        auth_url: None,
        account: None,
        tailnet_name: None,
        allow_tailnet_members: false,
        tags: vec![],
        https: Some(TailscaleHttps {
            state: "available".into(),
            url: Some("https://box.ts.net".into()),
        }),
        control_url: None,
    };
    assert_eq!(
        ts.parsed_state(),
        TailscaleState::Running {
            dns_name: Some("box.ts.net".into()),
            https: Some(TailscaleHttpsState::Available {
                url: "https://box.ts.net".into()
            })
        }
    );
}

// ============================================================================
// 7. proptest Suites (Historical Bug Classes #7 Secret Redaction & #11 Framing/Sanitization)
// ============================================================================

proptest! {
    /// Bug class #7: Secret tokens & OSC 7577 resume argv MUST NEVER leak into Debug/Display.
    #[test]
    fn prop_secrets_are_unconditionally_redacted(
        secret in "[A-Za-z0-9_-]{8,48}",
        raw_token in any::<[u8; 16]>(),
    ) {
        let tok = ReconnectToken::new(secret.clone());
        let tok_dbg = format!("{tok:?}");
        let tok_disp = format!("{tok}");
        prop_assert!(!tok_dbg.contains(&secret));
        prop_assert!(!tok_disp.contains(&secret));

        let data_tok = DataReconnectToken::from_bytes(raw_token);
        let dbg_data = format!("{data_tok:?}");
        prop_assert_eq!(dbg_data, "DataReconnectToken([REDACTED])");

        let rec = ProgramResumeRecord {
            owner: None,
            program: "claude".into(),
            cwd: None,
            reported_at: "2026-11-29T00:00:00Z".into(),
            chosen: true,
            trusted: true,
            rule: Some("claude".into()),
            untrusted_reason: None,
            command: vec!["claude".into(), "--token".into(), secret.clone()],
            reported_command: vec!["claude".into(), "--secret".into(), secret.clone()],
        };
        let rec_dbg = format!("{rec:?}");
        prop_assert!(!rec_dbg.contains(&secret));
    }

    /// Base64url 16-byte ticket codec is a bijection across all 128-bit tickets.
    #[test]
    fn prop_ticket_base64url_roundtrip(ticket in any::<[u8; 16]>()) {
        let encoded = encode_ticket_16(&ticket);
        prop_assert_eq!(encoded.len(), 22);
        prop_assert_eq!(decode_ticket_16(&encoded).unwrap(), ticket);
    }

    /// Bug class #11: RexApcFramer chunk-boundary invariance, spoof rejection, Kitty safety,
    /// and `ESC ESC \` terminator soundness across arbitrary splits!
    #[test]
    fn prop_rex_apc_framer_chunk_invariant_and_spoof_proof(
        nonce in 1u64..1_000_000u64,
        wrong_nonce_delta in 1u64..1000u64,
        prefix_txt in "[a-zA-Z0-9 ]{0,24}",
        mid_txt in "[a-zA-Z0-9 ]{0,24}",
        tail_txt in "[a-zA-Z0-9 ]{1,24}",
        chunk_sizes in prop::collection::vec(1usize..16usize, 1..20),
    ) {
        let spoof_nonce = nonce.wrapping_add(wrong_nonce_delta);
        let kitty = b"\x1b_Ga=T,f=100;AAAA\x1b\\";
        let valid_apc = format!("\x1b_rex1;{nonce};{{\"type\":\"child_exited\",\"exit_code\":0}}\x1b\\");
        let spoof_apc = format!("\x1b_rex1;{spoof_nonce};{{\"type\":\"child_exited\",\"exit_code\":99}}\x1b\\");
        // Payload ending with `ESC ESC \` MUST terminate cleanly and NOT swallow `tail_txt`!
        let esc_esc_apc = b"\x1b_rex1;bad\x1b\x1b\\";

        let mut stream = Vec::new();
        stream.extend_from_slice(prefix_txt.as_bytes());
        stream.extend_from_slice(kitty);
        stream.extend_from_slice(valid_apc.as_bytes());
        stream.extend_from_slice(mid_txt.as_bytes());
        stream.extend_from_slice(spoof_apc.as_bytes());
        stream.extend_from_slice(esc_esc_apc);
        stream.extend_from_slice(tail_txt.as_bytes());

        // Single-shot reference
        let mut ref_framer = RexApcFramer::new(nonce);
        let mut ref_vt = Vec::new();
        let mut ref_ctrl = Vec::new();
        for item in ref_framer.feed(&stream).into_iter().chain(ref_framer.finish()) {
            match item {
                FramedChunk::VtBytes(b) => ref_vt.extend_from_slice(&b),
                FramedChunk::Control(c) => ref_ctrl.push(c),
            }
        }

        // Chunked execution using random chunk sizes
        let mut chunked_framer = RexApcFramer::new(nonce);
        let mut chunked_vt = Vec::new();
        let mut chunked_ctrl = Vec::new();
        let mut pos = 0usize;
        let mut idx = 0usize;
        while pos < stream.len() {
            let sz = chunk_sizes[idx % chunk_sizes.len()];
            let end = (pos + sz).min(stream.len());
            for item in chunked_framer.feed(&stream[pos..end]) {
                match item {
                    FramedChunk::VtBytes(b) => chunked_vt.extend_from_slice(&b),
                    FramedChunk::Control(c) => chunked_ctrl.push(c),
                }
            }
            pos = end;
            idx += 1;
        }
        for item in chunked_framer.finish() {
            match item {
                FramedChunk::VtBytes(b) => chunked_vt.extend_from_slice(&b),
                FramedChunk::Control(c) => chunked_ctrl.push(c),
            }
        }

        prop_assert_eq!(&chunked_vt, &ref_vt);
        prop_assert_eq!(&chunked_ctrl, &ref_ctrl);
        // Only the 1 authenticated control message must appear; spoofed must NEVER appear!
        prop_assert_eq!(chunked_ctrl, vec![RexControlMessage::ChildExited { exit_code: 0 }]);
        // Kitty Graphics & tail_txt (after `ESC ESC \`) MUST both survive intact!
        let mut expected_vt = Vec::new();
        expected_vt.extend_from_slice(prefix_txt.as_bytes());
        expected_vt.extend_from_slice(kitty);
        expected_vt.extend_from_slice(mid_txt.as_bytes());
        expected_vt.extend_from_slice(tail_txt.as_bytes());
        prop_assert_eq!(chunked_vt, expected_vt);
    }

    /// Bug class #11: upload filename sanitizer never emits traversal, slashes, or control chars.
    #[test]
    fn prop_sanitize_upload_filename_always_safe(raw in ".{0,64}") {
        if let Ok(cleaned) = sanitize_upload_filename(Path::new(&raw)) {
            prop_assert!(!cleaned.is_empty());
            prop_assert_ne!(cleaned.as_str(), ".");
            prop_assert_ne!(cleaned.as_str(), "..");
            prop_assert!(!cleaned.contains('/'));
            prop_assert!(!cleaned.contains('\\'));
            prop_assert!(!cleaned.chars().any(char::is_control));
        }
    }

    /// Bug class #11: Go nil slices (`null`) deserialize cleanly across Rex DTOs.
    #[test]
    fn prop_go_null_arrays_deserialize_safely(hash in "[a-z0-9]{1,16}") {
        let hosts: HostsListResponse =
            serde_json::from_str(&format!(r#"{{"hosts":null,"hash":"{hash}","diagnostics":null}}"#)).unwrap();
        prop_assert!(hosts.hosts.is_empty());
        prop_assert!(hosts.diagnostics.is_empty());

        let sessions: SessionListResponse =
            serde_json::from_str(r#"{"sessions":null}"#).unwrap();
        prop_assert!(sessions.sessions.is_empty());

        let dir: TerminalListDirResponse =
            serde_json::from_str(r#"{"status":"ok","path":"/","home":"/","entries":null,"truncated":false}"#).unwrap();
        prop_assert!(dir.entries.is_empty());
    }
}
