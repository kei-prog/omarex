//! Rex Control WebSocket (`rex.control.v1`, API rev 24) client with automatic `reconnect_token`
//! recovery, `seq` + `revision` tracking, and a dedicated unordered fast-path lane for `client.reply`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

use crate::ProtoError;
use crate::endpoint::{ApiPath, RexEndpoint};
use crate::transport::{RexWsStream, dial_websocket_path};
use crate::types::{
    BlockCloseRequest, BlockEventRequest, BlockMethodPayload, BlockOwnershipResponse,
    CONTROL_SUBPROTOCOL, ClientActionRequest, ClientActionResponse, ClientInfo, ClientKeyRequest,
    ClientKeyResponse, ClientKeymapRequest, ClientKeymapResponse, ClientListResponse,
    ClientPerformRequest, ClientPerformResponse, ClientReplyRequest, ControlRequest,
    ControlResponseBody, CreatedWindowInfo, DataConnectRequest, DataConnectResponse, HelloMessage,
    HostsListResponse, HostsPutRequest, HostsPutResponse, HostsRemoveRequest, HostsRemoveResponse,
    IncomingControlFrame, MIN_COMPRESS_BYTES, ReconnectToken, RevisionResponse, ServerEvent,
    ServerStatus, ServerStopRequest, ServerVersionResponse, SessionAttachResponse,
    SessionBootstrapRequest, SessionBootstrapResponse, SessionCreateRequest, SessionCreateResponse,
    SessionDisownBlockRequest, SessionFloatBlockRequest, SessionFloatBlockResponse,
    SessionListResponse, SessionNewBlockRequest, SessionNewBlockResponse, SessionNewLayerRequest,
    SessionNewLayerResponse, SessionNewSplitRequest, SessionNewSplitResponse,
    SessionNewWindowRequest, SessionOwnBlockRequest, SessionResizeLayerRequest,
    SessionResizePaneRequest, SessionSetLayerStateRequest, SessionSwapBlocksRequest,
    SessionSwapBlocksResponse, SessionTransferWindowRequest, SessionTransferWindowResponse,
    SessionView, SessionZoomBlockRequest, SessionZoomBlockResponse, TailscaleEnableRequest,
    TailscaleStatusResponse, TerminalBlobReadArgs, TerminalBlobReadResponse,
    TerminalClipboardReadArgs, TerminalClipboardReadResponse, TerminalDownloadBeginArgs,
    TerminalDownloadBeginResponse, TerminalListDirArgs, TerminalListDirResponse,
    TerminalModesResponse, TerminalPortsResponse, TerminalProcessResponse,
    TerminalProgramResumeRecordsResponse, TerminalProgramStatusResponse, TerminalPwdResponse,
    TerminalResizeArgs, TerminalSetThemeArgs, TerminalSizeResponse, TerminalTitleResponse,
    TerminalUploadBeginArgs, TerminalUploadBeginResponse, TerminalWriteArgs, TerminalWriteResponse,
    TunnelInfoResponse, WelcomeMessage,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_RECONNECT_GRACE: Duration = Duration::from_secs(60);
const PENDING_PRUNE_INTERVAL: Duration = Duration::from_secs(2);

/// Configuration for [`ControlClient`].
#[derive(Debug, Clone)]
pub struct ControlConfig {
    pub endpoint: RexEndpoint,
    pub client_info: ClientInfo,
    pub rpc_timeout: Duration,
    pub auto_reconnect: bool,
    pub reconnect_grace: Duration,
}

impl ControlConfig {
    pub fn new(endpoint: RexEndpoint) -> Self {
        Self {
            endpoint,
            client_info: ClientInfo::omarex_default(),
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            auto_reconnect: true,
            reconnect_grace: DEFAULT_RECONNECT_GRACE,
        }
    }
}

/// Notifications pushed asynchronously by [`ControlClient`].
#[derive(Debug, Clone)]
pub enum ControlNotification {
    /// Control connection established (or seamlessly resumed via `reconnect_token`).
    Connected {
        client_id: String,
        resumed: bool,
        api_revision: u32,
        max_message_bytes: usize,
    },
    /// Control connection dropped.
    Disconnected {
        will_reconnect: bool,
        reason: String,
    },
    /// Ordered server or session event with its monotonic per-connection `seq`.
    Event { seq: u64, event: Box<ServerEvent> },
}

/// Atomic observable connection state published by [`ControlClient`].
///
/// Replaces split `client_id`/`api_revision`/`last_event_seq` atomics so concurrent readers
/// never observe torn state across a reconnect boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connected {
        epoch: u64,
        client_id: String,
        api_revision: u32,
        last_event_seq: u64,
    },
    Reconnecting {
        epoch: u64,
        attempt: u32,
        has_resume_token: bool,
        last_event_seq: u64,
    },
    Closed {
        last_event_seq: u64,
    },
}

/// Raw RPC success result carrying both the decoded JSON payload and server `seq` watermark.
#[derive(Debug, Clone)]
pub struct RpcOutcome {
    pub seq: u64,
    pub payload: Value,
}

struct OutboundRpc {
    id: String,
    enqueued_epoch: u64,
    method: String,
    payload: Option<Value>,
    respond_to: oneshot::Sender<Result<RpcOutcome, ProtoError>>,
}

struct SharedState {
    status_tx: watch::Sender<ConnectionStatus>,
    session_revisions: Mutex<HashMap<String, u64>>,
    next_req_id: AtomicU64,
}

impl SharedState {
    fn new(initial_status: ConnectionStatus) -> Self {
        let (status_tx, _) = watch::channel(initial_status);
        Self {
            status_tx,
            session_revisions: Mutex::new(HashMap::new()),
            next_req_id: AtomicU64::new(1),
        }
    }

    fn status(&self) -> ConnectionStatus {
        self.status_tx.borrow().clone()
    }

    fn clear_session_revisions(&self) {
        if let Ok(mut map) = self.session_revisions.lock() {
            map.clear();
        }
    }
}

/// Cloneable handle to an active Rex Control WebSocket (`rex.control.v1`, API rev 24).
///
/// Internally maintains two distinct outbound lanes:
/// - `priority_tx`: strictly prioritized unordered fast-path lane used by [`Self::reply_fast`]
///   (`client.reply`), guaranteeing interactive `rex.ui` prompts and `client_call_requested`
///   proxies never stall behind an in-flight ordered `client.action`.
/// - `normal_tx`: standard RPC lane for all other control requests.
#[derive(Clone)]
pub struct ControlClient {
    config: ControlConfig,
    priority_tx: mpsc::UnboundedSender<OutboundRpc>,
    normal_tx: mpsc::UnboundedSender<OutboundRpc>,
    shutdown_tx: mpsc::UnboundedSender<()>,
    state: Arc<SharedState>,
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlClient")
            .field("endpoint", &self.config.endpoint)
            .field("status", &self.status())
            .finish()
    }
}

impl ControlClient {
    /// Dial the Rex server, perform the API rev 24 `hello`/`welcome` handshake, and spawn
    /// the background connection/reconnect actor.
    pub async fn connect(
        config: ControlConfig,
    ) -> Result<
        (
            Self,
            WelcomeMessage,
            mpsc::UnboundedReceiver<ControlNotification>,
        ),
        ProtoError,
    > {
        let mut ws =
            dial_websocket_path(&config.endpoint, ApiPath::Control, CONTROL_SUBPROTOCOL).await?;
        let welcome = perform_control_handshake(&mut ws, &config.client_info, None).await?;
        Ok(Self::spawn_with_stream(config, ws, welcome))
    }

    /// Attach a [`ControlClient`] to an already-dialed WebSocket stream (used by tests and custom carriers).
    pub async fn connect_with_stream(
        config: ControlConfig,
        mut ws: RexWsStream,
    ) -> Result<
        (
            Self,
            WelcomeMessage,
            mpsc::UnboundedReceiver<ControlNotification>,
        ),
        ProtoError,
    > {
        let welcome = perform_control_handshake(&mut ws, &config.client_info, None).await?;
        Ok(Self::spawn_with_stream(config, ws, welcome))
    }

    fn spawn_with_stream(
        config: ControlConfig,
        ws: RexWsStream,
        welcome: WelcomeMessage,
    ) -> (
        Self,
        WelcomeMessage,
        mpsc::UnboundedReceiver<ControlNotification>,
    ) {
        let (priority_tx, priority_rx) = mpsc::unbounded_channel();
        let (normal_tx, normal_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();

        let initial_status = ConnectionStatus::Connected {
            epoch: 1,
            client_id: welcome.client.id.clone(),
            api_revision: welcome.api_revision,
            last_event_seq: 0,
        };
        let state = Arc::new(SharedState::new(initial_status));

        let _ = notify_tx.send(ControlNotification::Connected {
            client_id: welcome.client.id.clone(),
            resumed: welcome.client.resumed,
            api_revision: welcome.api_revision,
            max_message_bytes: welcome.limits.max_message_bytes,
        });

        let initial_session = ConnectedSession {
            ws,
            epoch: 1,
            client_id: welcome.client.id.clone(),
            api_revision: welcome.api_revision,
            last_event_seq: 0,
            reconnect_token: welcome.client.reconnect_token.clone(),
            pending: HashMap::new(),
        };

        let actor_config = config.clone();
        let actor_state = Arc::clone(&state);
        tokio::spawn(async move {
            run_control_actor(
                actor_config,
                ControlActorState::Connected(initial_session),
                priority_rx,
                normal_rx,
                shutdown_rx,
                notify_tx,
                actor_state,
            )
            .await;
        });

        let client = Self {
            config,
            priority_tx,
            normal_tx,
            shutdown_tx,
            state,
        };
        (client, welcome, notify_rx)
    }

    /// Returns an atomic snapshot of the current [`ConnectionStatus`].
    pub fn status(&self) -> ConnectionStatus {
        self.state.status()
    }

    /// Subscribes to atomic [`ConnectionStatus`] transitions.
    pub fn subscribe_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.state.status_tx.subscribe()
    }

    /// Returns the server-assigned `client:<uuid>` identifier while connected.
    pub fn client_id(&self) -> Option<String> {
        match self.state.status() {
            ConnectionStatus::Connected { client_id, .. } => Some(client_id),
            ConnectionStatus::Reconnecting { .. } | ConnectionStatus::Closed { .. } => None,
        }
    }

    /// Returns the negotiated Rex API revision (target: 24) while connected.
    pub fn api_revision(&self) -> u32 {
        match self.state.status() {
            ConnectionStatus::Connected { api_revision, .. } => api_revision,
            ConnectionStatus::Reconnecting { .. } | ConnectionStatus::Closed { .. } => 0,
        }
    }

    /// Returns the highest control `seq` observed on the active (or last closed) connection.
    pub fn last_event_seq(&self) -> u64 {
        match self.state.status() {
            ConnectionStatus::Connected { last_event_seq, .. }
            | ConnectionStatus::Reconnecting { last_event_seq, .. }
            | ConnectionStatus::Closed { last_event_seq } => last_event_seq,
        }
    }

    /// Returns the configured endpoint.
    pub fn endpoint(&self) -> &RexEndpoint {
        &self.config.endpoint
    }

    /// Record an applied `session.view` revision for a session.
    pub fn record_view_revision(&self, session_id: &str, revision: u64) {
        if let Ok(mut map) = self.state.session_revisions.lock() {
            let entry = map.entry(session_id.to_string()).or_insert(0);
            if revision > *entry {
                *entry = revision;
            }
        }
    }

    /// Returns `true` iff `revision` is strictly newer than the last recorded view revision for
    /// `session_id` (preventing redundant `session.view` fetches on out-of-order notifications).
    pub fn should_fetch_view(&self, session_id: &str, revision: u64) -> bool {
        self.state
            .session_revisions
            .lock()
            .map(|map| revision > map.get(session_id).copied().unwrap_or(0))
            .unwrap_or(true)
    }

    /// Cleanly close the control WebSocket with status `1000` and terminate the background actor.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
    }

    /// Issue a raw RPC call on the normal lane.
    pub async fn call_raw(
        &self,
        method: &str,
        payload: Option<Value>,
    ) -> Result<RpcOutcome, ProtoError> {
        self.dispatch_rpc(method, payload, false).await
    }

    /// Issue a raw RPC call on the high-priority unordered fast-path lane (used for `client.reply`).
    pub async fn call_priority_raw(
        &self,
        method: &str,
        payload: Option<Value>,
    ) -> Result<RpcOutcome, ProtoError> {
        self.dispatch_rpc(method, payload, true).await
    }

    async fn dispatch_rpc(
        &self,
        method: &str,
        payload: Option<Value>,
        priority: bool,
    ) -> Result<RpcOutcome, ProtoError> {
        // Fail fast while reconnecting or closed so stale RPCs never queue across sessions.
        let enqueued_epoch = match self.state.status() {
            ConnectionStatus::Connected { epoch, .. } => epoch,
            ConnectionStatus::Reconnecting { .. } => {
                return Err(ProtoError::Closed(format!(
                    "RPC `{method}` rejected: control connection is reconnecting"
                )));
            }
            ConnectionStatus::Closed { .. } => {
                return Err(ProtoError::Closed("control connection closed".into()));
            }
        };

        let seq_id = self.state.next_req_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("omx-{seq_id}");
        let (tx, rx) = oneshot::channel();
        let req = OutboundRpc {
            id,
            enqueued_epoch,
            method: method.to_string(),
            payload,
            respond_to: tx,
        };

        let send_res = if priority {
            self.priority_tx.send(req)
        } else {
            self.normal_tx.send(req)
        };
        send_res.map_err(|_| ProtoError::Closed("control connection closed".into()))?;

        tokio::time::timeout(self.config.rpc_timeout, rx)
            .await
            .map_err(|_| ProtoError::Timeout(format!("RPC `{method}` timed out")))?
            .map_err(|_| ProtoError::Closed(format!("RPC `{method}` canceled by disconnect")))?
    }

    /// Issue a strongly-typed RPC call, returning `(response, server_seq)`.
    pub async fn call<Req, Res>(&self, method: &str, req: &Req) -> Result<(Res, u64), ProtoError>
    where
        Req: Serialize,
        Res: DeserializeOwned,
    {
        let payload = serde_json::to_value(req)?;
        let out = self.call_raw(method, Some(payload)).await?;
        let parsed: Res = serde_json::from_value(out.payload)?;
        Ok((parsed, out.seq))
    }

    /// Issue a strongly-typed RPC call with empty/no request payload.
    pub async fn call_empty<Res>(&self, method: &str) -> Result<(Res, u64), ProtoError>
    where
        Res: DeserializeOwned,
    {
        let out = self.call_raw(method, Some(serde_json::json!({}))).await?;
        let parsed: Res = serde_json::from_value(out.payload)?;
        Ok((parsed, out.seq))
    }

    /// Issue a strongly-typed block method (`<creator>.<method>`) wrapped in `{session_id, block_id, args}`.
    pub async fn call_block<Args, Res>(
        &self,
        session_id: &str,
        block_id: &str,
        full_method: &str,
        args: Option<Args>,
    ) -> Result<(Res, u64), ProtoError>
    where
        Args: Serialize,
        Res: DeserializeOwned,
    {
        let envelope = BlockMethodPayload {
            session_id: session_id.to_string(),
            block_id: block_id.to_string(),
            args,
        };
        let payload = serde_json::to_value(&envelope)?;
        let out = self.call_raw(full_method, Some(payload)).await?;
        let parsed: Res = serde_json::from_value(out.payload)?;
        Ok((parsed, out.seq))
    }

    /// Send `client.reply` on the **unordered fast-path priority lane** so interactive prompts,
    /// `client_perform_requested`, and `client_call_requested` proxies never block behind an
    /// in-flight ordered `client.action`.
    pub async fn reply_fast(&self, req: &ClientReplyRequest) -> Result<u64, ProtoError> {
        let payload = serde_json::to_value(req)?;
        let out = self
            .call_priority_raw("client.reply", Some(payload))
            .await?;
        Ok(out.seq)
    }

    // ------------------------------------------------------------------------
    // High-level API Rev 24 RPC wrappers
    // ------------------------------------------------------------------------

    /// Single-RTT startup bootstrap (`session.bootstrap`), recording view revisions automatically.
    pub async fn bootstrap(
        &self,
        req: &SessionBootstrapRequest,
    ) -> Result<(SessionBootstrapResponse, u64), ProtoError> {
        let (res, seq): (SessionBootstrapResponse, u64) =
            self.call("session.bootstrap", req).await?;
        if let Some(sel) = &res.selected_session {
            self.record_view_revision(&sel.session.session_id, sel.view.revision);
        }
        for att in &res.attached_sessions {
            self.record_view_revision(&att.session.session_id, att.view.revision);
        }
        Ok((res, seq))
    }

    pub async fn session_list(&self) -> Result<(SessionListResponse, u64), ProtoError> {
        self.call_empty("session.list").await
    }

    pub async fn session_view(&self, session_id: &str) -> Result<(SessionView, u64), ProtoError> {
        let (view, seq): (SessionView, u64) = self
            .call(
                "session.view",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        self.record_view_revision(session_id, view.revision);
        Ok((view, seq))
    }

    pub async fn session_attach(
        &self,
        session_id: &str,
    ) -> Result<(SessionAttachResponse, u64), ProtoError> {
        let (res, seq): (SessionAttachResponse, u64) = self
            .call(
                "session.attach",
                &serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        self.record_view_revision(session_id, res.view.revision);
        Ok((res, seq))
    }

    pub async fn session_detach(&self, session_id: &str) -> Result<u64, ProtoError> {
        let out = self
            .call_raw(
                "session.detach",
                Some(serde_json::json!({ "session_id": session_id })),
            )
            .await?;
        Ok(out.seq)
    }

    pub async fn session_create(
        &self,
        req: &SessionCreateRequest,
    ) -> Result<(SessionCreateResponse, u64), ProtoError> {
        self.call("session.create", req).await
    }

    pub async fn session_destroy(&self, session_id: &str) -> Result<u64, ProtoError> {
        let out = self
            .call_raw(
                "session.destroy",
                Some(serde_json::json!({ "session_id": session_id })),
            )
            .await?;
        Ok(out.seq)
    }

    pub async fn session_set_label(
        &self,
        session_id: &str,
        label: &str,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.set_label",
            &serde_json::json!({ "session_id": session_id, "label": label }),
        )
        .await
    }

    pub async fn session_set_window_label(
        &self,
        session_id: &str,
        window_id: &str,
        label: &str,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.set_window_label",
            &serde_json::json!({ "session_id": session_id, "window_id": window_id, "label": label }),
        )
        .await
    }

    pub async fn session_set_block_label(
        &self,
        session_id: &str,
        block_id: &str,
        label: &str,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.set_block_label",
            &serde_json::json!({ "session_id": session_id, "block_id": block_id, "label": label }),
        )
        .await
    }

    pub async fn session_new_window(
        &self,
        req: &SessionNewWindowRequest,
    ) -> Result<(CreatedWindowInfo, u64), ProtoError> {
        self.call("session.new_window", req).await
    }

    pub async fn session_new_split(
        &self,
        req: &SessionNewSplitRequest,
    ) -> Result<(SessionNewSplitResponse, u64), ProtoError> {
        self.call("session.new_split", req).await
    }

    pub async fn session_new_layer(
        &self,
        req: &SessionNewLayerRequest,
    ) -> Result<(SessionNewLayerResponse, u64), ProtoError> {
        self.call("session.new_layer", req).await
    }

    pub async fn session_float_block(
        &self,
        req: &SessionFloatBlockRequest,
    ) -> Result<(SessionFloatBlockResponse, u64), ProtoError> {
        self.call("session.float_block", req).await
    }

    pub async fn session_zoom_block(
        &self,
        req: &SessionZoomBlockRequest,
    ) -> Result<(SessionZoomBlockResponse, u64), ProtoError> {
        self.call("session.zoom_block", req).await
    }

    pub async fn session_resize_pane(
        &self,
        req: &SessionResizePaneRequest,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call("session.resize_pane", req).await
    }

    pub async fn session_resize_layer(
        &self,
        req: &SessionResizeLayerRequest,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call("session.resize_layer", req).await
    }

    pub async fn session_set_layer_state(
        &self,
        req: &SessionSetLayerStateRequest,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call("session.set_layer_state", req).await
    }

    pub async fn session_own_block(
        &self,
        req: &SessionOwnBlockRequest,
    ) -> Result<(BlockOwnershipResponse, u64), ProtoError> {
        self.call("session.own_block", req).await
    }

    pub async fn session_disown_block(
        &self,
        req: &SessionDisownBlockRequest,
    ) -> Result<(BlockOwnershipResponse, u64), ProtoError> {
        self.call("session.disown_block", req).await
    }

    pub async fn session_focus_window(
        &self,
        session_id: &str,
        window_id: &str,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.focus_window",
            &serde_json::json!({ "session_id": session_id, "window_id": window_id }),
        )
        .await
    }

    pub async fn session_focus_block(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.focus_block",
            &serde_json::json!({ "session_id": session_id, "block_id": block_id }),
        )
        .await
    }

    pub async fn session_close_window(
        &self,
        session_id: &str,
        window_id: &str,
        undoable: bool,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.close_window",
            &serde_json::json!({
                "session_id": session_id,
                "window_id": window_id,
                "undoable": undoable,
            }),
        )
        .await
    }

    pub async fn session_close_layer(
        &self,
        session_id: &str,
        layer_id: &str,
        undoable: bool,
    ) -> Result<(RevisionResponse, u64), ProtoError> {
        self.call(
            "session.close_layer",
            &serde_json::json!({
                "session_id": session_id,
                "layer_id": layer_id,
                "undoable": undoable,
            }),
        )
        .await
    }

    pub async fn block_close(&self, req: &BlockCloseRequest) -> Result<u64, ProtoError> {
        let out = self
            .call_raw("block.close", Some(serde_json::to_value(req)?))
            .await?;
        Ok(out.seq)
    }

    pub async fn block_event(&self, req: &BlockEventRequest) -> Result<u64, ProtoError> {
        let out = self
            .call_raw("block.event", Some(serde_json::to_value(req)?))
            .await?;
        Ok(out.seq)
    }

    pub async fn data_connect(
        &self,
        req: &DataConnectRequest,
    ) -> Result<(DataConnectResponse, u64), ProtoError> {
        self.call("data.connect", req).await
    }

    pub async fn client_keymap(
        &self,
        req: &ClientKeymapRequest,
    ) -> Result<(ClientKeymapResponse, u64), ProtoError> {
        self.call("client.keymap", req).await
    }

    pub async fn client_action(
        &self,
        req: &ClientActionRequest,
    ) -> Result<(ClientActionResponse, u64), ProtoError> {
        self.call("client.action", req).await
    }

    pub async fn client_key(
        &self,
        req: &ClientKeyRequest,
    ) -> Result<(ClientKeyResponse, u64), ProtoError> {
        self.call("client.key", req).await
    }

    pub async fn client_perform(
        &self,
        req: &ClientPerformRequest,
    ) -> Result<(ClientPerformResponse, u64), ProtoError> {
        self.call("client.perform", req).await
    }

    pub async fn client_list(&self) -> Result<(ClientListResponse, u64), ProtoError> {
        self.call_empty("client.list").await
    }

    pub async fn client_undo_close(&self, session_id: &str) -> Result<(Value, u64), ProtoError> {
        let out = self
            .call_raw(
                "client.undo_close",
                Some(serde_json::json!({ "session_id": session_id })),
            )
            .await?;
        Ok((out.payload, out.seq))
    }

    pub async fn hosts_list(&self) -> Result<(HostsListResponse, u64), ProtoError> {
        self.call_empty("hosts.list").await
    }

    pub async fn hosts_put(
        &self,
        req: &HostsPutRequest,
    ) -> Result<(HostsPutResponse, u64), ProtoError> {
        self.call("hosts.put", req).await
    }

    pub async fn hosts_remove(
        &self,
        req: &HostsRemoveRequest,
    ) -> Result<(HostsRemoveResponse, u64), ProtoError> {
        self.call("hosts.remove", req).await
    }

    pub async fn server_status(&self) -> Result<(ServerStatus, u64), ProtoError> {
        self.call_empty("server.status").await
    }

    pub async fn server_version(&self) -> Result<(ServerVersionResponse, u64), ProtoError> {
        self.call_empty("server.version").await
    }

    pub async fn server_stop(&self, req: &ServerStopRequest) -> Result<u64, ProtoError> {
        let out = self
            .call_raw("server.stop", Some(serde_json::to_value(req)?))
            .await?;
        Ok(out.seq)
    }

    pub async fn server_tailscale_enable(
        &self,
        req: &TailscaleEnableRequest,
    ) -> Result<(TailscaleStatusResponse, u64), ProtoError> {
        self.call("server.tailscale.enable", req).await
    }

    pub async fn server_tailscale_disable(
        &self,
    ) -> Result<(TailscaleStatusResponse, u64), ProtoError> {
        self.call_empty("server.tailscale.disable").await
    }

    pub async fn server_tailscale_login(
        &self,
    ) -> Result<(TailscaleStatusResponse, u64), ProtoError> {
        self.call_empty("server.tailscale.login").await
    }

    pub async fn server_tailscale_logout(
        &self,
    ) -> Result<(TailscaleStatusResponse, u64), ProtoError> {
        self.call_empty("server.tailscale.logout").await
    }

    pub async fn server_config_reload(&self) -> Result<(Value, u64), ProtoError> {
        let out = self
            .call_raw("server.config_reload", Some(serde_json::json!({})))
            .await?;
        Ok((out.payload, out.seq))
    }

    // ------------------------------------------------------------------------
    // `com.superlogical.terminal.*` Block Method Wrappers
    // ------------------------------------------------------------------------

    pub async fn terminal_write(
        &self,
        session_id: &str,
        block_id: &str,
        data: impl Into<String>,
    ) -> Result<(TerminalWriteResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.write",
            Some(TerminalWriteArgs { data: data.into() }),
        )
        .await
    }

    pub async fn terminal_resize(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalResizeArgs,
    ) -> Result<u64, ProtoError> {
        let (_, seq): (Value, u64) = self
            .call_block(
                session_id,
                block_id,
                "com.superlogical.terminal.resize",
                Some(args),
            )
            .await?;
        Ok(seq)
    }

    pub async fn terminal_set_theme(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalSetThemeArgs,
    ) -> Result<u64, ProtoError> {
        let (_, seq): (Value, u64) = self
            .call_block(
                session_id,
                block_id,
                "com.superlogical.terminal.set_theme",
                Some(args),
            )
            .await?;
        Ok(seq)
    }

    pub async fn terminal_title(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalTitleResponse, u64), ProtoError> {
        self.call_block::<(), _>(
            session_id,
            block_id,
            "com.superlogical.terminal.title",
            None,
        )
        .await
    }

    pub async fn terminal_pwd(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalPwdResponse, u64), ProtoError> {
        self.call_block::<(), _>(session_id, block_id, "com.superlogical.terminal.pwd", None)
            .await
    }

    pub async fn terminal_process(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalProcessResponse, u64), ProtoError> {
        self.call_block::<(), _>(
            session_id,
            block_id,
            "com.superlogical.terminal.process",
            None,
        )
        .await
    }

    pub async fn terminal_program_status(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalProgramStatusResponse, u64), ProtoError> {
        self.call_block::<(), _>(
            session_id,
            block_id,
            "com.superlogical.terminal.program_status",
            None,
        )
        .await
    }

    pub async fn terminal_program_resume_records(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalProgramResumeRecordsResponse, u64), ProtoError> {
        self.call_block::<serde_json::Value, _>(
            session_id,
            block_id,
            "com.superlogical.terminal.program_resume_records",
            Some(serde_json::json!({})),
        )
        .await
    }

    pub async fn terminal_size(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalSizeResponse, u64), ProtoError> {
        self.call_block::<(), _>(session_id, block_id, "com.superlogical.terminal.size", None)
            .await
    }

    pub async fn terminal_modes(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalModesResponse, u64), ProtoError> {
        self.call_block::<(), _>(
            session_id,
            block_id,
            "com.superlogical.terminal.modes",
            None,
        )
        .await
    }

    pub async fn terminal_clipboard_read(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalClipboardReadArgs,
    ) -> Result<(TerminalClipboardReadResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.clipboard_read",
            Some(args),
        )
        .await
    }

    pub async fn terminal_list_dir(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalListDirArgs,
    ) -> Result<(TerminalListDirResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.list_dir",
            Some(args),
        )
        .await
    }

    pub async fn terminal_ports(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TerminalPortsResponse, u64), ProtoError> {
        self.call_block::<serde_json::Value, _>(
            session_id,
            block_id,
            "com.superlogical.terminal.ports",
            Some(serde_json::json!({})),
        )
        .await
    }

    pub async fn terminal_blob_read(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalBlobReadArgs,
    ) -> Result<(TerminalBlobReadResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.blob_read",
            Some(args),
        )
        .await
    }

    pub async fn tunnel_info(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<(TunnelInfoResponse, u64), ProtoError> {
        self.call_block::<serde_json::Value, _>(
            session_id,
            block_id,
            "com.superlogical.tunnel.info",
            Some(serde_json::json!({})),
        )
        .await
    }

    pub async fn session_new_block(
        &self,
        req: &SessionNewBlockRequest,
    ) -> Result<(SessionNewBlockResponse, u64), ProtoError> {
        self.call("session.new_block", req).await
    }

    pub async fn session_swap_blocks(
        &self,
        req: &SessionSwapBlocksRequest,
    ) -> Result<(SessionSwapBlocksResponse, u64), ProtoError> {
        self.call("session.swap_blocks", req).await
    }

    pub async fn session_transfer_window(
        &self,
        req: &SessionTransferWindowRequest,
    ) -> Result<(SessionTransferWindowResponse, u64), ProtoError> {
        self.call("session.transfer_window", req).await
    }

    pub async fn terminal_upload_begin(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalUploadBeginArgs,
    ) -> Result<(TerminalUploadBeginResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.upload_begin",
            Some(args),
        )
        .await
    }

    pub async fn terminal_download_begin(
        &self,
        session_id: &str,
        block_id: &str,
        args: TerminalDownloadBeginArgs,
    ) -> Result<(TerminalDownloadBeginResponse, u64), ProtoError> {
        self.call_block(
            session_id,
            block_id,
            "com.superlogical.terminal.download_begin",
            Some(args),
        )
        .await
    }
}

/// Perform the Rex Control API rev 24 `hello` -> `welcome` handshake within 5 seconds.
async fn perform_control_handshake(
    ws: &mut RexWsStream,
    client_info: &ClientInfo,
    reconnect_token: Option<ReconnectToken>,
) -> Result<WelcomeMessage, ProtoError> {
    let hello = HelloMessage::new(client_info.clone(), reconnect_token);
    let hello_json = serde_json::to_string(&hello)?;
    if hello_json.len() >= MIN_COMPRESS_BYTES {
        return Err(ProtoError::Protocol(format!(
            "hello frame is {} bytes (must be < {MIN_COMPRESS_BYTES} bytes)",
            hello_json.len()
        )));
    }

    ws.send_message(Message::Text(hello_json.into())).await?;

    let frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            match ws.next_message().await {
                Some(Ok(Message::Text(text))) => return Ok(text),
                Some(Ok(Message::Ping(data))) => {
                    ws.send_message(Message::Pong(data)).await?;
                }
                Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(cf))) => {
                    let is_transient = cf.as_ref().is_none_or(|frame| {
                        matches!(u16::from(frame.code), 1001 | 1006 | 1012 | 1013)
                    });
                    if is_transient {
                        return Err(ProtoError::Transport(format!(
                            "transient control WS close during handshake: {cf:?}"
                        )));
                    }
                    return Err(ProtoError::Closed(format!(
                        "server closed control WS during handshake: {cf:?}"
                    )));
                }
                Some(Ok(other)) => {
                    return Err(ProtoError::Protocol(format!(
                        "unexpected non-text WS frame during handshake: {other:?}"
                    )));
                }
                Some(Err(err)) => return Err(ProtoError::Transport(err.to_string())),
                None => {
                    return Err(ProtoError::Transport(
                        "control WS dropped before welcome".into(),
                    ));
                }
            }
        }
    })
    .await
    .map_err(|_| ProtoError::Timeout("timed out waiting for control welcome".into()))??;

    match serde_json::from_str::<IncomingControlFrame>(frame.as_str())? {
        IncomingControlFrame::Welcome(welcome) => Ok(welcome),
        IncomingControlFrame::Response(resp) => {
            if let Some(err) = resp.error {
                Err(ProtoError::Rpc(err))
            } else {
                Err(ProtoError::Protocol(
                    "expected welcome frame, got response".into(),
                ))
            }
        }
        IncomingControlFrame::Event(_) => Err(ProtoError::Protocol(
            "expected welcome frame, got event".into(),
        )),
    }
}

struct ConnectedSession {
    ws: RexWsStream,
    epoch: u64,
    client_id: String,
    api_revision: u32,
    last_event_seq: u64,
    reconnect_token: Option<ReconnectToken>,
    pending: HashMap<String, oneshot::Sender<Result<RpcOutcome, ProtoError>>>,
}

/// Explicit state machine for the control WebSocket background actor (`ControlReconnect.tla`).
enum ControlActorState {
    Connected(ConnectedSession),
    Reconnecting {
        epoch: u64,
        lost_at: Instant,
        backoff: Duration,
        resume_token: Option<ReconnectToken>,
        attempt: u32,
        last_event_seq: u64,
    },
    Closed {
        reason: String,
        last_event_seq: u64,
    },
}

enum ConnectedExit {
    Shutdown,
    Disconnected { reason: String },
}

/// Returns `true` when a handshake failure is transient (timeout/transport) so a still-within-grace
/// `reconnect_token` should be preserved rather than discarded.
fn is_transient_handshake_error(err: &ProtoError) -> bool {
    matches!(err, ProtoError::Timeout(_) | ProtoError::Transport(_))
}

async fn run_control_actor(
    config: ControlConfig,
    mut actor_state: ControlActorState,
    mut priority_rx: mpsc::UnboundedReceiver<OutboundRpc>,
    mut normal_rx: mpsc::UnboundedReceiver<OutboundRpc>,
    mut shutdown_rx: mpsc::UnboundedReceiver<()>,
    notify_tx: mpsc::UnboundedSender<ControlNotification>,
    state: Arc<SharedState>,
) {
    loop {
        match actor_state {
            ControlActorState::Connected(mut sess) => {
                let mut prune_tick = tokio::time::interval(PENDING_PRUNE_INTERVAL);
                prune_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                let exit = loop {
                    tokio::select! {
                        biased;

                        // 1. Shutdown always wins immediately.
                        _ = shutdown_rx.recv() => {
                            let _ = sess.ws.close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "client shutdown".into(),
                            })).await;
                            break ConnectedExit::Shutdown;
                        }

                        // 2. Unordered fast-path priority lane (`client.reply`) is ALWAYS drained before normal RPCs.
                        Some(rpc) = priority_rx.recv() => {
                            if let Err(err) = send_rpc(&mut sess, rpc).await {
                                break ConnectedExit::Disconnected { reason: err.to_string() };
                            }
                        }

                        // 3. Incoming WebSocket frames (responses, events, keepalive pings).
                        msg = sess.ws.next_message() => {
                            match msg {
                                Some(Ok(Message::Text(text))) => {
                                    handle_incoming_text(
                                        text.as_str(),
                                        &mut sess,
                                        &notify_tx,
                                        &state,
                                    );
                                }
                                Some(Ok(Message::Ping(data))) => {
                                    if let Err(err) = sess.ws.send_message(Message::Pong(data)).await {
                                        break ConnectedExit::Disconnected {
                                            reason: format!("failed to send pong: {err}"),
                                        };
                                    }
                                }
                                Some(Ok(Message::Pong(_))) => {}
                                Some(Ok(Message::Close(cf))) => {
                                    let reason = cf
                                        .as_ref()
                                        .map(|c| format!("{} {}", u16::from(c.code), c.reason))
                                        .unwrap_or_else(|| "server close".into());
                                    break ConnectedExit::Disconnected { reason };
                                }
                                Some(Ok(Message::Binary(_))) => {
                                    tracing::warn!("ignoring unexpected binary frame on /api/control");
                                }
                                Some(Ok(Message::Frame(_))) => {}
                                Some(Err(err)) => {
                                    break ConnectedExit::Disconnected { reason: err.to_string() };
                                }
                                None => {
                                    break ConnectedExit::Disconnected {
                                        reason: "control socket EOF".into(),
                                    };
                                }
                            }
                        }

                        // 4. Normal RPC lane (ordered and regular methods).
                        Some(rpc) = normal_rx.recv() => {
                            if let Err(err) = send_rpc(&mut sess, rpc).await {
                                break ConnectedExit::Disconnected { reason: err.to_string() };
                            }
                        }

                        // 5. Periodic sweep drops timed-out/cancelled callers from `pending`.
                        _ = prune_tick.tick() => {
                            sess.pending.retain(|_, tx| !tx.is_closed());
                        }
                    }
                };

                match exit {
                    ConnectedExit::Shutdown => {
                        fail_all_pending(&mut sess.pending, "client shutdown");
                        drain_outbound_with_error(
                            &mut priority_rx,
                            &mut normal_rx,
                            "client shutdown",
                        );
                        actor_state = ControlActorState::Closed {
                            reason: "client shutdown".into(),
                            last_event_seq: sess.last_event_seq,
                        };
                    }
                    ConnectedExit::Disconnected { reason } => {
                        fail_all_pending(&mut sess.pending, &reason);
                        drain_outbound_with_error(&mut priority_rx, &mut normal_rx, &reason);
                        if !config.auto_reconnect {
                            actor_state = ControlActorState::Closed {
                                reason,
                                last_event_seq: sess.last_event_seq,
                            };
                        } else {
                            let has_resume_token = sess.reconnect_token.is_some();
                            let _ = state
                                .status_tx
                                .send_replace(ConnectionStatus::Reconnecting {
                                    epoch: sess.epoch,
                                    attempt: 0,
                                    has_resume_token,
                                    last_event_seq: sess.last_event_seq,
                                });
                            let _ = notify_tx.send(ControlNotification::Disconnected {
                                will_reconnect: true,
                                reason,
                            });
                            actor_state = ControlActorState::Reconnecting {
                                epoch: sess.epoch,
                                lost_at: Instant::now(),
                                backoff: Duration::from_millis(200),
                                resume_token: sess.reconnect_token,
                                attempt: 0,
                                last_event_seq: sess.last_event_seq,
                            };
                        }
                    }
                }
            }

            ControlActorState::Reconnecting {
                epoch,
                lost_at,
                mut backoff,
                mut resume_token,
                mut attempt,
                last_event_seq,
            } => {
                // Wait out backoff while immediately rejecting any late queued RPCs and honoring shutdown.
                let sleep = tokio::time::sleep(backoff);
                tokio::pin!(sleep);
                let mut cancelled = false;
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.recv() => {
                            cancelled = true;
                            break;
                        }
                        Some(rpc) = priority_rx.recv() => {
                            let _ = rpc.respond_to.send(Err(ProtoError::Closed(
                                "control connection reconnecting".into(),
                            )));
                        }
                        Some(rpc) = normal_rx.recv() => {
                            let _ = rpc.respond_to.send(Err(ProtoError::Closed(
                                "control connection reconnecting".into(),
                            )));
                        }
                        _ = &mut sleep => break,
                    }
                }
                if cancelled {
                    drain_outbound_with_error(&mut priority_rx, &mut normal_rx, "client shutdown");
                    actor_state = ControlActorState::Closed {
                        reason: "client shutdown".into(),
                        last_event_seq,
                    };
                    continue;
                }

                if lost_at.elapsed() >= config.reconnect_grace {
                    resume_token = None;
                }
                attempt = attempt.saturating_add(1);
                let _ = state
                    .status_tx
                    .send_replace(ConnectionStatus::Reconnecting {
                        epoch,
                        attempt,
                        has_resume_token: resume_token.is_some(),
                        last_event_seq,
                    });

                // Race shutdown directly against dial + handshake so shutdown() never stalls.
                let dial_and_handshake = async {
                    let mut new_ws = dial_websocket_path(
                        &config.endpoint,
                        ApiPath::Control,
                        CONTROL_SUBPROTOCOL,
                    )
                    .await?;
                    let welcome = perform_control_handshake(
                        &mut new_ws,
                        &config.client_info,
                        resume_token.clone(),
                    )
                    .await?;
                    Ok::<(RexWsStream, WelcomeMessage), ProtoError>((new_ws, welcome))
                };

                let attempt_outcome = tokio::select! {
                    biased;
                    _ = shutdown_rx.recv() => None,
                    res = dial_and_handshake => Some(res),
                };

                match attempt_outcome {
                    None => {
                        drain_outbound_with_error(
                            &mut priority_rx,
                            &mut normal_rx,
                            "client shutdown",
                        );
                        actor_state = ControlActorState::Closed {
                            reason: "client shutdown".into(),
                            last_event_seq,
                        };
                    }
                    Some(Ok((new_ws, welcome))) => {
                        // Reject any RPCs that slipped in during dial before epoch flips.
                        drain_outbound_with_error(
                            &mut priority_rx,
                            &mut normal_rx,
                            "control connection reconnected on new epoch",
                        );
                        if !welcome.client.resumed {
                            // Server issued a fresh session (e.g. restart or expired grace);
                            // clear cached view revisions so fresh rev=1 updates are never dropped.
                            state.clear_session_revisions();
                        }
                        let next_epoch = epoch.saturating_add(1);
                        let _ = state.status_tx.send_replace(ConnectionStatus::Connected {
                            epoch: next_epoch,
                            client_id: welcome.client.id.clone(),
                            api_revision: welcome.api_revision,
                            last_event_seq: 0,
                        });
                        let _ = notify_tx.send(ControlNotification::Connected {
                            client_id: welcome.client.id.clone(),
                            resumed: welcome.client.resumed,
                            api_revision: welcome.api_revision,
                            max_message_bytes: welcome.limits.max_message_bytes,
                        });
                        actor_state = ControlActorState::Connected(ConnectedSession {
                            ws: new_ws,
                            epoch: next_epoch,
                            client_id: welcome.client.id,
                            api_revision: welcome.api_revision,
                            last_event_seq: 0,
                            reconnect_token: welcome.client.reconnect_token,
                            pending: HashMap::new(),
                        });
                    }
                    Some(Err(err)) => {
                        if !is_transient_handshake_error(&err) {
                            tracing::warn!(
                                error = %err,
                                "control reconnect rejected; clearing reconnect_token for fresh retry"
                            );
                            resume_token = None;
                        } else {
                            tracing::debug!(
                                error = %err,
                                "transient control reconnect error; preserving reconnect_token within grace"
                            );
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                        actor_state = ControlActorState::Reconnecting {
                            epoch,
                            lost_at,
                            backoff,
                            resume_token,
                            attempt,
                            last_event_seq,
                        };
                    }
                }
            }

            ControlActorState::Closed {
                reason,
                last_event_seq,
            } => {
                let _ = state
                    .status_tx
                    .send_replace(ConnectionStatus::Closed { last_event_seq });
                let _ = notify_tx.send(ControlNotification::Disconnected {
                    will_reconnect: false,
                    reason,
                });
                return;
            }
        }
    }
}

async fn send_rpc(sess: &mut ConnectedSession, rpc: OutboundRpc) -> Result<(), ProtoError> {
    // Drop already-timed-out/cancelled callers or stale-epoch RPCs before touching the wire.
    if rpc.respond_to.is_closed() {
        tracing::debug!(id = %rpc.id, method = %rpc.method, "dropping canceled/timed-out RPC before send");
        return Ok(());
    }
    if rpc.enqueued_epoch != sess.epoch {
        let _ = rpc.respond_to.send(Err(ProtoError::Closed(
            "RPC enqueued on stale control connection epoch".into(),
        )));
        return Ok(());
    }

    // Opportunistically prune any previously timed-out entries from `pending`.
    sess.pending.retain(|_, tx| !tx.is_closed());

    let frame = ControlRequest {
        msg_type: "request",
        id: &rpc.id,
        method: &rpc.method,
        payload: rpc.payload,
    };
    let text = match serde_json::to_string(&frame) {
        Ok(t) => t,
        Err(err) => {
            let _ = rpc.respond_to.send(Err(ProtoError::Serde(err.to_string())));
            return Ok(());
        }
    };

    sess.pending.insert(rpc.id.clone(), rpc.respond_to);
    if let Err(err) = sess.ws.send_message(Message::Text(text.into())).await {
        if let Some(tx) = sess.pending.remove(&rpc.id) {
            let _ = tx.send(Err(ProtoError::Transport(err.to_string())));
        }
        return Err(err);
    }
    Ok(())
}

fn handle_incoming_text(
    text: &str,
    sess: &mut ConnectedSession,
    notify_tx: &mpsc::UnboundedSender<ControlNotification>,
    state: &Arc<SharedState>,
) {
    match serde_json::from_str::<IncomingControlFrame>(text) {
        Ok(IncomingControlFrame::Response(resp)) => {
            let resp_id = resp.id.clone();
            let resp_seq = resp.seq;
            if resp_seq > sess.last_event_seq {
                sess.last_event_seq = resp_seq;
                publish_connected_status(state, sess);
            }
            if let Some(tx) = sess.pending.remove(&resp_id) {
                match resp.into_body() {
                    Ok(ControlResponseBody::Err(err)) => {
                        let _ = tx.send(Err(ProtoError::Rpc(err)));
                    }
                    Ok(ControlResponseBody::Ok(payload)) => {
                        let _ = tx.send(Ok(RpcOutcome {
                            seq: resp_seq,
                            payload,
                        }));
                    }
                    Err(msg) => {
                        let _ = tx.send(Err(ProtoError::Protocol(msg.to_string())));
                    }
                }
            } else {
                tracing::debug!(id = %resp_id, "received response for unknown/timed-out request");
            }
        }
        Ok(IncomingControlFrame::Event(ev_frame)) => {
            if ev_frame.seq > sess.last_event_seq {
                sess.last_event_seq = ev_frame.seq;
                publish_connected_status(state, sess);
            }
            match ServerEvent::from_raw(ev_frame.payload) {
                Ok(event) => {
                    let _ = notify_tx.send(ControlNotification::Event {
                        seq: ev_frame.seq,
                        event: Box::new(event),
                    });
                }
                Err(err) => {
                    tracing::warn!(seq = ev_frame.seq, error = %err, "failed to decode server event");
                }
            }
        }
        Ok(IncomingControlFrame::Welcome(_)) => {
            tracing::warn!("unexpected duplicate welcome frame on control connection");
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to parse incoming control JSON frame");
        }
    }
}

fn publish_connected_status(state: &SharedState, sess: &ConnectedSession) {
    let _ = state.status_tx.send_replace(ConnectionStatus::Connected {
        epoch: sess.epoch,
        client_id: sess.client_id.clone(),
        api_revision: sess.api_revision,
        last_event_seq: sess.last_event_seq,
    });
}

fn fail_all_pending(
    pending: &mut HashMap<String, oneshot::Sender<Result<RpcOutcome, ProtoError>>>,
    reason: &str,
) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(ProtoError::Closed(reason.to_string())));
    }
}

fn drain_outbound_with_error(
    priority_rx: &mut mpsc::UnboundedReceiver<OutboundRpc>,
    normal_rx: &mut mpsc::UnboundedReceiver<OutboundRpc>,
    reason: &str,
) {
    while let Ok(rpc) = priority_rx.try_recv() {
        let _ = rpc
            .respond_to
            .send(Err(ProtoError::Closed(reason.to_string())));
    }
    while let Ok(rpc) = normal_rx.try_recv() {
        let _ = rpc
            .respond_to
            .send(Err(ProtoError::Closed(reason.to_string())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::Role;

    /// Proves that `reply_fast` (`client.reply`) executes concurrently over the unordered fast-path
    /// lane while an ordered `client.action` is stalled awaiting a `rex.ui` prompt answer.
    #[tokio::test]
    async fn unordered_client_reply_does_not_block_behind_in_flight_client_action() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let client_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None)
                .await;
        let mut server_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None)
                .await;

        let server_task = tokio::spawn(async move {
            // 1. Expect hello
            let hello_msg = server_ws.next().await.unwrap().unwrap();
            let hello: Value = serde_json::from_str(hello_msg.to_text().unwrap()).unwrap();
            assert_eq!(hello["type"], "hello");
            assert_eq!(hello["api_revision"], 24);
            assert_eq!(hello["client"]["kind"], "app");

            // 2. Send welcome
            server_ws
                .send(Message::Text(
                    serde_json::json!({
                        "type": "welcome",
                        "protocol": "rex.control.v1",
                        "limits": { "max_message_bytes": 1048576 },
                        "carriers": [],
                        "client": {
                            "id": "client:test-1",
                            "reconnect_token": "tok1234567890123456789",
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

            // 3. Expect client.action request (do NOT reply yet — hold it open waiting for prompt!)
            let action_msg = server_ws.next().await.unwrap().unwrap();
            let action_req: Value = serde_json::from_str(action_msg.to_text().unwrap()).unwrap();
            assert_eq!(action_req["method"], "client.action");
            let action_id = action_req["id"].as_str().unwrap().to_string();

            // 4. Push client_prompt_requested while client.action is still pending
            server_ws
                .send(Message::Text(
                    serde_json::json!({
                        "type": "event",
                        "seq": 1,
                        "payload": {
                            "type": "client_prompt_requested",
                            "payload": {
                                "call_id": "prompt-99",
                                "action": "t3_rename",
                                "timeout_ms": 30000,
                                "prompt": {
                                    "kind": "input",
                                    "title": "Rename Thread"
                                }
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            // 5. Expect unordered client.reply to arrive IMMEDIATELY while client.action is blocked!
            let reply_msg = server_ws.next().await.unwrap().unwrap();
            let reply_req: Value = serde_json::from_str(reply_msg.to_text().unwrap()).unwrap();
            assert_eq!(reply_req["method"], "client.reply");
            assert_eq!(reply_req["payload"]["call_id"], "prompt-99");
            assert_eq!(reply_req["payload"]["result"]["text"], "New Title");
            let reply_id = reply_req["id"].as_str().unwrap().to_string();

            // 6. Respond to client.reply, then unblock and respond to client.action
            server_ws
                .send(Message::Text(
                    serde_json::json!({
                        "type": "response",
                        "id": reply_id,
                        "seq": 2,
                        "payload": {}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            server_ws
                .send(Message::Text(
                    serde_json::json!({
                        "type": "response",
                        "id": action_id,
                        "seq": 3,
                        "payload": {
                            "result": {"renamed": true},
                            "client_actions": []
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });

        let mut cfg = ControlConfig::new(RexEndpoint::parse("unix:///tmp/mock.sock").unwrap());
        cfg.auto_reconnect = false;

        let (client, welcome, mut events) =
            ControlClient::connect_with_stream(cfg, RexWsStream::from_duplex(client_ws))
                .await
                .unwrap();
        assert_eq!(welcome.client.id, "client:test-1");
        assert_eq!(client.api_revision(), 24);

        // Drain initial Connected notification
        let first = events.recv().await.unwrap();
        assert!(matches!(first, ControlNotification::Connected { .. }));

        // Spawn blocking ordered client.action concurrently
        let action_client = client.clone();
        let action_fut = tokio::spawn(async move {
            action_client
                .client_action(&ClientActionRequest {
                    action: "t3_rename".into(),
                    args: None,
                    origin: Some("key".into()),
                    session_id: Some("session:1".into()),
                    block_id: None,
                    servers: None,
                    server: None,
                })
                .await
        });

        // Receive client_prompt_requested while action_fut is STILL awaiting!
        let ev = events.recv().await.unwrap();
        let call_id = match ev {
            ControlNotification::Event { seq: 1, event } => match *event {
                ServerEvent::ClientPromptRequested(req) => req.call_id,
                other => panic!("expected ClientPromptRequested, got {other:?}"),
            },
            other => panic!("expected Event(seq=1), got {other:?}"),
        };

        // Reply on fast-path lane while client.action is still in-flight!
        let reply_seq = client
            .reply_fast(&ClientReplyRequest::prompt_text(call_id, "New Title"))
            .await
            .unwrap();
        assert_eq!(reply_seq, 2);

        // Now client.action unblocks and completes!
        let (action_res, action_seq) = action_fut.await.unwrap().unwrap();
        assert_eq!(action_seq, 3);
        assert_eq!(action_res.result.unwrap()["renamed"], true);
        assert_eq!(client.last_event_seq(), 3);

        // Verify revision gating helper
        assert!(client.should_fetch_view("session:1", 5));
        client.record_view_revision("session:1", 5);
        assert!(!client.should_fetch_view("session:1", 4));
        assert!(!client.should_fetch_view("session:1", 5));
        assert!(client.should_fetch_view("session:1", 6));

        client.shutdown();
        server_task.await.unwrap();
    }
}
