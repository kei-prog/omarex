//! Async Tokio multi-host orchestrator driving `rex_proto::ControlClient`,
//! per-block `TerminalDataStream` tasks (with `RESUME` + `GHOSTSNP` boundary detection +
//! nonce-verified `RexApcFramer`), chunked file transfers, `omarchy-theme` live watchers,
//! and D-Bus `DesktopNotifier`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use omarchy_theme::{
    DesktopNotifier, MaterialStyle, MuteFilter, NotificationRequest, NotificationTarget,
    ThemeEvent, ThemeRuntimeHandles, start_live_watchers,
};
use rex_proto::types::{
    BlockCloseRequest, BlockCreateSpec, BlockEventRequest, BlockInputEvent, ClientActionRequest,
    ClientActionResponse, ClientCallRequestedEvent, ClientKeyRequest, ClientKeymapRequest,
    ClientKeymapResponse, ClientListResponse, ClientPerformRequestedEvent, ClientPromptEndedEvent,
    ClientPromptRequestedEvent, ClientReplyRequest, DataConnectRequest, DataTicketSpec,
    DirEntry as ProtoDirEntry, HostsListResponse, LayoutCreateSpec, ListDirStatus, OwnMode,
    ServerEvent, ServerStatus, ServerStopRequest, ServerVersionResponse, SessionBootstrapRequest,
    SessionBootstrapResponse, SessionCreateRequest, SessionDisownBlockRequest,
    SessionFloatBlockRequest, SessionNewBlockRequest, SessionNewLayerRequest,
    SessionNewSplitRequest, SessionNewWindowRequest, SessionOwnBlockRequest,
    SessionResizeLayerRequest, SessionResizePaneRequest, SessionSetLayerStateRequest,
    SessionSwapBlocksRequest, SessionTransferWindowRequest, SessionView, SessionZoomBlockRequest,
    TailscaleEnableRequest, TailscaleStatus, TerminalBlobReadArgs, TerminalClipboardReadArgs,
    TerminalListDirArgs, TerminalListDirResponse, TerminalPortsResponse, TerminalResizeArgs,
    TerminalSetThemeArgs, TunnelDialOptions,
};
use rex_proto::{
    BytesDataStream, ControlClient, ControlConfig, ControlNotification, DEFAULT_MAX_DOWNLOAD_BYTES,
    DataCloseAction, DataWelcome, DownloadResult, FramedChunk, RecoveryOutcome, RexApcFramer,
    RexControlMessage, RexEndpoint, TerminalDataStream, TerminalStreamChunk, TransferProgress,
    UploadBatch, UploadResult, download_file, upload_file,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::config::SavedHost;
use crate::workspace::{BlockKey, HydratedBlockMeta};

/// Host ID assigned to the default local Unix-socket Rex server.
pub const LOCAL_HOST_ID: &str = "local";

const GHOSTSNP_MAGIC: &[u8; 8] = b"GHOSTSNP";
const GHOSTSNP_TAG_FINISH: u16 = 6;

/// Bounded exponential backoff policy for transient initial host dial failures
/// (e.g., Tailscale/TLS timeout or a remote host still waking from sleep at startup).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialDialRetryConfig {
    /// Whether transient initial dial failures automatically retry in the background.
    pub enabled: bool,
    /// Delay before the first retry after an initial dial failure.
    pub initial_backoff: Duration,
    /// Upper bound on the exponential retry delay.
    pub max_backoff: Duration,
}

impl Default for InitialDialRetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(10),
        }
    }
}

impl InitialDialRetryConfig {
    /// Disables automatic retries on initial dial failures (e.g., for headless fail-fast renders).
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        }
    }
}

/// Startup configuration for [`HostManager`].
pub struct HostManagerConfig {
    /// Local Rex socket endpoint (defaults to `Some(RexEndpoint::discover_default())`).
    pub local_endpoint: Option<RexEndpoint>,
    /// Saved remote hosts from [`crate::config::UserSettings::saved_hosts`].
    pub saved_hosts: Vec<SavedHost>,
    /// Optional preferred session ID for initial `session.bootstrap` on the local host.
    pub preferred_local_session_id: Option<String>,
    /// Optional client label advertised in `hello.client.label`.
    pub client_label: Option<String>,
    /// Initial `client.keymap` registration payload (client actions & defaults).
    pub initial_keymap_request: ClientKeymapRequest,
    /// Start `omarchy_theme::start_live_watchers` (`inotify` + Hyprland `.socket2.sock`).
    pub start_theme_watchers: bool,
    /// Connect D-Bus `DesktopNotifier` (`org.freedesktop.Notifications`).
    pub start_notifier: bool,
    /// Window surface material passed to live theme watchers.
    pub material: MaterialStyle,
    /// Optional UI wakeup hook (e.g., `winit::event_loop::EventLoopProxy`) invoked whenever a
    /// [`RuntimeEvent`] is queued.
    pub wake_ui: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Retry policy when an initial `ControlClient::connect` fails transiently.
    pub initial_dial_retry: InitialDialRetryConfig,
}

impl Default for HostManagerConfig {
    fn default() -> Self {
        Self {
            local_endpoint: Some(RexEndpoint::discover_default()),
            saved_hosts: Vec::new(),
            preferred_local_session_id: None,
            client_label: None,
            initial_keymap_request: ClientKeymapRequest::default(),
            start_theme_watchers: true,
            start_notifier: true,
            material: MaterialStyle::Classic,
            wake_ui: None,
            initial_dial_retry: InitialDialRetryConfig::default(),
        }
    }
}

/// Non-blocking commands sent from the GUI/main thread to [`HostManager`].
#[derive(Debug)]
pub enum HostCommand {
    /// Connect a new Rex host (or reconnect if disconnected).
    AddHost {
        host_id: String,
        label: String,
        endpoint: RexEndpoint,
        preferred_session_id: Option<String>,
    },
    /// Disconnect and tear down all streams belonging to `host_id`.
    RemoveHost { host_id: String },
    /// Attach to a session and fetch its authoritative `SessionView`.
    SelectSession { host_id: String, session_id: String },
    /// Fetch the latest `SessionView` (caller deduplicates via `WorkspaceState`).
    FetchView { host_id: String, session_id: String },
    /// Hydrate `program_status` (and fallback `pwd`/`process`) for a batch of blocks off-thread
    /// in parallel and emit a single coalesced [`RuntimeEvent::SessionMetadataHydrated`].
    HydrateSessionMetadata {
        host_id: String,
        session_id: String,
        block_ids: Vec<String>,
    },
    /// Claim block ownership (`OwnMode::Request` or `OwnMode::Take`).
    OwnBlock {
        host_id: String,
        session_id: String,
        block_ids: Option<Vec<String>>,
        mode: OwnMode,
    },
    /// Release block ownership.
    DisownBlock {
        host_id: String,
        session_id: String,
        block_ids: Option<Vec<String>>,
    },
    /// Raw UTF-8 write directly to PTY (`com.superlogical.terminal.write`).
    TerminalWrite {
        host_id: String,
        session_id: String,
        block_id: String,
        data: String,
    },
    /// Resize terminal block (`com.superlogical.terminal.resize`).
    TerminalResize {
        host_id: String,
        session_id: String,
        block_id: String,
        args: TerminalResizeArgs,
    },
    /// Push Omarchy terminal colors & explicit Mode 2031 scheme (`com.superlogical.terminal.set_theme`).
    SetTheme {
        host_id: String,
        session_id: String,
        block_id: String,
        args: TerminalSetThemeArgs,
    },
    /// Direct block input event (`paste`, `mouse`, `wheel`, `focus`, `key`).
    BlockEvent {
        host_id: String,
        session_id: String,
        block_id: String,
        event: BlockInputEvent,
    },
    /// Execute a server Lua or block action (`client.action`).
    ClientAction {
        host_id: String,
        request: ClientActionRequest,
    },
    /// Send a keypress giving server Lua bindings first chance (`client.key`).
    ClientKey {
        host_id: String,
        request: ClientKeyRequest,
    },
    /// **Prioritized unordered fast-path** reply (`client.reply` via `ControlClient::reply_fast`).
    ClientReply {
        host_id: String,
        request: ClientReplyRequest,
    },
    /// Re-fetch merged `client.keymap` (e.g., after `keymap_changed`).
    RefreshKeymap {
        host_id: String,
        request: ClientKeymapRequest,
    },
    /// Trigger `server.config_reload`.
    ReloadConfig { host_id: String },
    /// Split pane (`session.new_split`).
    SplitPane {
        host_id: String,
        request: SessionNewSplitRequest,
    },
    /// Close block (`block.close`).
    CloseBlock {
        host_id: String,
        session_id: String,
        block_id: String,
        undoable: bool,
    },
    /// Close window (`session.close_window`).
    CloseWindow {
        host_id: String,
        session_id: String,
        window_id: String,
        undoable: bool,
    },
    /// Create new window (`session.new_window`).
    NewWindow {
        host_id: String,
        request: SessionNewWindowRequest,
        origin_window_id: Option<u64>,
    },
    /// Create new session (`session.create`).
    NewSession {
        host_id: String,
        request: SessionCreateRequest,
        open_in_new_window: bool,
        origin_window_id: Option<u64>,
    },
    /// Transfer an existing window/tab into a fresh attached session for tear-off to a new OS window.
    TransferTabToNewWindow {
        host_id: String,
        source_session_id: String,
        window_id: String,
        block_ids: Vec<String>,
    },
    /// Create a dedicated ephemeral session for `-e <cmd>` execution and attach immediately.
    CreateCommandSession {
        host_id: String,
        request: SessionCreateRequest,
        origin_window_id: Option<u64>,
    },
    /// Destroy a session (`session.destroy`), used to clean up ephemeral `-e` sessions.
    DestroySession { host_id: String, session_id: String },
    /// Focus window (`session.focus_window`).
    FocusWindow {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    /// Focus block (`session.focus_block`).
    FocusBlock {
        host_id: String,
        session_id: String,
        block_id: String,
    },
    /// Undo last close (`client.undo_close`).
    UndoClose { host_id: String, session_id: String },
    /// Rename session (`session.set_label`).
    RenameSession {
        host_id: String,
        session_id: String,
        label: String,
    },
    /// Rename window (`session.set_window_label`).
    RenameWindow {
        host_id: String,
        session_id: String,
        window_id: String,
        label: String,
    },
    /// Rename block (`session.set_block_label`).
    RenameBlock {
        host_id: String,
        session_id: String,
        block_id: String,
        label: String,
    },
    /// Float block into a floating layer (`session.float_block`).
    FloatBlock {
        host_id: String,
        request: SessionFloatBlockRequest,
    },
    /// Move a block (or dock a floating block) beside an anchor block (`session.move_block`).
    MoveBlock {
        host_id: String,
        session_id: String,
        block_id: String,
        anchor_block_id: String,
        direction: String,
        side: String,
        ratio: Option<f64>,
    },
    /// Swap two blocks in place (`session.swap_blocks`).
    SwapBlocks {
        host_id: String,
        request: SessionSwapBlocksRequest,
    },
    /// Dock a floating block when its window's tiled layer is empty by creating a temporary
    /// tiled window/anchor, moving the block in, and closing the temporary block.
    DockFloatingBlock {
        host_id: String,
        session_id: String,
        block_id: String,
        window_label: Option<String>,
        before_window_id: Option<String>,
    },
    /// Reorder a window within its session (`session.move_window`).
    MoveWindow {
        host_id: String,
        session_id: String,
        window_id: String,
        before_window_id: Option<String>,
    },
    /// Create a new floating layer (`session.new_layer`).
    NewLayer {
        host_id: String,
        request: SessionNewLayerRequest,
    },
    /// Update floating layer state (`normal`, `minimized`, `maximized`).
    SetLayerState {
        host_id: String,
        request: SessionSetLayerStateRequest,
    },
    /// Resize tiled split ratio (`session.resize_pane`).
    ResizePane {
        host_id: String,
        request: SessionResizePaneRequest,
    },
    /// Move/resize floating layer (`session.resize_layer`).
    ResizeLayer {
        host_id: String,
        request: SessionResizeLayerRequest,
    },
    /// Toggle or set pane zoom (`session.zoom_block`).
    ZoomBlock {
        host_id: String,
        request: SessionZoomBlockRequest,
    },
    /// Stream-upload a local file (`upload_begin` + `rex.data.bytes.v1`).
    UploadFile {
        host_id: String,
        session_id: String,
        block_id: String,
        transfer_id: String,
        local_path: PathBuf,
        batch: Option<UploadBatch>,
    },
    /// Stream-download a remote file into `cache_dir` (`download_begin` + `rex.data.bytes.v1`).
    DownloadFile {
        host_id: String,
        session_id: String,
        block_id: String,
        transfer_id: String,
        remote_path: String,
        cache_dir: PathBuf,
        if_none_match: Option<String>,
        max_bytes: Option<u64>,
    },
    /// Open (or reuse) a `/api/data` `rex.data.terminal.v1` stream for a block.
    OpenBlockStream {
        host_id: String,
        session_id: String,
        block_id: String,
        /// Optional pre-issued ticket from `session.bootstrap.data_tickets`.
        ticket: Option<String>,
    },
    /// Cleanly close a single block's `/api/data` stream (WS status `1000`).
    CloseBlockStream {
        host_id: String,
        session_id: String,
        block_id: String,
    },
    /// Cleanly close all `/api/data` streams belonging to an LRU-evicted cold session
    /// (and optionally call `session.disown_block`).
    EvictSessionStreams {
        host_id: String,
        session_id: String,
        disown: bool,
    },
    /// List directory entries on local or remote block (`com.superlogical.terminal.list_dir`).
    ListDir {
        key: BlockKey,
        path: String,
        prefix: Option<String>,
        files: bool,
        limit: u32,
        request_id: u64,
    },
    /// Paginated OSC 52 clipboard read (`com.superlogical.terminal.clipboard_read`).
    ReadClipboard {
        key: BlockKey,
        clipboard_id: u64,
        expected_bytes: u64,
    },
    /// Snapshot listening TCP ports (`com.superlogical.terminal.ports`).
    ListPorts { key: BlockKey },
    /// Paginated large `ports_changed` JSON blob read (`com.superlogical.terminal.blob_read`).
    ReadPortsBlob { key: BlockKey, blob_id: u64 },
    /// Bind a local loopback listener and open a `com.superlogical.tunnel.dial` forwarder.
    StartPortTunnel {
        tunnel_id: u64,
        key: BlockKey,
        remote_host: String,
        remote_port: u16,
    },
    /// Tear down a local tunnel listener and close its detached Rex tunnel block.
    StopPortTunnel {
        host_id: String,
        session_id: String,
        tunnel_block_id: Option<String>,
        tunnel_id: u64,
    },
    /// Send an interactive desktop notification via D-Bus (`org.freedesktop.Notifications`).
    SendNotification(NotificationRequest),
    /// Fetch fresh `server.status` (including Tailscale & HTTPS readiness) for `host_id`.
    RefreshServerStatus { host_id: String },
    /// Enable (or update `allow_tailnet_members` on) the local Rex server's built-in Tailscale node.
    EnableTailscale {
        host_id: String,
        allow_tailnet_members: bool,
    },
    /// Disable the local Rex server's built-in Tailscale node (keeps saved sign-in).
    DisableTailscale { host_id: String },
    /// Request a Tailscale browser sign-in URL (`server.tailscale.login`).
    LoginTailscale { host_id: String },
    /// Stop the local Rex server via `server.stop` and close the local client cleanly.
    StopLocalServer { host_id: String, if_idle: bool },
    /// Start the local Rex server (via user systemd unit if enabled, else `rex server start`)
    /// and dial the local endpoint once ready.
    StartLocalServer { host_id: String },
    /// Gracefully stop the local Rex server, wait for shutdown, restart it, and reconnect.
    RestartLocalServer { host_id: String },
    /// Re-dial the local Rex server endpoint without spawning a new server process.
    ReconnectLocalServer { host_id: String },
    /// Shut down all host connections, data streams, and background tasks cleanly.
    Shutdown,
}

/// Typed events emitted from [`HostManager`] to the GUI/main thread.
#[derive(Debug)]
pub enum RuntimeEvent {
    HostConnected {
        host_id: String,
        client_id: String,
        resumed: bool,
        api_revision: u32,
    },
    HostDisconnected {
        host_id: String,
        will_reconnect: bool,
        reason: String,
    },
    HostError {
        host_id: String,
        context: String,
        message: String,
    },
    BootstrapReady {
        host_id: String,
        bootstrap: Box<SessionBootstrapResponse>,
        seq: u64,
    },
    /// Connected clients snapshot (emitted during bootstrap so multi-window launches can see
    /// which sessions are already attached by another live app window).
    ClientsListed {
        host_id: String,
        clients: ClientListResponse,
    },
    SessionViewUpdated {
        host_id: String,
        session_id: String,
        view: Box<SessionView>,
        seq: u64,
    },
    /// A `session.view` or `session.attach` fetch failed so the controller can reset
    /// `view_fetch_in_flight` (and evict the session cleanly when `session_not_found` is true).
    SessionViewFetchFailed {
        host_id: String,
        session_id: String,
        session_not_found: bool,
    },
    /// Interactive session created by this client and immediately attached with its initial view.
    SessionCreatedAndAttached {
        host_id: String,
        session_id: String,
        view: Box<SessionView>,
        seq: u64,
        open_in_new_window: bool,
        origin_window_id: Option<u64>,
    },
    /// Emitted immediately before `session.transfer_window` so the controller preserves
    /// `PaneRuntime` and active tunnels if Rex delivers `BlockClosed` on the source session first.
    TabTransferStarting {
        host_id: String,
        source_session_id: String,
        target_session_id: String,
        window_id: String,
        block_ids: Vec<String>,
    },
    /// Window/tab transferred to a newly created & attached target session for multi-window tear-off.
    TabTransferredToNewWindow {
        host_id: String,
        source_session_id: String,
        target_session_id: String,
        window_id: String,
        target_view: Box<SessionView>,
        source_view: Option<Box<SessionView>>,
        seq: u64,
    },
    /// Emitted if `session.transfer_window` (or post-transfer view fetch) fails after `TabTransferStarting`.
    TabTransferFailed {
        host_id: String,
        source_session_id: String,
        window_id: String,
        block_ids: Vec<String>,
    },
    /// New window/tab created by this client inside `session_id` (with fresh view if fetched).
    WindowCreated {
        host_id: String,
        session_id: String,
        window_id: String,
        block_ids: Vec<String>,
        view: Option<Box<SessionView>>,
        seq: u64,
        origin_window_id: Option<u64>,
    },
    /// Dedicated ephemeral command session created & attached for `-e <cmd>` launches.
    CommandSessionReady {
        host_id: String,
        session_id: String,
        view: Box<SessionView>,
        origin_window_id: Option<u64>,
    },
    /// Single coalesced batch of initial per-block metadata (`program_status`, `pwd`, `process`)
    /// fetched concurrently off the UI thread.
    SessionMetadataHydrated {
        host_id: String,
        session_id: String,
        blocks: Vec<HydratedBlockMeta>,
    },
    KeymapUpdated {
        host_id: String,
        keymap: Box<ClientKeymapResponse>,
        seq: u64,
    },
    HostsListUpdated {
        host_id: String,
        hosts: HostsListResponse,
    },
    /// General Rex control/session/block event (preserving monotonic `seq`).
    ControlEvent {
        host_id: String,
        seq: u64,
        event: Box<ServerEvent>,
    },
    /// First-class `rex.ui` interactive prompt request (`input` or `pick`).
    PromptRequested {
        host_id: String,
        seq: u64,
        request: Box<ClientPromptRequestedEvent>,
    },
    /// First-class `rex.ui` prompt cancellation/completion notice.
    PromptEnded {
        host_id: String,
        seq: u64,
        event: ClientPromptEndedEvent,
    },
    /// Server-pushed client action request (`session.select`, `pane.paste`, etc.).
    PerformRequested {
        host_id: String,
        seq: u64,
        request: Box<ClientPerformRequestedEvent>,
    },
    /// Multi-server Lua action proxy request (must reply within 10s via `ClientReply`).
    CallRequested {
        host_id: String,
        seq: u64,
        request: ClientCallRequestedEvent,
    },
    /// Result of a `client.action` RPC (including inline `client_actions` queue).
    ClientActionCompleted {
        host_id: String,
        action: String,
        response: ClientActionResponse,
        seq: u64,
    },
    /// Per-block `/api/data` terminal stream event (snapshot chunks, live VT, verified `rex1;` APCs).
    DataStream(DataStreamEvent),
    /// Upload/download progress tick.
    TransferProgress {
        host_id: String,
        session_id: String,
        block_id: String,
        transfer_id: String,
        progress: TransferProgress,
    },
    /// Upload completed or failed.
    UploadFinished {
        host_id: String,
        session_id: String,
        block_id: String,
        transfer_id: String,
        result: Result<UploadResult, String>,
    },
    /// Download completed or failed.
    DownloadFinished {
        host_id: String,
        session_id: String,
        block_id: String,
        transfer_id: String,
        result: Result<DownloadResult, String>,
    },
    /// Live Omarchy theme or Hyprland rounding change.
    ThemeChanged(ThemeEvent),
    /// User clicked a desktop notification or its `"Open"` action button.
    NotificationClicked(NotificationTarget),
    /// Directory listing result for File/Dir-Picker (`F16`).
    DirListed {
        key: BlockKey,
        request_id: u64,
        result: Result<TerminalListDirResponse, String>,
    },
    /// Chunked OSC 52 remote clipboard read completed (`F18`).
    ClipboardReadFinished {
        key: BlockKey,
        id: u64,
        result: Result<String, String>,
    },
    /// Listening ports snapshot or `blob_read` result (`F19`).
    PortsListed {
        key: BlockKey,
        result: Result<TerminalPortsResponse, String>,
    },
    /// Remote port-forward tunnel listener bound and `com.superlogical.tunnel.dial` created (`F19`).
    TunnelStarted {
        tunnel_id: u64,
        key: BlockKey,
        tunnel_block_id: String,
        remote_port: u16,
        local_port: u16,
    },
    /// Port-forward tunnel creation failed (`F19`).
    TunnelFailed {
        tunnel_id: u64,
        key: BlockKey,
        remote_port: u16,
        error: String,
    },
    /// Fresh `server.status` snapshot returned for `host_id` (used by Connect iOS Settings tab).
    ServerStatusRefreshed {
        host_id: String,
        result: Result<Box<ServerStatus>, String>,
    },
    /// Completion of `server.tailscale.{enable,disable,login}` RPC.
    TailscaleActionFinished {
        host_id: String,
        action: String,
        result: Result<TailscaleStatus, String>,
    },
    /// Server build/version metadata fetched via `server.version`.
    ServerVersionLoaded {
        host_id: String,
        version: ServerVersionResponse,
    },
    /// Completion of local server lifecycle action (`"stop"`, `"start"`, `"restart"`, `"reload_config"`).
    ServerLifecycleFinished {
        host_id: String,
        action: String,
        result: Result<String, String>,
    },
}

/// Payload carried by [`RuntimeEvent::DataStream`].
#[derive(Debug, Clone)]
pub struct DataStreamEvent {
    pub host_id: String,
    pub session_id: String,
    pub block_id: String,
    pub kind: DataStreamEventKind,
}

/// Lifecycle & payload events for a single block's `rex.data.terminal.v1` stream.
#[derive(Debug, Clone)]
pub enum DataStreamEventKind {
    /// Initial `HELLO` -> `WELCOME` succeeded (`channel_nonce` established).
    Opened { welcome: DataWelcome },
    /// Phase 1 raw `GHOSTSNP` v1 binary snapshot chunk (untouched; feed directly to `vt_engine::SnapshotDecoder`).
    SnapshotChunk { bytes: Bytes, bytes_received: u64 },
    /// Exact `FINISH` record of `GHOSTSNP` v1 reached; all subsequent chunks are Phase 2 live VT + `rex1;` APCs.
    SnapshotComplete { snapshot_bytes: u64 },
    /// Phase 2 raw live VT bytes (with authenticated `rex1;` APCs extracted and Kitty Graphics untouched).
    LiveVtChunk { bytes: Bytes, bytes_received: u64 },
    /// Nonce-verified in-band Rex control APC (`resize`, `theme`, `child_exited`).
    RexApc(RexControlMessage),
    /// Stream seamlessly resumed via `RESUME` at exact `bytes_received` (no snapshot reset needed).
    Resumed {
        bytes_received: u64,
        welcome: DataWelcome,
    },
    /// Stream reopened with a fresh ticket; caller MUST reset its `SnapshotDecoder` and `channel_nonce`.
    ReopenedFreshSnapshot { welcome: DataWelcome },
    /// Stream ended permanently (`1000`, `4000`, `1008`, or explicit close).
    Closed { action: DataCloseAction },
    /// Fatal stream error.
    Error { message: String },
}

/// Cloneable UI-facing handle to the background [`HostManager`] Tokio actor.
#[derive(Clone)]
pub struct HostManager {
    cmd_tx: mpsc::UnboundedSender<HostCommand>,
}

impl std::fmt::Debug for HostManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostManager").finish_non_exhaustive()
    }
}

impl HostManager {
    /// Spawn the multi-host background runtime onto the current Tokio runtime.
    pub fn spawn(config: HostManagerConfig) -> (Self, mpsc::UnboundedReceiver<RuntimeEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();

        let emitter = EventEmitter {
            tx: ev_tx,
            wake_ui: config.wake_ui.clone(),
        };

        tokio::spawn(async move {
            run_host_manager(config, cmd_rx, emitter).await;
        });

        (Self { cmd_tx }, ev_rx)
    }

    /// Enqueue a non-blocking command for the background orchestrator.
    pub fn send(&self, cmd: HostCommand) -> Result<(), Box<HostCommand>> {
        self.cmd_tx.send(cmd).map_err(|e| Box::new(e.0))
    }

    /// Request a clean shutdown of all hosts, streams, and watchers.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(HostCommand::Shutdown);
    }
}

#[derive(Clone)]
struct EventEmitter {
    tx: mpsc::UnboundedSender<RuntimeEvent>,
    wake_ui: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl EventEmitter {
    fn emit(&self, event: RuntimeEvent) {
        if self.tx.send(event).is_ok()
            && let Some(wake) = &self.wake_ui
        {
            wake();
        }
    }
}

/// Exact `O(1)` streaming boundary detector for Ghostty `GHOSTSNP` v1 snapshots.
///
/// Format (`docs/protocol-spec.md §4.2`):
/// - Header (10 bytes): `b"GHOSTSNP"` (8 B) + `version: u16 LE` (2 B)
/// - Records: `[tag: u16 LE][payload_len: u32 LE][crc32c: u32 LE][payload (payload_len B)]`
/// - Snapshot terminates immediately after the payload of record `tag == 6 (FINISH)`.
#[derive(Debug, Clone)]
pub struct GhostSnpBoundaryScanner {
    phase: BoundaryPhase,
    total_snapshot_bytes: u64,
}

#[derive(Debug, Clone)]
enum BoundaryPhase {
    Header {
        buf: [u8; 10],
        filled: usize,
    },
    RecordHeader {
        buf: [u8; 10],
        filled: usize,
    },
    RecordPayload {
        tag: u16,
        remaining: u64,
    },
    Finished,
    /// Fallback if stream did not start with `GHOSTSNP` magic.
    PassthroughLive,
}

impl Default for GhostSnpBoundaryScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl GhostSnpBoundaryScanner {
    pub fn new() -> Self {
        Self {
            phase: BoundaryPhase::Header {
                buf: [0u8; 10],
                filled: 0,
            },
            total_snapshot_bytes: 0,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(
            self.phase,
            BoundaryPhase::Finished | BoundaryPhase::PassthroughLive
        )
    }

    /// Split `chunk` at the exact `GHOSTSNP` `FINISH` record boundary.
    ///
    /// Returns `(snapshot_part, live_vt_part, finished_snapshot_byte_count)`.
    pub fn scan_split<'a>(&mut self, chunk: &'a [u8]) -> (&'a [u8], &'a [u8], Option<u64>) {
        if self.is_finished() {
            return (&[], chunk, None);
        }

        let mut offset = 0usize;
        while offset < chunk.len() {
            match &mut self.phase {
                BoundaryPhase::Header { buf, filled } => {
                    let take = (10 - *filled).min(chunk.len() - offset);
                    buf[*filled..*filled + take].copy_from_slice(&chunk[offset..offset + take]);
                    *filled += take;
                    offset += take;
                    if *filled == 10 {
                        let version = u16::from_le_bytes([buf[8], buf[9]]);
                        if &buf[0..8] == GHOSTSNP_MAGIC && version == 1 {
                            self.total_snapshot_bytes += 10;
                            self.phase = BoundaryPhase::RecordHeader {
                                buf: [0u8; 10],
                                filled: 0,
                            };
                        } else {
                            // Not a GHOSTSNP v1 stream; treat entire chunk as live VT.
                            self.phase = BoundaryPhase::PassthroughLive;
                            return (&[], chunk, None);
                        }
                    }
                }
                BoundaryPhase::RecordHeader { buf, filled } => {
                    let take = (10 - *filled).min(chunk.len() - offset);
                    buf[*filled..*filled + take].copy_from_slice(&chunk[offset..offset + take]);
                    *filled += take;
                    offset += take;
                    if *filled == 10 {
                        let tag = u16::from_le_bytes([buf[0], buf[1]]);
                        let payload_len =
                            u64::from(u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]));
                        self.total_snapshot_bytes += 10;
                        if payload_len == 0 {
                            if tag == GHOSTSNP_TAG_FINISH {
                                self.phase = BoundaryPhase::Finished;
                                return (
                                    &chunk[..offset],
                                    &chunk[offset..],
                                    Some(self.total_snapshot_bytes),
                                );
                            }
                            self.phase = BoundaryPhase::RecordHeader {
                                buf: [0u8; 10],
                                filled: 0,
                            };
                        } else {
                            self.phase = BoundaryPhase::RecordPayload {
                                tag,
                                remaining: payload_len,
                            };
                        }
                    }
                }
                BoundaryPhase::RecordPayload { tag, remaining } => {
                    let avail = (chunk.len() - offset) as u64;
                    let take = (*remaining).min(avail);
                    *remaining -= take;
                    self.total_snapshot_bytes += take;
                    offset += take as usize;
                    if *remaining == 0 {
                        let finished_tag = *tag;
                        if finished_tag == GHOSTSNP_TAG_FINISH {
                            self.phase = BoundaryPhase::Finished;
                            return (
                                &chunk[..offset],
                                &chunk[offset..],
                                Some(self.total_snapshot_bytes),
                            );
                        }
                        self.phase = BoundaryPhase::RecordHeader {
                            buf: [0u8; 10],
                            filled: 0,
                        };
                    }
                }
                BoundaryPhase::Finished | BoundaryPhase::PassthroughLive => {
                    return (&chunk[..offset], &chunk[offset..], None);
                }
            }
        }

        (chunk, &[], None)
    }
}

/// Coordinates per-host `session.attach` state so concurrent `data.connect` (`OpenBlockStream`)
/// and `session.own_block` / `session.disown_block` RPCs never race ahead of `session.attach`
/// and trigger Rex `409 conflict` or `400 bad_request` errors.
///
/// Epoch-guarded per `formal/app/HostManagerLifecycle.tla`: every non-resumed reconnect
/// (`clear_all`) increments `epoch`, so in-flight attaches and `Drop` guards from a prior
/// connection epoch can never mark the new epoch attached or delete a newer `Attaching` slot.
#[derive(Default)]
struct HostAttachState {
    inner: Mutex<HostAttachInner>,
}

enum SessionAttachSlot {
    Attaching { epoch: u64, notify: Arc<Notify> },
    Attached { epoch: u64 },
}

struct HostAttachInner {
    epoch: u64,
    slots: HashMap<String, SessionAttachSlot>,
}

impl Default for HostAttachInner {
    fn default() -> Self {
        Self {
            epoch: 1,
            slots: HashMap::new(),
        }
    }
}

struct AttachInFlightGuard<'a> {
    state: &'a HostAttachState,
    session_id: String,
    my_epoch: u64,
    armed: bool,
}

impl Drop for AttachInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut g = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.epoch == self.my_epoch
                && matches!(
                    g.slots.get(&self.session_id),
                    Some(SessionAttachSlot::Attaching { epoch, .. }) if *epoch == self.my_epoch
                )
                && let Some(SessionAttachSlot::Attaching { notify, .. }) =
                    g.slots.remove(&self.session_id)
            {
                notify.notify_waiters();
            }
        }
    }
}

impl HostAttachState {
    fn mark_attached(&self, session_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cur_epoch = g.epoch;
        if let Some(SessionAttachSlot::Attaching { notify, .. }) = g.slots.insert(
            session_id.to_owned(),
            SessionAttachSlot::Attached { epoch: cur_epoch },
        ) {
            notify.notify_waiters();
        }
    }

    fn clear_session(&self, session_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(SessionAttachSlot::Attaching { notify, .. }) = g.slots.remove(session_id) {
            notify.notify_waiters();
        }
    }

    fn clear_all(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.epoch = g.epoch.saturating_add(1);
        for (_, slot) in g.slots.drain() {
            if let SessionAttachSlot::Attaching { notify, .. } = slot {
                notify.notify_waiters();
            }
        }
    }

    fn is_attached(&self, session_id: &str) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            g.slots.get(session_id),
            Some(SessionAttachSlot::Attached { epoch }) if *epoch == g.epoch
        )
    }

    #[cfg(test)]
    fn current_epoch(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).epoch
    }

    fn complete_attach_for_epoch(
        &self,
        session_id: &str,
        my_epoch: u64,
        ok: bool,
    ) -> Option<Arc<Notify>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.epoch != my_epoch {
            return None;
        }
        let matches_slot = matches!(
            g.slots.get(session_id),
            Some(SessionAttachSlot::Attaching { epoch, .. }) if *epoch == my_epoch
        );
        if !matches_slot {
            return None;
        }
        let prev = if ok {
            g.slots.insert(
                session_id.to_owned(),
                SessionAttachSlot::Attached { epoch: my_epoch },
            )
        } else {
            g.slots.remove(session_id)
        };
        match prev {
            Some(SessionAttachSlot::Attaching { notify, .. }) => Some(notify),
            _ => None,
        }
    }

    async fn wait_if_attaching(&self, session_id: &str) {
        loop {
            let notified = {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                match g.slots.get(session_id) {
                    Some(SessionAttachSlot::Attaching { notify, .. }) => {
                        Some(Arc::clone(notify).notified_owned())
                    }
                    _ => None,
                }
            };
            match notified {
                Some(fut) => fut.await,
                None => return,
            }
        }
    }

    /// Ensures `session_id` is attached on `client`, deduplicating concurrent callers.
    ///
    /// When `force` is `false` and the session is already marked attached (or finishes attaching
    /// via another in-flight caller), returns `Ok(None)` without issuing a duplicate RPC.
    /// When `force` is `true`, always issues `session.attach` once any earlier attach settles
    /// and returns `Ok(Some((view, seq)))`.
    async fn ensure_attached(
        &self,
        client: &ControlClient,
        session_id: &str,
        force: bool,
    ) -> Result<Option<(SessionView, u64)>, rex_proto::ProtoError> {
        loop {
            let wait_or_epoch = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let cur_epoch = g.epoch;
                match g.slots.get(session_id) {
                    Some(SessionAttachSlot::Attached { epoch })
                        if !force && *epoch == cur_epoch =>
                    {
                        return Ok(None);
                    }
                    Some(SessionAttachSlot::Attaching { notify, .. }) => {
                        Err(Arc::clone(notify).notified_owned())
                    }
                    _ => {
                        g.slots.insert(
                            session_id.to_owned(),
                            SessionAttachSlot::Attaching {
                                epoch: cur_epoch,
                                notify: Arc::new(Notify::new()),
                            },
                        );
                        Ok(cur_epoch)
                    }
                }
            };

            let my_epoch = match wait_or_epoch {
                Ok(ep) => ep,
                Err(fut) => {
                    fut.await;
                    if !force && self.is_attached(session_id) {
                        return Ok(None);
                    }
                    continue;
                }
            };

            let mut guard = AttachInFlightGuard {
                state: self,
                session_id: session_id.to_owned(),
                my_epoch,
                armed: true,
            };
            let res = client.session_attach(session_id).await;
            let notify = self.complete_attach_for_epoch(session_id, my_epoch, res.is_ok());
            guard.armed = false;
            if let Some(n) = notify {
                n.notify_waiters();
            }
            return res.map(|(att, seq)| Some((att.view, seq)));
        }
    }
}

/// Returns `true` if an RPC error should be surfaced as a user-visible `RuntimeEvent::HostError`
/// toast, or `false` when it is an expected Rex lifecycle/teardown/reconnect race that should
/// only be logged at `tracing::debug!`.
fn should_surface_rpc_error(context: &str, err: &rex_proto::ProtoError) -> bool {
    if context == "connect" {
        return true;
    }
    if err.is_transient_disconnect() {
        return false;
    }
    match context {
        // Expected 404 races when sessions/windows/blocks close concurrently (e.g., ephemeral `-e`
        // windows, `tr3x` recreating panes, or multi-window teardown) or when another device
        // already answered/cancelled a shared `rex.ui` prompt (`client.reply`).
        "session.view"
        | "session.attach"
        | "com.superlogical.terminal.write"
        | "com.superlogical.terminal.resize"
        | "com.superlogical.terminal.set_theme"
        | "block.event"
        | "block.close"
        | "session.close_window"
        | "session.destroy"
        | "session.focus_window"
        | "session.focus_block"
        | "session.resize_pane"
        | "session.resize_layer"
        | "session.zoom_block"
        | "session.set_layer_state"
        | "session.move_block"
        | "session.move_window"
        | "session.float_block"
        | "com.superlogical.terminal.list_dir"
        | "com.superlogical.terminal.clipboard_read"
        | "com.superlogical.terminal.ports"
        | "com.superlogical.terminal.blob_read"
        | "com.superlogical.terminal.program_resume_records"
        | "session.new_block"
        | "client.key"
        | "client.reply" => !err.is_not_found(),

        // Ownership claims/releases can legitimately race `session.attach` (400/409) or teardown (404).
        "session.own_block" | "session.disown_block" => {
            !(err.is_not_found() || err.is_bad_request() || err.is_conflict())
        }

        _ => true,
    }
}

fn emit_rpc_error(
    emitter: &EventEmitter,
    host_id: String,
    context: impl Into<String>,
    err: &rex_proto::ProtoError,
) {
    let context = context.into();
    if should_surface_rpc_error(&context, err) {
        emitter.emit(RuntimeEvent::HostError {
            host_id,
            context,
            message: err.to_string(),
        });
    } else {
        tracing::debug!(
            host = %host_id,
            %context,
            error = %err,
            "suppressed expected Rex lifecycle/race RPC error"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostSlotPhase {
    Dialing { epoch: u64 },
    Connected { epoch: u64 },
    Restarting { epoch: u64 },
    Stopping { epoch: u64 },
}

/// Explicit per-host lifecycle FSM matching `formal/app/HostManagerLifecycle.tla`.
enum HostSlot {
    Dialing {
        epoch: u64,
        cancel_tx: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    },
    Connected {
        epoch: u64,
        client: Box<ControlClient>,
        attach_state: Arc<HostAttachState>,
        event_task: tokio::task::JoinHandle<()>,
    },
    Restarting {
        epoch: u64,
        task: tokio::task::JoinHandle<()>,
    },
    Stopping {
        epoch: u64,
    },
}

impl HostSlot {
    fn phase(&self) -> HostSlotPhase {
        match self {
            Self::Dialing { epoch, .. } => HostSlotPhase::Dialing { epoch: *epoch },
            Self::Connected { epoch, .. } => HostSlotPhase::Connected { epoch: *epoch },
            Self::Restarting { epoch, .. } => HostSlotPhase::Restarting { epoch: *epoch },
            Self::Stopping { epoch } => HostSlotPhase::Stopping { epoch: *epoch },
        }
    }

    fn teardown(self) {
        match self {
            Self::Dialing {
                cancel_tx, task, ..
            } => {
                let _ = cancel_tx.send(true);
                task.abort();
            }
            Self::Connected {
                client,
                attach_state,
                event_task,
                ..
            } => {
                attach_state.clear_all();
                client.shutdown();
                event_task.abort();
            }
            Self::Restarting { task, .. } => {
                task.abort();
            }
            Self::Stopping { .. } => {}
        }
    }
}

fn accepts_host_established(phase: Option<HostSlotPhase>, incoming_epoch: u64) -> bool {
    matches!(phase, Some(HostSlotPhase::Dialing { epoch }) if epoch == incoming_epoch)
}

fn stream_ended_matches(tracked_gen: Option<u64>, ended_gen: u64) -> bool {
    tracked_gen == Some(ended_gen)
}

fn alloc_monotonic_id(counter: &mut u64) -> u64 {
    let next = counter.wrapping_add(1).max(1);
    *counter = next;
    next
}

fn connected_host(
    hosts: &HashMap<String, HostSlot>,
    host_id: &str,
) -> Option<(u64, ControlClient, Arc<HostAttachState>)> {
    match hosts.get(host_id) {
        Some(HostSlot::Connected {
            epoch,
            client,
            attach_state,
            ..
        }) => Some((*epoch, (**client).clone(), Arc::clone(attach_state))),
        _ => None,
    }
}

fn connected_client(hosts: &HashMap<String, HostSlot>, host_id: &str) -> Option<ControlClient> {
    match hosts.get(host_id) {
        Some(HostSlot::Connected { client, .. }) => Some((**client).clone()),
        _ => None,
    }
}

fn teardown_host_streams_and_tunnels(
    streams: &mut HashMap<BlockKey, ActiveStream>,
    tunnels: &mut HashMap<u64, ActiveTunnelTask>,
    host_id: &str,
    exclude_epoch: Option<u64>,
) {
    tunnels.retain(|_, tun| {
        if tun.host_id == host_id && exclude_epoch.is_none_or(|keep| tun.host_epoch != keep) {
            let _ = tun.cancel_tx.send(true);
            false
        } else {
            true
        }
    });
    let matching: Vec<BlockKey> = streams
        .iter()
        .filter(|(k, st)| {
            k.host_id == host_id && exclude_epoch.is_none_or(|keep| st.host_epoch != keep)
        })
        .map(|(k, _)| k.clone())
        .collect();
    for key in matching {
        if let Some(mut st) = streams.remove(&key)
            && let Some(tx) = st.cancel_tx.take()
        {
            let _ = tx.send(());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn begin_host_dial(
    hosts: &mut HashMap<String, HostSlot>,
    streams: &mut HashMap<BlockKey, ActiveStream>,
    tunnels: &mut HashMap<u64, ActiveTunnelTask>,
    next_host_epoch: &mut u64,
    host_id: String,
    endpoint: RexEndpoint,
    preferred_session_id: Option<String>,
    client_label: Option<String>,
    initial_dial_retry: InitialDialRetryConfig,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    let epoch = alloc_monotonic_id(next_host_epoch);
    if let Some(old_slot) = hosts.remove(&host_id) {
        teardown_host_streams_and_tunnels(streams, tunnels, &host_id, Some(epoch));
        old_slot.teardown();
    }
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let task = spawn_host_dial(
        host_id.clone(),
        epoch,
        endpoint,
        preferred_session_id,
        client_label,
        initial_dial_retry,
        cancel_rx,
        internal_tx.clone(),
    );
    hosts.insert(
        host_id,
        HostSlot::Dialing {
            epoch,
            cancel_tx,
            task,
        },
    );
}

struct ActiveStream {
    stream_gen: u64,
    host_epoch: u64,
    cancel_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

struct ActiveTunnelTask {
    host_id: String,
    host_epoch: u64,
    cancel_tx: watch::Sender<bool>,
}

enum InternalMsg {
    HostEstablished {
        host_id: String,
        epoch: u64,
        preferred_session_id: Option<String>,
        client: Box<ControlClient>,
        notifications: mpsc::UnboundedReceiver<ControlNotification>,
    },
    HostDialRetrying {
        host_id: String,
        epoch: u64,
        reason: String,
    },
    HostDialFailed {
        host_id: String,
        epoch: u64,
        message: String,
    },
    TeardownHost {
        host_id: String,
        epoch: u64,
        reason: String,
    },
    StopLocalServerFailed {
        host_id: String,
        epoch: u64,
        client: Box<ControlClient>,
        attach_state: Arc<HostAttachState>,
        event_task: tokio::task::JoinHandle<()>,
    },
    DialLocalHost {
        host_id: String,
        expected_epoch: Option<u64>,
    },
    RestartFinishedFailed {
        host_id: String,
        epoch: u64,
    },
    StreamEnded {
        key: BlockKey,
        stream_gen: u64,
    },
    TunnelEnded {
        tunnel_id: u64,
    },
}

async fn run_host_manager(
    config: HostManagerConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCommand>,
    emitter: EventEmitter,
) {
    let mut hosts: HashMap<String, HostSlot> = HashMap::new();
    let mut streams: HashMap<BlockKey, ActiveStream> = HashMap::new();
    let mut tunnels: HashMap<u64, ActiveTunnelTask> = HashMap::new();
    let mut next_host_epoch: u64 = 0;
    let mut next_stream_gen: u64 = 0;
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalMsg>();

    // Optional live Omarchy theme + Hyprland IPC watcher.
    let _theme_handles: Option<ThemeRuntimeHandles> = if config.start_theme_watchers {
        let (_initial, mut theme_rx, handles) = start_live_watchers(config.material);
        let em = emitter.clone();
        tokio::spawn(async move {
            while let Some(ev) = theme_rx.recv().await {
                em.emit(RuntimeEvent::ThemeChanged(ev));
            }
        });
        Some(handles)
    } else {
        None
    };

    // Optional D-Bus interactive DesktopNotifier.
    let notifier: Option<Arc<DesktopNotifier>> = if config.start_notifier {
        let filter = Arc::new(Mutex::new(MuteFilter::default()));
        match DesktopNotifier::connect("omarex", filter).await {
            Ok((n, mut click_rx)) => {
                let em = emitter.clone();
                tokio::spawn(async move {
                    while let Some(target) = click_rx.recv().await {
                        em.emit(RuntimeEvent::NotificationClicked(target));
                    }
                });
                Some(Arc::new(n))
            }
            Err(err) => {
                tracing::debug!(error = %err, "D-Bus DesktopNotifier unavailable");
                None
            }
        }
    } else {
        None
    };

    let keymap_req = Arc::new(config.initial_keymap_request.clone());
    let client_label = config.client_label.clone();
    let local_endpoint = config.local_endpoint.clone();
    let preferred_local_session_id = config.preferred_local_session_id.clone();
    let initial_dial_retry = config.initial_dial_retry;

    // Auto-dial local default Rex server if configured.
    if let Some(local_ep) = local_endpoint.clone() {
        begin_host_dial(
            &mut hosts,
            &mut streams,
            &mut tunnels,
            &mut next_host_epoch,
            LOCAL_HOST_ID.to_owned(),
            local_ep,
            preferred_local_session_id.clone(),
            client_label.clone(),
            initial_dial_retry,
            &internal_tx,
        );
    }

    // Auto-dial saved remote hosts marked `auto_connect`.
    for saved in config.saved_hosts {
        if saved.auto_connect {
            match RexEndpoint::parse(&saved.endpoint) {
                Ok(ep) => begin_host_dial(
                    &mut hosts,
                    &mut streams,
                    &mut tunnels,
                    &mut next_host_epoch,
                    saved.id,
                    ep,
                    None,
                    client_label.clone(),
                    initial_dial_retry,
                    &internal_tx,
                ),
                Err(err) => emitter.emit(RuntimeEvent::HostError {
                    host_id: saved.id,
                    context: "parse_saved_host".into(),
                    message: err.to_string(),
                }),
            }
        }
    }

    loop {
        tokio::select! {
            biased;

            Some(internal) = internal_rx.recv() => {
                match internal {
                    InternalMsg::HostEstablished {
                        host_id,
                        epoch,
                        preferred_session_id,
                        client,
                        notifications,
                    } => {
                        let phase = hosts.get(&host_id).map(HostSlot::phase);
                        if !accepts_host_established(phase, epoch) {
                            tracing::debug!(
                                host = %host_id,
                                epoch,
                                current_phase = ?phase,
                                "rejecting stale HostEstablished for removed, stopping, or superseded host"
                            );
                            client.shutdown();
                            continue;
                        }

                        // Teardown any lingering streams/tunnels belonging to an earlier host epoch.
                        teardown_host_streams_and_tunnels(
                            &mut streams,
                            &mut tunnels,
                            &host_id,
                            Some(epoch),
                        );

                        let client = *client;
                        let attach_state = Arc::new(HostAttachState::default());
                        let event_task = spawn_host_event_task(
                            client.clone(),
                            host_id.clone(),
                            preferred_session_id,
                            Arc::clone(&keymap_req),
                            Arc::clone(&attach_state),
                            emitter.clone(),
                            notifications,
                        );
                        // Insert `HostSlot::Connected` synchronously before returning to `select!`
                        // so no UI command reacting to `event_task` can ever observe a missing host.
                        let _prev_dialing = hosts.insert(
                            host_id,
                            HostSlot::Connected {
                                epoch,
                                client: Box::new(client),
                                attach_state,
                                event_task,
                            },
                        );
                    }
                    InternalMsg::HostDialRetrying {
                        host_id,
                        epoch,
                        reason,
                    } => {
                        let matches_dial = matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Dialing { epoch: cur, .. }) if *cur == epoch
                        );
                        if matches_dial {
                            emitter.emit(RuntimeEvent::HostDisconnected {
                                host_id,
                                will_reconnect: true,
                                reason,
                            });
                        }
                    }
                    InternalMsg::HostDialFailed {
                        host_id,
                        epoch,
                        message,
                    } => {
                        let matches_dial = matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Dialing { epoch: cur, .. }) if *cur == epoch
                        );
                        if matches_dial {
                            hosts.remove(&host_id);
                            emitter.emit(RuntimeEvent::HostError {
                                host_id,
                                context: "connect".into(),
                                message,
                            });
                        }
                    }
                    InternalMsg::TeardownHost {
                        host_id,
                        epoch,
                        reason,
                    } => {
                        let matches_epoch = hosts
                            .get(&host_id)
                            .is_some_and(|slot| match slot.phase() {
                                HostSlotPhase::Dialing { epoch: e }
                                | HostSlotPhase::Connected { epoch: e }
                                | HostSlotPhase::Restarting { epoch: e }
                                | HostSlotPhase::Stopping { epoch: e } => e == epoch,
                            });
                        if matches_epoch {
                            teardown_host_streams_and_tunnels(
                                &mut streams,
                                &mut tunnels,
                                &host_id,
                                None,
                            );
                            if let Some(slot) = hosts.remove(&host_id) {
                                slot.teardown();
                            }
                            emitter.emit(RuntimeEvent::HostDisconnected {
                                host_id,
                                will_reconnect: false,
                                reason,
                            });
                        }
                    }
                    InternalMsg::StopLocalServerFailed {
                        host_id,
                        epoch,
                        client,
                        attach_state,
                        event_task,
                    } => {
                        let still_stopping = matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Stopping { epoch: e }) if *e == epoch
                        );
                        if still_stopping {
                            hosts.insert(
                                host_id,
                                HostSlot::Connected {
                                    epoch,
                                    client,
                                    attach_state,
                                    event_task,
                                },
                            );
                        } else {
                            attach_state.clear_all();
                            client.shutdown();
                            event_task.abort();
                        }
                    }
                    InternalMsg::DialLocalHost {
                        host_id,
                        expected_epoch,
                    } => {
                        let allowed = match expected_epoch {
                            Some(exp) => matches!(
                                hosts.get(&host_id),
                                Some(HostSlot::Restarting { epoch, .. }) if *epoch == exp
                            ),
                            None => !matches!(
                                hosts.get(&host_id),
                                Some(HostSlot::Restarting { .. } | HostSlot::Stopping { .. })
                            ),
                        };
                        if allowed && let Some(ep) = local_endpoint.clone() {
                            // Remove finished Restarting slot before starting the fresh dial so
                            // `begin_host_dial` does not abort the already-finished restart task.
                            if expected_epoch.is_some() {
                                hosts.remove(&host_id);
                            }
                            begin_host_dial(
                                &mut hosts,
                                &mut streams,
                                &mut tunnels,
                                &mut next_host_epoch,
                                host_id,
                                ep,
                                preferred_local_session_id.clone(),
                                client_label.clone(),
                                initial_dial_retry,
                                &internal_tx,
                            );
                        }
                    }
                    InternalMsg::RestartFinishedFailed { host_id, epoch } => {
                        if matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Restarting { epoch: e, .. }) if *e == epoch
                        ) {
                            hosts.remove(&host_id);
                        }
                    }
                    InternalMsg::StreamEnded { key, stream_gen } => {
                        let tracked = streams.get(&key).map(|st| st.stream_gen);
                        if stream_ended_matches(tracked, stream_gen) {
                            streams.remove(&key);
                        }
                    }
                    InternalMsg::TunnelEnded { tunnel_id } => {
                        if tunnels
                            .get(&tunnel_id)
                            .is_some_and(|t| t.cancel_tx.is_closed())
                        {
                            tunnels.remove(&tunnel_id);
                        }
                    }
                }
            }

            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    HostCommand::Shutdown => {
                        for (_, tun) in tunnels.drain() {
                            let _ = tun.cancel_tx.send(true);
                        }
                        for (_, mut st) in streams.drain() {
                            if let Some(tx) = st.cancel_tx.take() {
                                let _ = tx.send(());
                            }
                            let _ = tokio::time::timeout(Duration::from_millis(500), st.task).await;
                        }
                        for (_, slot) in hosts.drain() {
                            slot.teardown();
                        }
                        while let Ok(msg) = internal_rx.try_recv() {
                            match msg {
                                InternalMsg::HostEstablished { client, .. } => client.shutdown(),
                                InternalMsg::StopLocalServerFailed {
                                    client,
                                    attach_state,
                                    event_task,
                                    ..
                                } => {
                                    attach_state.clear_all();
                                    client.shutdown();
                                    event_task.abort();
                                }
                                _ => {}
                            }
                        }
                        return;
                    }

                    HostCommand::AddHost {
                        host_id,
                        label: _,
                        endpoint,
                        preferred_session_id,
                    } => {
                        begin_host_dial(
                            &mut hosts,
                            &mut streams,
                            &mut tunnels,
                            &mut next_host_epoch,
                            host_id,
                            endpoint,
                            preferred_session_id,
                            client_label.clone(),
                            initial_dial_retry,
                            &internal_tx,
                        );
                    }

                    HostCommand::RemoveHost { host_id } => {
                        teardown_host_streams_and_tunnels(&mut streams, &mut tunnels, &host_id, None);
                        if let Some(slot) = hosts.remove(&host_id) {
                            slot.teardown();
                        }
                    }

                    // Prioritized unordered fast-path `client.reply`!
                    HostCommand::ClientReply { host_id, request } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                if let Err(err) = client.reply_fast(&request).await {
                                    emit_rpc_error(&em, host_id, "client.reply", &err);
                                }
                            });
                        }
                    }

                    HostCommand::SelectSession { host_id, session_id } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                match attach_state
                                    .ensure_attached(&client, &session_id, true)
                                    .await
                                {
                                    Ok(Some((view, seq))) => {
                                        em.emit(RuntimeEvent::SessionViewUpdated {
                                            host_id,
                                            session_id,
                                            view: Box::new(view),
                                            seq,
                                        });
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        em.emit(RuntimeEvent::SessionViewFetchFailed {
                                            host_id: host_id.clone(),
                                            session_id,
                                            session_not_found: err.is_session_not_found(),
                                        });
                                        emit_rpc_error(&em, host_id, "session.attach", &err);
                                    }
                                }
                            });
                        } else {
                            emitter.emit(RuntimeEvent::SessionViewFetchFailed {
                                host_id,
                                session_id,
                                session_not_found: false,
                            });
                        }
                    }

                    HostCommand::FetchView { host_id, session_id } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                match client.session_view(&session_id).await {
                                    Ok((view, seq)) => em.emit(RuntimeEvent::SessionViewUpdated {
                                        host_id,
                                        session_id,
                                        view: Box::new(view),
                                        seq,
                                    }),
                                    Err(err) => {
                                        let session_not_found = err.is_session_not_found();
                                        if session_not_found {
                                            attach_state.clear_session(&session_id);
                                        }
                                        em.emit(RuntimeEvent::SessionViewFetchFailed {
                                            host_id: host_id.clone(),
                                            session_id,
                                            session_not_found,
                                        });
                                        emit_rpc_error(&em, host_id, "session.view", &err);
                                    }
                                }
                            });
                        } else {
                            emitter.emit(RuntimeEvent::SessionViewFetchFailed {
                                host_id,
                                session_id,
                                session_not_found: false,
                            });
                        }
                    }

                    HostCommand::HydrateSessionMetadata {
                        host_id,
                        session_id,
                        block_ids,
                    } => {
                        if !block_ids.is_empty()
                            && let Some(client) = connected_client(&hosts, &host_id)
                        {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let blocks =
                                    hydrate_blocks_concurrent(client, session_id.clone(), block_ids)
                                        .await;
                                if !blocks.is_empty() {
                                    em.emit(RuntimeEvent::SessionMetadataHydrated {
                                        host_id,
                                        session_id,
                                        blocks,
                                    });
                                }
                            });
                        }
                    }

                    HostCommand::OwnBlock { host_id, session_id, block_ids, mode } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                attach_state.wait_if_attaching(&session_id).await;
                                let req = SessionOwnBlockRequest {
                                    session_id,
                                    block_ids,
                                    mode: Some(mode),
                                };
                                if let Err(err) = client.session_own_block(&req).await {
                                    emit_rpc_error(&em, host_id, "session.own_block", &err);
                                }
                            });
                        }
                    }

                    HostCommand::DisownBlock { host_id, session_id, block_ids } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                attach_state.wait_if_attaching(&session_id).await;
                                let req = SessionDisownBlockRequest { session_id, block_ids };
                                if let Err(err) = client.session_disown_block(&req).await {
                                    emit_rpc_error(&em, host_id, "session.disown_block", &err);
                                }
                            });
                        }
                    }

                    HostCommand::TerminalWrite { host_id, session_id, block_id, data } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                if let Err(err) = client.terminal_write(&session_id, &block_id, data).await {
                                    emit_rpc_error(&em, host_id, "com.superlogical.terminal.write", &err);
                                }
                            });
                        }
                    }

                    HostCommand::TerminalResize { host_id, session_id, block_id, args } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                if let Err(err) = client.terminal_resize(&session_id, &block_id, args).await {
                                    emit_rpc_error(&em, host_id, "com.superlogical.terminal.resize", &err);
                                }
                            });
                        }
                    }

                    HostCommand::SetTheme { host_id, session_id, block_id, args } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                if let Err(err) = client.terminal_set_theme(&session_id, &block_id, args).await {
                                    emit_rpc_error(&em, host_id, "com.superlogical.terminal.set_theme", &err);
                                }
                            });
                        }
                    }

                    HostCommand::BlockEvent { host_id, session_id, block_id, event } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let req = BlockEventRequest { session_id, block_id, event };
                                if let Err(err) = client.block_event(&req).await {
                                    emit_rpc_error(&em, host_id, "block.event", &err);
                                }
                            });
                        }
                    }

                    HostCommand::ClientAction { host_id, request } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            let action_name = request.action.clone();
                            tokio::spawn(async move {
                                match client.client_action(&request).await {
                                    Ok((response, seq)) => em.emit(RuntimeEvent::ClientActionCompleted {
                                        host_id,
                                        action: action_name,
                                        response,
                                        seq,
                                    }),
                                    Err(err) => emit_rpc_error(
                                        &em,
                                        host_id,
                                        format!("client.action({action_name})"),
                                        &err,
                                    ),
                                }
                            });
                        }
                    }

                    HostCommand::ClientKey { host_id, request } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                if let Err(err) = client.client_key(&request).await {
                                    emit_rpc_error(&em, host_id, "client.key", &err);
                                }
                            });
                        }
                    }

                    HostCommand::RefreshKeymap { host_id, request } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                match client.client_keymap(&request).await {
                                    Ok((keymap, seq)) => em.emit(RuntimeEvent::KeymapUpdated {
                                        host_id,
                                        keymap: Box::new(keymap),
                                        seq,
                                    }),
                                    Err(err) => emit_rpc_error(&em, host_id, "client.keymap", &err),
                                }
                            });
                        }
                    }

                    HostCommand::ReloadConfig { host_id } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                match client.server_config_reload().await {
                                    Ok(_) => {
                                        em.emit(RuntimeEvent::ServerLifecycleFinished {
                                            host_id,
                                            action: "reload_config".to_owned(),
                                            result: Ok("Reloaded Rex config and resume rules".to_owned()),
                                        });
                                    }
                                    Err(err) => {
                                        emit_rpc_error(&em, host_id.clone(), "server.config_reload", &err);
                                        em.emit(RuntimeEvent::ServerLifecycleFinished {
                                            host_id,
                                            action: "reload_config".to_owned(),
                                            result: Err(err.to_string()),
                                        });
                                    }
                                }
                            });
                        } else {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "reload_config".to_owned(),
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::SplitPane { host_id, request } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            let session_id = request.session_id.clone();
                            tokio::spawn(async move {
                                match client.session_new_split(&request).await {
                                    Ok((created, seq)) => {
                                        if let Ok((view, vseq)) =
                                            client.session_view(&session_id).await
                                        {
                                            em.emit(RuntimeEvent::SessionViewUpdated {
                                                host_id: host_id.clone(),
                                                session_id: session_id.clone(),
                                                view: Box::new(view),
                                                seq: vseq.max(seq),
                                            });
                                        }
                                        if !created.block_ids.is_empty() {
                                            let _ = client
                                                .session_own_block(&SessionOwnBlockRequest {
                                                    session_id,
                                                    block_ids: Some(created.block_ids),
                                                    mode: Some(OwnMode::Take),
                                                })
                                                .await;
                                        }
                                    }
                                    Err(err) => emit_rpc_error(&em, host_id, "session.new_split", &err),
                                }
                            });
                        }
                    }
                    HostCommand::CloseBlock { host_id, session_id, block_id, undoable } => {
                        dispatch_simple(&hosts, &emitter, host_id, "block.close", move |c| async move {
                            c.block_close(&BlockCloseRequest {
                                session_id,
                                block_id,
                                undoable: Some(undoable),
                            })
                            .await
                            .map(|_| ())
                        });
                    }
                    HostCommand::CloseWindow { host_id, session_id, window_id, undoable } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.close_window", move |c| async move {
                            c.session_close_window(&session_id, &window_id, undoable)
                                .await
                                .map(|_| ())
                        });
                    }
                    HostCommand::NewWindow {
                        host_id,
                        request,
                        origin_window_id,
                    } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            let session_id = request.session_id.clone();
                            tokio::spawn(async move {
                                match client.session_new_window(&request).await {
                                    Ok((created, seq)) => {
                                        let view = client
                                            .session_view(&session_id)
                                            .await
                                            .ok()
                                            .map(|(v, _)| Box::new(v));
                                        em.emit(RuntimeEvent::WindowCreated {
                                            host_id,
                                            session_id,
                                            window_id: created.window_id,
                                            block_ids: created.block_ids,
                                            view,
                                            seq,
                                            origin_window_id,
                                        });
                                    }
                                    Err(err) => {
                                        emit_rpc_error(&em, host_id, "session.new_window", &err)
                                    }
                                }
                            });
                        }
                    }
                    HostCommand::NewSession {
                        host_id,
                        request,
                        open_in_new_window,
                        origin_window_id,
                    } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                match client.session_create(&request).await {
                                    Ok((created, seq)) => {
                                        match attach_state
                                            .ensure_attached(&client, &created.session_id, true)
                                            .await
                                        {
                                            Ok(Some((view, att_seq))) => {
                                                em.emit(RuntimeEvent::SessionCreatedAndAttached {
                                                    host_id,
                                                    session_id: created.session_id,
                                                    view: Box::new(view),
                                                    seq: att_seq.max(seq),
                                                    open_in_new_window,
                                                    origin_window_id,
                                                });
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                emit_rpc_error(&em, host_id, "session.attach", &err)
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        emit_rpc_error(&em, host_id, "session.create", &err)
                                    }
                                }
                            });
                        }
                    }
                    HostCommand::TransferTabToNewWindow {
                        host_id,
                        source_session_id,
                        window_id,
                        block_ids: fallback_block_ids,
                    } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let empty_req = SessionCreateRequest {
                                    label: None,
                                    initial_windows: None,
                                };
                                match client.session_create(&empty_req).await {
                                    Ok((created, seq)) => {
                                        let target_session_id = created.session_id;
                                        if let Err(err) = attach_state
                                            .ensure_attached(&client, &target_session_id, false)
                                            .await
                                        {
                                            let _ =
                                                client.session_destroy(&target_session_id).await;
                                            emit_rpc_error(&em, host_id, "session.attach", &err);
                                            return;
                                        }
                                        let queried_blocks: Vec<String> = client
                                            .session_view(&source_session_id)
                                            .await
                                            .ok()
                                            .and_then(|(src_view, _)| {
                                                src_view
                                                    .windows
                                                    .into_iter()
                                                    .find(|w| {
                                                        w.window_id.as_deref()
                                                            == Some(window_id.as_str())
                                                    })
                                                    .map(|w| {
                                                        w.layers
                                                            .into_iter()
                                                            .flat_map(|l| l.blocks.into_iter())
                                                            .filter_map(|b| b.block_id)
                                                            .collect()
                                                    })
                                            })
                                            .unwrap_or_default();
                                        let block_ids = if !queried_blocks.is_empty() {
                                            queried_blocks
                                        } else {
                                            fallback_block_ids
                                        };
                                        em.emit(RuntimeEvent::TabTransferStarting {
                                            host_id: host_id.clone(),
                                            source_session_id: source_session_id.clone(),
                                            target_session_id: target_session_id.clone(),
                                            window_id: window_id.clone(),
                                            block_ids: block_ids.clone(),
                                        });
                                        let transfer_req = SessionTransferWindowRequest {
                                            session_id: source_session_id.clone(),
                                            window_id: window_id.clone(),
                                            to_session_id: target_session_id.clone(),
                                            before_window_id: None,
                                            focus: Some(true),
                                        };
                                        match client.session_transfer_window(&transfer_req).await {
                                            Ok((_, tseq)) => {
                                                match client.session_view(&target_session_id).await {
                                                    Ok((target_view, vseq)) => {
                                                        let source_view = client
                                                            .session_view(&source_session_id)
                                                            .await
                                                            .ok()
                                                            .map(|(v, _)| Box::new(v));
                                                        em.emit(
                                                            RuntimeEvent::TabTransferredToNewWindow {
                                                                host_id,
                                                                source_session_id,
                                                                target_session_id,
                                                                window_id,
                                                                target_view: Box::new(target_view),
                                                                source_view,
                                                                seq: vseq.max(tseq).max(seq),
                                                            },
                                                        );
                                                    }
                                                    Err(err) => {
                                                        em.emit(RuntimeEvent::TabTransferFailed {
                                                            host_id: host_id.clone(),
                                                            source_session_id,
                                                            window_id,
                                                            block_ids,
                                                        });
                                                        emit_rpc_error(
                                                            &em,
                                                            host_id,
                                                            "session.view",
                                                            &err,
                                                        );
                                                    }
                                                }
                                            }
                                            Err(err) => {
                                                let _ =
                                                    client.session_destroy(&target_session_id).await;
                                                em.emit(RuntimeEvent::TabTransferFailed {
                                                    host_id: host_id.clone(),
                                                    source_session_id,
                                                    window_id,
                                                    block_ids,
                                                });
                                                emit_rpc_error(
                                                    &em,
                                                    host_id,
                                                    "session.transfer_window",
                                                    &err,
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        emit_rpc_error(&em, host_id, "session.create", &err);
                                    }
                                }
                            });
                        }
                    }
                    HostCommand::CreateCommandSession {
                        host_id,
                        request,
                        origin_window_id,
                    } => {
                        if let Some((_, client, attach_state)) = connected_host(&hosts, &host_id) {
                            let emitter = emitter.clone();
                            tokio::spawn(async move {
                                match client.session_create(&request).await {
                                    Ok((created, _seq)) => {
                                        match attach_state
                                            .ensure_attached(&client, &created.session_id, true)
                                            .await
                                        {
                                            Ok(Some((view, _seq))) => {
                                                emitter.emit(RuntimeEvent::CommandSessionReady {
                                                    host_id,
                                                    session_id: created.session_id,
                                                    view: Box::new(view),
                                                    origin_window_id,
                                                });
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                let _ = client
                                                    .session_destroy(&created.session_id)
                                                    .await;
                                                emit_rpc_error(
                                                    &emitter,
                                                    host_id,
                                                    "session.attach",
                                                    &err,
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        emit_rpc_error(&emitter, host_id, "session.create", &err);
                                    }
                                }
                            });
                        }
                    }
                    HostCommand::DestroySession { host_id, session_id } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.destroy", move |c| async move {
                            c.session_destroy(&session_id).await.map(|_| ())
                        });
                    }
                    HostCommand::FocusWindow { host_id, session_id, window_id } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.focus_window", move |c| async move {
                            c.session_focus_window(&session_id, &window_id).await.map(|_| ())
                        });
                    }
                    HostCommand::FocusBlock { host_id, session_id, block_id } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.focus_block", move |c| async move {
                            c.session_focus_block(&session_id, &block_id).await.map(|_| ())
                        });
                    }
                    HostCommand::UndoClose { host_id, session_id } => {
                        dispatch_simple(&hosts, &emitter, host_id, "client.undo_close", move |c| async move {
                            c.client_undo_close(&session_id).await.map(|_| ())
                        });
                    }
                    HostCommand::RenameSession { host_id, session_id, label } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.set_label", move |c| async move {
                            c.session_set_label(&session_id, &label).await.map(|_| ())
                        });
                    }
                    HostCommand::RenameWindow { host_id, session_id, window_id, label } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.set_window_label", move |c| async move {
                            c.session_set_window_label(&session_id, &window_id, &label)
                                .await
                                .map(|_| ())
                        });
                    }
                    HostCommand::RenameBlock { host_id, session_id, block_id, label } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.set_block_label", move |c| async move {
                            c.session_set_block_label(&session_id, &block_id, &label)
                                .await
                                .map(|_| ())
                        });
                    }
                    HostCommand::FloatBlock { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.float_block", move |c| async move {
                            c.session_float_block(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::MoveBlock {
                        host_id,
                        session_id,
                        block_id,
                        anchor_block_id,
                        direction,
                        side,
                        ratio,
                    } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.move_block", move |c| async move {
                            let mut payload = serde_json::json!({
                                "session_id": session_id,
                                "block_id": block_id,
                                "anchor_block_id": anchor_block_id,
                                "direction": direction,
                                "side": side,
                            });
                            if let Some(r) = ratio
                                && let Some(obj) = payload.as_object_mut()
                            {
                                obj.insert("ratio".to_owned(), serde_json::json!(r));
                            }
                            c.call_raw("session.move_block", Some(payload))
                                .await
                                .map(|_| ())
                        });
                    }
                    HostCommand::SwapBlocks { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.swap_blocks", move |c| async move {
                            c.session_swap_blocks(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::DockFloatingBlock {
                        host_id,
                        session_id,
                        block_id,
                        window_label,
                        before_window_id,
                    } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let new_win_req = SessionNewWindowRequest {
                                    session_id: session_id.clone(),
                                    window_label,
                                    layout: Some(LayoutCreateSpec {
                                        block: Some(BlockCreateSpec {
                                            flavor: "com.superlogical.terminal.shell".into(),
                                            label: None,
                                            options: None,
                                        }),
                                        split: None,
                                    }),
                                    focus: Some(true),
                                };
                                let (created, _) = match client.session_new_window(&new_win_req).await {
                                    Ok(res) => res,
                                    Err(err) => {
                                        emit_rpc_error(&em, host_id, "session.new_window", &err);
                                        return;
                                    }
                                };
                                let Some(temp_block_id) = created.block_ids.into_iter().next() else {
                                    em.emit(RuntimeEvent::HostError {
                                        host_id,
                                        context: "session.dock_floating_block".to_owned(),
                                        message: "temporary anchor window returned no block_id".to_owned(),
                                    });
                                    return;
                                };
                                if let Some(before_id) = before_window_id {
                                    let _ = client
                                        .call_raw(
                                            "session.move_window",
                                            Some(serde_json::json!({
                                                "session_id": session_id,
                                                "window_id": created.window_id,
                                                "before_window_id": before_id,
                                            })),
                                        )
                                        .await;
                                }
                                let move_res = client
                                    .call_raw(
                                        "session.move_block",
                                        Some(serde_json::json!({
                                            "session_id": session_id,
                                            "block_id": block_id,
                                            "anchor_block_id": temp_block_id,
                                            "direction": "horizontal",
                                            "side": "after",
                                            "ratio": 0.5,
                                        })),
                                    )
                                    .await;
                                // Always close the temporary anchor block so no orphan shell leaks.
                                let _ = client
                                    .block_close(&BlockCloseRequest {
                                        session_id,
                                        block_id: temp_block_id,
                                        undoable: Some(false),
                                    })
                                    .await;
                                if let Err(err) = move_res {
                                    emit_rpc_error(&em, host_id, "session.move_block", &err);
                                }
                            });
                        }
                    }
                    HostCommand::MoveWindow {
                        host_id,
                        session_id,
                        window_id,
                        before_window_id,
                    } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.move_window", move |c| async move {
                            let mut payload = serde_json::json!({
                                "session_id": session_id,
                                "window_id": window_id,
                            });
                            if let Some(before) = before_window_id
                                && let Some(obj) = payload.as_object_mut()
                            {
                                obj.insert("before_window_id".to_owned(), serde_json::json!(before));
                            }
                            c.call_raw("session.move_window", Some(payload))
                                .await
                                .map(|_| ())
                        });
                    }
                    HostCommand::NewLayer { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.new_layer", move |c| async move {
                            c.session_new_layer(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::SetLayerState { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.set_layer_state", move |c| async move {
                            c.session_set_layer_state(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::ResizePane { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.resize_pane", move |c| async move {
                            c.session_resize_pane(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::ResizeLayer { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.resize_layer", move |c| async move {
                            c.session_resize_layer(&request).await.map(|_| ())
                        });
                    }
                    HostCommand::ZoomBlock { host_id, request } => {
                        dispatch_simple(&hosts, &emitter, host_id, "session.zoom_block", move |c| async move {
                            c.session_zoom_block(&request).await.map(|_| ())
                        });
                    }

                    HostCommand::UploadFile {
                        host_id,
                        session_id,
                        block_id,
                        transfer_id,
                        local_path,
                        batch,
                    } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = upload_file(
                                    &client,
                                    &session_id,
                                    &block_id,
                                    &local_path,
                                    batch,
                                    |progress| {
                                        em.emit(RuntimeEvent::TransferProgress {
                                            host_id: host_id.clone(),
                                            session_id: session_id.clone(),
                                            block_id: block_id.clone(),
                                            transfer_id: transfer_id.clone(),
                                            progress,
                                        });
                                    },
                                )
                                .await
                                .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::UploadFinished {
                                    host_id,
                                    session_id,
                                    block_id,
                                    transfer_id,
                                    result: res,
                                });
                            });
                        }
                    }

                    HostCommand::DownloadFile {
                        host_id,
                        session_id,
                        block_id,
                        transfer_id,
                        remote_path,
                        cache_dir,
                        if_none_match,
                        max_bytes,
                    } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let limit = max_bytes.unwrap_or(DEFAULT_MAX_DOWNLOAD_BYTES);
                                let res = download_file(
                                    &client,
                                    &session_id,
                                    &block_id,
                                    &remote_path,
                                    &cache_dir,
                                    if_none_match,
                                    limit,
                                    |progress| {
                                        em.emit(RuntimeEvent::TransferProgress {
                                            host_id: host_id.clone(),
                                            session_id: session_id.clone(),
                                            block_id: block_id.clone(),
                                            transfer_id: transfer_id.clone(),
                                            progress,
                                        });
                                    },
                                )
                                .await
                                .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::DownloadFinished {
                                    host_id,
                                    session_id,
                                    block_id,
                                    transfer_id,
                                    result: res,
                                });
                            });
                        }
                    }

                    HostCommand::OpenBlockStream {
                        host_id,
                        session_id,
                        block_id,
                        ticket,
                    } => {
                        let key = BlockKey::new(host_id.clone(), session_id.clone(), block_id.clone());
                        if streams.contains_key(&key) {
                            continue;
                        }
                        if let Some((host_epoch, client, attach_state)) =
                            connected_host(&hosts, &host_id)
                        {
                            let stream_gen = alloc_monotonic_id(&mut next_stream_gen);
                            let (cancel_tx, cancel_rx) = oneshot::channel();
                            let em = emitter.clone();
                            let done_tx = internal_tx.clone();
                            let task_key = key.clone();
                            let task = tokio::spawn(async move {
                                run_block_stream_task(
                                    client,
                                    attach_state,
                                    task_key.clone(),
                                    ticket,
                                    cancel_rx,
                                    em,
                                )
                                .await;
                                let _ = done_tx.send(InternalMsg::StreamEnded {
                                    key: task_key,
                                    stream_gen,
                                });
                            });
                            streams.insert(
                                key,
                                ActiveStream {
                                    stream_gen,
                                    host_epoch,
                                    cancel_tx: Some(cancel_tx),
                                    task,
                                },
                            );
                        } else {
                            emitter.emit(RuntimeEvent::DataStream(DataStreamEvent {
                                host_id,
                                session_id,
                                block_id,
                                kind: DataStreamEventKind::Error {
                                    message: "host is not connected".into(),
                                },
                            }));
                        }
                    }

                    HostCommand::CloseBlockStream {
                        host_id,
                        session_id,
                        block_id,
                    } => {
                        let key = BlockKey::new(host_id, session_id, block_id);
                        if let Some(mut st) = streams.remove(&key)
                            && let Some(tx) = st.cancel_tx.take()
                        {
                            let _ = tx.send(());
                        }
                    }

                    HostCommand::EvictSessionStreams {
                        host_id,
                        session_id,
                        disown,
                    } => {
                        let matching: Vec<BlockKey> = streams
                            .keys()
                            .filter(|k| k.host_id == host_id && k.session_id == session_id)
                            .cloned()
                            .collect();
                        for key in matching {
                            if let Some(mut st) = streams.remove(&key)
                                && let Some(tx) = st.cancel_tx.take()
                            {
                                let _ = tx.send(());
                            }
                        }
                        if disown && let Some(client) = connected_client(&hosts, &host_id) {
                            tokio::spawn(async move {
                                let _ = client
                                    .session_disown_block(&SessionDisownBlockRequest {
                                        session_id,
                                        block_ids: None,
                                    })
                                    .await;
                            });
                        }
                    }

                    HostCommand::ListDir {
                        key,
                        path,
                        prefix,
                        files,
                        limit,
                        request_id,
                    } => {
                        let client_opt = connected_client(&hosts, &key.host_id);
                        let em = emitter.clone();
                        tokio::spawn(async move {
                            let res = if let Some(client) = client_opt
                                && !key.session_id.is_empty()
                                && !key.block_id.is_empty()
                            {
                                let args = TerminalListDirArgs {
                                    path: (!path.is_empty()).then_some(path.clone()),
                                    prefix: prefix.clone(),
                                    files: Some(files),
                                    limit: Some(limit),
                                };
                                match client
                                    .terminal_list_dir(&key.session_id, &key.block_id, args)
                                    .await
                                {
                                    Ok((resp, _)) => Ok(resp),
                                    Err(err) => {
                                        if key.host_id == LOCAL_HOST_ID {
                                            list_dir_local_fs(&path, prefix.as_deref(), files, limit)
                                        } else {
                                            Err(err.to_string())
                                        }
                                    }
                                }
                            } else if key.host_id == LOCAL_HOST_ID {
                                list_dir_local_fs(&path, prefix.as_deref(), files, limit)
                            } else {
                                Err("host is not connected".to_owned())
                            };
                            em.emit(RuntimeEvent::DirListed {
                                key,
                                request_id,
                                result: res,
                            });
                        });
                    }

                    HostCommand::ReadClipboard {
                        key,
                        clipboard_id,
                        expected_bytes,
                    } => {
                        if let Some(client) = connected_client(&hosts, &key.host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = read_clipboard_paginated(
                                    &client,
                                    &key.session_id,
                                    &key.block_id,
                                    clipboard_id,
                                    expected_bytes,
                                )
                                .await;
                                em.emit(RuntimeEvent::ClipboardReadFinished {
                                    key,
                                    id: clipboard_id,
                                    result: res,
                                });
                            });
                        }
                    }

                    HostCommand::ListPorts { key } => {
                        if let Some(client) = connected_client(&hosts, &key.host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = match client
                                    .terminal_ports(&key.session_id, &key.block_id)
                                    .await
                                {
                                    Ok((resp, _)) => {
                                        if resp.truncated.unwrap_or(false)
                                            && let Some(blob_id) = resp.id
                                        {
                                            read_ports_blob_paginated(
                                                &client,
                                                &key.session_id,
                                                &key.block_id,
                                                blob_id,
                                            )
                                            .await
                                        } else {
                                            Ok(resp)
                                        }
                                    }
                                    Err(err) => Err(err.to_string()),
                                };
                                em.emit(RuntimeEvent::PortsListed { key, result: res });
                            });
                        }
                    }

                    HostCommand::ReadPortsBlob { key, blob_id } => {
                        if let Some(client) = connected_client(&hosts, &key.host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = read_ports_blob_paginated(
                                    &client,
                                    &key.session_id,
                                    &key.block_id,
                                    blob_id,
                                )
                                .await;
                                em.emit(RuntimeEvent::PortsListed { key, result: res });
                            });
                        }
                    }

                    HostCommand::StartPortTunnel {
                        tunnel_id,
                        key,
                        remote_host,
                        remote_port,
                    } => {
                        if let Some((host_epoch, client, _)) = connected_host(&hosts, &key.host_id) {
                            if let Some(prev) = tunnels.remove(&tunnel_id) {
                                let _ = prev.cancel_tx.send(true);
                            }
                            let (cancel_tx, cancel_rx) = watch::channel(false);
                            tunnels.insert(
                                tunnel_id,
                                ActiveTunnelTask {
                                    host_id: key.host_id.clone(),
                                    host_epoch,
                                    cancel_tx,
                                },
                            );
                            let em = emitter.clone();
                            let done_tx = internal_tx.clone();
                            tokio::spawn(async move {
                                run_port_tunnel(
                                    client,
                                    tunnel_id,
                                    key,
                                    remote_host,
                                    remote_port,
                                    cancel_rx,
                                    em,
                                )
                                .await;
                                let _ = done_tx.send(InternalMsg::TunnelEnded { tunnel_id });
                            });
                        } else {
                            emitter.emit(RuntimeEvent::TunnelFailed {
                                tunnel_id,
                                key,
                                remote_port,
                                error: "host is not connected".to_owned(),
                            });
                        }
                    }

                    HostCommand::StopPortTunnel {
                        host_id,
                        session_id,
                        tunnel_block_id,
                        tunnel_id,
                    } => {
                        if let Some(tun) = tunnels.remove(&tunnel_id) {
                            let _ = tun.cancel_tx.send(true);
                        }
                        if let Some(block_id) = tunnel_block_id
                            && let Some(client) = connected_client(&hosts, &host_id)
                        {
                            tokio::spawn(async move {
                                let _ = client
                                    .block_close(&BlockCloseRequest {
                                        session_id,
                                        block_id,
                                        undoable: Some(false),
                                    })
                                    .await;
                            });
                        }
                    }

                    HostCommand::SendNotification(req) => {
                        if let Some(n) = notifier.as_ref().map(Arc::clone) {
                            tokio::spawn(async move {
                                if let Err(err) = n.send(req).await {
                                    tracing::debug!(error = %err, "failed to send desktop notification");
                                }
                            });
                        }
                    }

                    HostCommand::RefreshServerStatus { host_id } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let (status_res, ver_res) =
                                    tokio::join!(client.server_status(), client.server_version());
                                if let Ok((version, _)) = ver_res {
                                    em.emit(RuntimeEvent::ServerVersionLoaded {
                                        host_id: host_id.clone(),
                                        version,
                                    });
                                }
                                let res = status_res
                                    .map(|(status, _)| Box::new(status))
                                    .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::ServerStatusRefreshed {
                                    host_id,
                                    result: res,
                                });
                            });
                        } else {
                            emitter.emit(RuntimeEvent::ServerStatusRefreshed {
                                host_id,
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::EnableTailscale {
                        host_id,
                        allow_tailnet_members,
                    } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let req = TailscaleEnableRequest {
                                    allow_tailnet_members,
                                    hostname: None,
                                    control_url: None,
                                };
                                let res = client
                                    .server_tailscale_enable(&req)
                                    .await
                                    .map(|(resp, _)| resp.tailscale)
                                    .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::TailscaleActionFinished {
                                    host_id,
                                    action: "enable".to_owned(),
                                    result: res,
                                });
                            });
                        } else {
                            emitter.emit(RuntimeEvent::TailscaleActionFinished {
                                host_id,
                                action: "enable".to_owned(),
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::DisableTailscale { host_id } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = client
                                    .server_tailscale_disable()
                                    .await
                                    .map(|(resp, _)| resp.tailscale)
                                    .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::TailscaleActionFinished {
                                    host_id,
                                    action: "disable".to_owned(),
                                    result: res,
                                });
                            });
                        } else {
                            emitter.emit(RuntimeEvent::TailscaleActionFinished {
                                host_id,
                                action: "disable".to_owned(),
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::LoginTailscale { host_id } => {
                        if let Some(client) = connected_client(&hosts, &host_id) {
                            let em = emitter.clone();
                            tokio::spawn(async move {
                                let res = client
                                    .server_tailscale_login()
                                    .await
                                    .map(|(resp, _)| resp.tailscale)
                                    .map_err(|e| e.to_string());
                                em.emit(RuntimeEvent::TailscaleActionFinished {
                                    host_id,
                                    action: "login".to_owned(),
                                    result: res,
                                });
                            });
                        } else {
                            emitter.emit(RuntimeEvent::TailscaleActionFinished {
                                host_id,
                                action: "login".to_owned(),
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::StopLocalServer { host_id, if_idle } => {
                        if matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Restarting { .. } | HostSlot::Stopping { .. })
                        ) {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "stop".to_owned(),
                                result: Err(
                                    "Local Rex server lifecycle action already in progress"
                                        .to_owned(),
                                ),
                            });
                            continue;
                        }
                        if matches!(hosts.get(&host_id), Some(HostSlot::Connected { .. }))
                            && let Some(HostSlot::Connected {
                                client,
                                attach_state,
                                event_task,
                                ..
                            }) = hosts.remove(&host_id)
                        {
                            let stop_epoch = alloc_monotonic_id(&mut next_host_epoch);
                            hosts.insert(
                                host_id.clone(),
                                HostSlot::Stopping { epoch: stop_epoch },
                            );
                            let em = emitter.clone();
                            let itx = internal_tx.clone();
                            tokio::spawn(async move {
                                let req = ServerStopRequest {
                                    if_idle: if_idle.then_some(true),
                                };
                                match client.server_stop(&req).await {
                                    Ok(_) => {
                                        // Close control + data connections immediately so Rex exits
                                        // cleanly without waiting its 1-second grace timeout.
                                        attach_state.clear_all();
                                        client.shutdown();
                                        event_task.abort();
                                        let _ = itx.send(InternalMsg::TeardownHost {
                                            host_id: host_id.clone(),
                                            epoch: stop_epoch,
                                            reason: "Rex server stopped".to_owned(),
                                        });
                                        em.emit(RuntimeEvent::ServerLifecycleFinished {
                                            host_id,
                                            action: "stop".to_owned(),
                                            result: Ok("Local Rex server stopped".to_owned()),
                                        });
                                    }
                                    Err(err) => {
                                        let err_msg = err.to_string();
                                        if let Err(mpsc::error::SendError(
                                            InternalMsg::StopLocalServerFailed {
                                                client,
                                                attach_state,
                                                event_task,
                                                ..
                                            },
                                        )) = itx.send(InternalMsg::StopLocalServerFailed {
                                            host_id: host_id.clone(),
                                            epoch: stop_epoch,
                                            client,
                                            attach_state,
                                            event_task,
                                        }) {
                                            attach_state.clear_all();
                                            client.shutdown();
                                            event_task.abort();
                                        }
                                        em.emit(RuntimeEvent::ServerLifecycleFinished {
                                            host_id,
                                            action: "stop".to_owned(),
                                            result: Err(err_msg),
                                        });
                                    }
                                }
                            });
                        } else {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "stop".to_owned(),
                                result: Err("Local Rex server is not connected".to_owned()),
                            });
                        }
                    }

                    HostCommand::StartLocalServer { host_id } => {
                        let Some(ep) = local_endpoint.clone() else {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "start".to_owned(),
                                result: Err("No local Rex endpoint configured".to_owned()),
                            });
                            continue;
                        };
                        match hosts.get(&host_id) {
                            Some(HostSlot::Restarting { .. } | HostSlot::Stopping { .. }) => {
                                emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                    host_id,
                                    action: "start".to_owned(),
                                    result: Err(
                                        "Local Rex server lifecycle action already in progress"
                                            .to_owned(),
                                    ),
                                });
                                continue;
                            }
                            Some(HostSlot::Connected { .. }) => {
                                emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                    host_id,
                                    action: "start".to_owned(),
                                    result: Ok("Local Rex server is already running".to_owned()),
                                });
                                continue;
                            }
                            Some(HostSlot::Dialing { .. }) => {
                                // Cancel an in-flight / retrying initial dial so Settings → Start
                                // Local Rex Server can launch the server and transition cleanly to
                                // a fresh dial once the socket comes up.
                                if let Some(old_dial) = hosts.remove(&host_id) {
                                    old_dial.teardown();
                                }
                            }
                            None => {}
                        }
                        let start_epoch = alloc_monotonic_id(&mut next_host_epoch);
                        let em = emitter.clone();
                        let itx = internal_tx.clone();
                        let hid = host_id.clone();
                        let task = tokio::spawn(async move {
                            let res = start_local_rex_server(&ep).await;
                            if res.is_ok() {
                                let _ = itx.send(InternalMsg::DialLocalHost {
                                    host_id: hid.clone(),
                                    expected_epoch: Some(start_epoch),
                                });
                            } else {
                                let _ = itx.send(InternalMsg::RestartFinishedFailed {
                                    host_id: hid.clone(),
                                    epoch: start_epoch,
                                });
                            }
                            em.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id: hid,
                                action: "start".to_owned(),
                                result: res,
                            });
                        });
                        hosts.insert(
                            host_id,
                            HostSlot::Restarting {
                                epoch: start_epoch,
                                task,
                            },
                        );
                    }

                    HostCommand::RestartLocalServer { host_id } => {
                        let Some(ep) = local_endpoint.clone() else {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "restart".to_owned(),
                                result: Err("No local Rex endpoint configured".to_owned()),
                            });
                            continue;
                        };
                        if matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Restarting { .. } | HostSlot::Stopping { .. })
                        ) {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "restart".to_owned(),
                                result: Err(
                                    "Local Rex server lifecycle action already in progress"
                                        .to_owned(),
                                ),
                            });
                            continue;
                        }
                        // Cancel active streams & tunnels on this host before stopping the server.
                        teardown_host_streams_and_tunnels(&mut streams, &mut tunnels, &host_id, None);
                        let old_slot = hosts.remove(&host_id);
                        let restart_epoch = alloc_monotonic_id(&mut next_host_epoch);
                        emitter.emit(RuntimeEvent::HostDisconnected {
                            host_id: host_id.clone(),
                            will_reconnect: true,
                            reason: "Restarting Rex server…".to_owned(),
                        });
                        let em = emitter.clone();
                        let itx = internal_tx.clone();
                        let hid = host_id.clone();
                        let task = tokio::spawn(async move {
                            match old_slot {
                                Some(HostSlot::Connected {
                                    client,
                                    attach_state,
                                    event_task,
                                    ..
                                }) => {
                                    let stop_res = client
                                        .server_stop(&ServerStopRequest { if_idle: None })
                                        .await;
                                    attach_state.clear_all();
                                    client.shutdown();
                                    event_task.abort();
                                    if let Err(err) = stop_res {
                                        tracing::warn!(
                                            error = %err,
                                            "server.stop returned error during restart; continuing"
                                        );
                                    }
                                    wait_for_endpoint_down(&ep, Duration::from_secs(3)).await;
                                }
                                Some(other) => {
                                    other.teardown();
                                }
                                None => {}
                            }
                            let res = start_local_rex_server(&ep).await;
                            if res.is_ok() {
                                let _ = itx.send(InternalMsg::DialLocalHost {
                                    host_id: hid.clone(),
                                    expected_epoch: Some(restart_epoch),
                                });
                            } else {
                                let _ = itx.send(InternalMsg::RestartFinishedFailed {
                                    host_id: hid.clone(),
                                    epoch: restart_epoch,
                                });
                            }
                            em.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id: hid,
                                action: "restart".to_owned(),
                                result: res.map(|_| "Restarted local Rex server".to_owned()),
                            });
                        });
                        hosts.insert(
                            host_id,
                            HostSlot::Restarting {
                                epoch: restart_epoch,
                                task,
                            },
                        );
                    }

                    HostCommand::ReconnectLocalServer { host_id } => {
                        if matches!(
                            hosts.get(&host_id),
                            Some(HostSlot::Restarting { .. } | HostSlot::Stopping { .. })
                        ) {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "reconnect".to_owned(),
                                result: Err(
                                    "Local Rex server is currently stopping or restarting"
                                        .to_owned(),
                                ),
                            });
                            continue;
                        }
                        if let Some(ep) = local_endpoint.clone() {
                            begin_host_dial(
                                &mut hosts,
                                &mut streams,
                                &mut tunnels,
                                &mut next_host_epoch,
                                host_id,
                                ep,
                                preferred_local_session_id.clone(),
                                client_label.clone(),
                                initial_dial_retry,
                                &internal_tx,
                            );
                        } else {
                            emitter.emit(RuntimeEvent::ServerLifecycleFinished {
                                host_id,
                                action: "reconnect".to_owned(),
                                result: Err("No local Rex endpoint configured".to_owned()),
                            });
                        }
                    }
                }
            }

            else => return,
        }
    }
}

/// Fetches per-block OSC 7501 `program_status` (plus fallback `pwd`/`process` for non-OSC-7501
/// shell panes) concurrently over Rex's unordered RPC channel and returns one coalesced batch.
async fn hydrate_blocks_concurrent(
    client: ControlClient,
    session_id: String,
    block_ids: Vec<String>,
) -> Vec<HydratedBlockMeta> {
    let sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut join_set = tokio::task::JoinSet::new();

    for block_id in block_ids {
        let client = client.clone();
        let session_id = session_id.clone();
        let sem = Arc::clone(&sem);
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return None;
            };
            let mut meta = HydratedBlockMeta {
                block_id: block_id.clone(),
                ..Default::default()
            };

            let (ps_res, resume_res) = tokio::join!(
                client.terminal_program_status(&session_id, &block_id),
                client.terminal_program_resume_records(&session_id, &block_id),
            );
            match ps_res {
                Ok((ps, _)) => {
                    meta.program_statuses = ps.records;
                }
                Err(err) if err.is_not_found() || err.is_transient_disconnect() => {
                    // Block or session already closed (or host disconnected): skip follow-up
                    // `pwd`/`process` RPCs rather than triggering two more 404 errors.
                    return None;
                }
                Err(_) => {}
            }
            if let Ok((rr, _)) = resume_res {
                meta.program_resume_records = Some(rr.records);
            }

            // Plain shell blocks (without OSC 7501 status records) also hydrate `pwd` and
            // foreground process in parallel so every tab displays a clean project/process card.
            if meta.program_statuses.is_empty() {
                let (pwd_res, proc_res) = tokio::join!(
                    client.terminal_pwd(&session_id, &block_id),
                    client.terminal_process(&session_id, &block_id),
                );
                if let Ok((pwd, _)) = pwd_res {
                    meta.pwd = pwd.pwd;
                }
                if let Ok((proc_info, _)) = proc_res {
                    meta.foreground_process = proc_info
                        .foreground
                        .map(|p| p.name)
                        .or_else(|| proc_info.child.map(|p| p.name));
                }
            }

            if !meta.program_statuses.is_empty()
                || meta.program_resume_records.is_some()
                || meta.pwd.is_some()
                || meta.foreground_process.is_some()
                || meta.title.is_some()
            {
                Some(meta)
            } else {
                None
            }
        });
    }

    let mut out = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(Some(meta)) = res {
            out.push(meta);
        }
    }
    out
}

fn dispatch_simple<F, Fut>(
    hosts: &HashMap<String, HostSlot>,
    emitter: &EventEmitter,
    host_id: String,
    context: &'static str,
    f: F,
) where
    F: FnOnce(ControlClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), rex_proto::ProtoError>> + Send + 'static,
{
    if let Some(client) = connected_client(hosts, &host_id) {
        let em = emitter.clone();
        tokio::spawn(async move {
            if let Err(err) = f(client).await {
                emit_rpc_error(&em, host_id, context, &err);
            }
        });
    }
}

fn spawn_host_event_task(
    ev_client: ControlClient,
    ev_host_id: String,
    ev_pref_sess: Option<String>,
    ev_keymap_req: Arc<ClientKeymapRequest>,
    ev_attach_state: Arc<HostAttachState>,
    ev_emitter: EventEmitter,
    mut notifications: mpsc::UnboundedReceiver<ControlNotification>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut initial_connected_seen = false;
        while let Some(note) = notifications.recv().await {
            match note {
                ControlNotification::Connected {
                    client_id,
                    resumed,
                    api_revision,
                    ..
                } => {
                    ev_emitter.emit(RuntimeEvent::HostConnected {
                        host_id: ev_host_id.clone(),
                        client_id,
                        resumed,
                        api_revision,
                    });
                    if !initial_connected_seen || !resumed {
                        initial_connected_seen = true;
                        ev_attach_state.clear_all();
                        run_host_bootstrap(
                            ev_client.clone(),
                            ev_host_id.clone(),
                            ev_pref_sess.clone(),
                            Arc::clone(&ev_keymap_req),
                            Arc::clone(&ev_attach_state),
                            ev_emitter.clone(),
                        )
                        .await;
                    }
                }
                ControlNotification::Disconnected {
                    will_reconnect,
                    reason,
                } => {
                    ev_emitter.emit(RuntimeEvent::HostDisconnected {
                        host_id: ev_host_id.clone(),
                        will_reconnect,
                        reason,
                    });
                }
                ControlNotification::Event { seq, event } => {
                    if let ServerEvent::SessionDestroyed { ref session_id } = *event {
                        ev_attach_state.clear_session(session_id);
                    }
                    forward_server_event(&ev_emitter, &ev_host_id, seq, *event);
                }
            }
        }
    })
}

/// Returns `true` when an initial control dial failure is transient (e.g., Tailscale/TLS timeout,
/// TCP refused while a remote host wakes from sleep, or socket not yet listening) and should
/// retry automatically with exponential backoff rather than permanently failing the host.
fn is_retryable_initial_dial_error(err: &rex_proto::ProtoError) -> bool {
    matches!(
        err,
        rex_proto::ProtoError::Timeout(_)
            | rex_proto::ProtoError::Transport(_)
            | rex_proto::ProtoError::Io(_)
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_host_dial(
    host_id: String,
    epoch: u64,
    endpoint: RexEndpoint,
    preferred_session_id: Option<String>,
    client_label: Option<String>,
    retry: InitialDialRetryConfig,
    mut cancel_rx: watch::Receiver<bool>,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut attempt: u32 = 0;
        let mut backoff = retry.initial_backoff.max(Duration::from_millis(10));
        let max_backoff = retry.max_backoff.max(backoff);

        loop {
            if *cancel_rx.borrow() {
                return;
            }
            attempt = attempt.saturating_add(1);
            let mut cfg = ControlConfig::new(endpoint.clone());
            cfg.client_info.label = client_label.clone();

            let connect_res = tokio::select! {
                biased;
                changed = cancel_rx.changed() => {
                    let _ = changed;
                    return;
                }
                res = ControlClient::connect(cfg) => res,
            };

            match connect_res {
                Ok((client, welcome, notifications)) => {
                    if *cancel_rx.borrow() {
                        client.shutdown();
                        return;
                    }
                    tracing::info!(
                        host_id = %host_id,
                        epoch,
                        attempt,
                        client_id = %welcome.client.id,
                        api_revision = welcome.api_revision,
                        "connected to Rex host"
                    );
                    if let Err(mpsc::error::SendError(InternalMsg::HostEstablished {
                        client, ..
                    })) = internal_tx.send(InternalMsg::HostEstablished {
                        host_id,
                        epoch,
                        preferred_session_id,
                        client: Box::new(client),
                        notifications,
                    }) {
                        client.shutdown();
                    }
                    return;
                }
                Err(err) => {
                    if *cancel_rx.borrow() {
                        return;
                    }
                    let message = err.to_string();
                    if retry.enabled && is_retryable_initial_dial_error(&err) {
                        if attempt == 1 {
                            tracing::warn!(
                                host_id = %host_id,
                                epoch,
                                attempt,
                                next_retry_ms = backoff.as_millis() as u64,
                                error = %message,
                                "initial Rex host dial failed transiently; scheduling automatic retry"
                            );
                        } else {
                            tracing::debug!(
                                host_id = %host_id,
                                epoch,
                                attempt,
                                next_retry_ms = backoff.as_millis() as u64,
                                error = %message,
                                "retrying initial Rex host dial"
                            );
                        }
                        if internal_tx
                            .send(InternalMsg::HostDialRetrying {
                                host_id: host_id.clone(),
                                epoch,
                                reason: message,
                            })
                            .is_err()
                        {
                            return;
                        }
                        let sleep = tokio::time::sleep(backoff);
                        tokio::select! {
                            biased;
                            changed = cancel_rx.changed() => {
                                let _ = changed;
                                return;
                            }
                            _ = sleep => {}
                        }
                        backoff = backoff.saturating_mul(2).min(max_backoff);
                    } else {
                        let _ = internal_tx.send(InternalMsg::HostDialFailed {
                            host_id,
                            epoch,
                            message,
                        });
                        return;
                    }
                }
            }
        }
    })
}

async fn run_host_bootstrap(
    client: ControlClient,
    host_id: String,
    preferred_session_id: Option<String>,
    keymap_req: Arc<ClientKeymapRequest>,
    attach_state: Arc<HostAttachState>,
    emitter: EventEmitter,
) {
    let boot_req = SessionBootstrapRequest {
        event_scope: "all".into(),
        preferred_session_id,
        attach_session_ids: None,
        data_tickets: Some(vec![DataTicketSpec::terminal_v1()]),
    };

    let (boot_res, km_res, hosts_res, clients_res, ver_res) = tokio::join!(
        client.bootstrap(&boot_req),
        client.client_keymap(&keymap_req),
        client.hosts_list(),
        client.client_list(),
        client.server_version(),
    );

    if let Ok((version, _)) = ver_res {
        emitter.emit(RuntimeEvent::ServerVersionLoaded {
            host_id: host_id.clone(),
            version,
        });
    }

    if let Ok((clients, _)) = clients_res {
        emitter.emit(RuntimeEvent::ClientsListed {
            host_id: host_id.clone(),
            clients,
        });
    }

    match boot_res {
        Ok((bootstrap, seq)) => {
            if let Some(sel) = &bootstrap.selected_session {
                attach_state.mark_attached(&sel.session.session_id);
            }
            for att in &bootstrap.attached_sessions {
                attach_state.mark_attached(&att.session.session_id);
            }
            emitter.emit(RuntimeEvent::BootstrapReady {
                host_id: host_id.clone(),
                bootstrap: Box::new(bootstrap),
                seq,
            });
        }
        Err(err) => emit_rpc_error(&emitter, host_id.clone(), "session.bootstrap", &err),
    }

    match km_res {
        Ok((keymap, seq)) => emitter.emit(RuntimeEvent::KeymapUpdated {
            host_id: host_id.clone(),
            keymap: Box::new(keymap),
            seq,
        }),
        Err(err) => emit_rpc_error(&emitter, host_id.clone(), "client.keymap", &err),
    }

    if let Ok((hosts, _)) = hosts_res {
        emitter.emit(RuntimeEvent::HostsListUpdated { host_id, hosts });
    }
}

fn forward_server_event(emitter: &EventEmitter, host_id: &str, seq: u64, event: ServerEvent) {
    match event {
        ServerEvent::ClientPromptRequested(request) => {
            emitter.emit(RuntimeEvent::PromptRequested {
                host_id: host_id.to_owned(),
                seq,
                request: Box::new(request),
            });
        }
        ServerEvent::ClientPromptEnded(ev) => {
            emitter.emit(RuntimeEvent::PromptEnded {
                host_id: host_id.to_owned(),
                seq,
                event: ev,
            });
        }
        ServerEvent::ClientPerformRequested(request) => {
            emitter.emit(RuntimeEvent::PerformRequested {
                host_id: host_id.to_owned(),
                seq,
                request: Box::new(request),
            });
        }
        ServerEvent::ClientCallRequested(request) => {
            emitter.emit(RuntimeEvent::CallRequested {
                host_id: host_id.to_owned(),
                seq,
                request,
            });
        }
        other => {
            emitter.emit(RuntimeEvent::ControlEvent {
                host_id: host_id.to_owned(),
                seq,
                event: Box::new(other),
            });
        }
    }
}

async fn run_block_stream_task(
    control: ControlClient,
    attach_state: Arc<HostAttachState>,
    key: BlockKey,
    initial_ticket: Option<String>,
    mut cancel_rx: oneshot::Receiver<()>,
    emitter: EventEmitter,
) {
    let emit_stream = |kind: DataStreamEventKind| {
        emitter.emit(RuntimeEvent::DataStream(DataStreamEvent {
            host_id: key.host_id.clone(),
            session_id: key.session_id.clone(),
            block_id: key.block_id.clone(),
            kind,
        }));
    };

    // Ensure the control socket has attached to `key.session_id` before issuing `data.connect`,
    // preventing the Rex `409 conflict` race when switching to a cold session or opening a remote tab.
    if initial_ticket.is_none() {
        let attach_res = tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                emit_stream(DataStreamEventKind::Closed {
                    action: DataCloseAction::StreamEnded,
                });
                return;
            }
            res = attach_state.ensure_attached(&control, &key.session_id, false) => res,
        };
        if let Err(err) = attach_res {
            if err.is_not_found() {
                emit_stream(DataStreamEventKind::Closed {
                    action: DataCloseAction::BlockClosed,
                });
            } else {
                emit_stream(DataStreamEventKind::Error {
                    message: err.to_string(),
                });
            }
            return;
        }
    }

    let connect_res = tokio::select! {
        biased;
        _ = &mut cancel_rx => {
            emit_stream(DataStreamEventKind::Closed {
                action: DataCloseAction::StreamEnded,
            });
            return;
        }
        res = async {
            match initial_ticket {
                Some(ticket) => {
                    TerminalDataStream::connect_with_ticket(
                        control.endpoint().clone(),
                        key.session_id.clone(),
                        key.block_id.clone(),
                        "terminal",
                        &ticket,
                    )
                    .await
                }
                None => TerminalDataStream::connect(&control, &key.session_id, &key.block_id).await,
            }
        } => res,
    };

    // Defense-in-depth: if `data.connect` still hits `409 conflict` (e.g. after a transparent
    // control reconnect where server-side attachments reset), force-attach and retry once.
    let connect_res = match connect_res {
        Err(ref err) if err.is_conflict() => {
            tracing::debug!(
                host = %key.host_id,
                session = %key.session_id,
                block = %key.block_id,
                "data.connect hit 409 conflict; attaching session and retrying once"
            );
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    emit_stream(DataStreamEventKind::Closed {
                        action: DataCloseAction::StreamEnded,
                    });
                    return;
                }
                res = async {
                    match attach_state
                        .ensure_attached(&control, &key.session_id, true)
                        .await
                    {
                        Ok(_) => {
                            TerminalDataStream::connect(
                                &control,
                                &key.session_id,
                                &key.block_id,
                            )
                            .await
                        }
                        Err(attach_err) => Err(attach_err),
                    }
                } => res,
            }
        }
        other => other,
    };

    let mut stream = match connect_res {
        Ok(s) => s,
        Err(err) if err.is_not_found() => {
            tracing::debug!(
                host = %key.host_id,
                session = %key.session_id,
                block = %key.block_id,
                error = %err,
                "data.connect target block/session no longer exists"
            );
            emit_stream(DataStreamEventKind::Closed {
                action: DataCloseAction::BlockClosed,
            });
            return;
        }
        Err(err) => {
            emit_stream(DataStreamEventKind::Error {
                message: err.to_string(),
            });
            return;
        }
    };

    if !matches!(
        cancel_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        let _ = stream.close_clean().await;
        emit_stream(DataStreamEventKind::Closed {
            action: DataCloseAction::StreamEnded,
        });
        return;
    }

    emit_stream(DataStreamEventKind::Opened {
        welcome: stream.welcome(),
    });

    let mut scanner = GhostSnpBoundaryScanner::new();
    let mut apc_framer = RexApcFramer::new(stream.channel_nonce());

    loop {
        tokio::select! {
            biased;

            _ = &mut cancel_rx => {
                let _ = stream.close_clean().await;
                emit_stream(DataStreamEventKind::Closed {
                    action: DataCloseAction::StreamEnded,
                });
                return;
            }

            res = stream.next_chunk() => {
                match res {
                    Ok(TerminalStreamChunk::Bytes(chunk)) => {
                        let bytes_received = stream.bytes_received();
                        if !scanner.is_finished() {
                            let (snap, live, finished_bytes) = scanner.scan_split(&chunk);
                            if !snap.is_empty() {
                                emit_stream(DataStreamEventKind::SnapshotChunk {
                                    bytes: chunk.slice_ref(snap),
                                    bytes_received,
                                });
                            }
                            if let Some(snapshot_bytes) = finished_bytes {
                                emit_stream(DataStreamEventKind::SnapshotComplete { snapshot_bytes });
                            }
                            if !live.is_empty() {
                                dispatch_framed_live(&mut apc_framer, live, bytes_received, &emit_stream);
                            }
                        } else {
                            dispatch_framed_live(&mut apc_framer, &chunk, bytes_received, &emit_stream);
                        }
                    }
                    Ok(TerminalStreamChunk::Resumed { bytes_received, welcome }) => {
                        update_apc_framer_nonce(
                            &mut apc_framer,
                            welcome.channel_nonce,
                            bytes_received,
                            &emit_stream,
                        );
                        emit_stream(DataStreamEventKind::Resumed { bytes_received, welcome });
                    }
                    Ok(TerminalStreamChunk::Closed(action)) => {
                        match action {
                            DataCloseAction::BlockClosed
                            | DataCloseAction::StreamEnded
                            | DataCloseAction::ProviderUnavailable => {
                                emit_stream(DataStreamEventKind::Closed { action });
                                return;
                            }
                            DataCloseAction::Resume { .. }
                            | DataCloseAction::ReconnectFreshSnapshot
                            | DataCloseAction::ProviderFailed
                            | DataCloseAction::ProviderCanceled
                            | DataCloseAction::HandshakeRejected { .. } => {
                                // Recover seamlessly via byte-counted RESUME or fresh ticket fallback.
                                let mut backoff = Duration::from_millis(150);
                                let mut recovered = false;
                                for _attempt in 0..6 {
                                    tokio::select! {
                                        biased;
                                        _ = &mut cancel_rx => {
                                            let _ = stream.close_clean().await;
                                            emit_stream(DataStreamEventKind::Closed {
                                                action: DataCloseAction::StreamEnded,
                                            });
                                            return;
                                        }
                                        _ = tokio::time::sleep(backoff) => {}
                                    }

                                    let recover_res = tokio::select! {
                                        biased;
                                        _ = &mut cancel_rx => {
                                            let _ = stream.close_clean().await;
                                            emit_stream(DataStreamEventKind::Closed {
                                                action: DataCloseAction::StreamEnded,
                                            });
                                            return;
                                        }
                                        res = stream.recover_or_reopen(&control) => res,
                                    };

                                    match recover_res {
                                        Ok(RecoveryOutcome::ResumedInPlace { bytes_received, welcome }) => {
                                            update_apc_framer_nonce(
                                                &mut apc_framer,
                                                welcome.channel_nonce,
                                                bytes_received,
                                                &emit_stream,
                                            );
                                            emit_stream(DataStreamEventKind::Resumed {
                                                bytes_received,
                                                welcome,
                                            });
                                            recovered = true;
                                            break;
                                        }
                                        Ok(RecoveryOutcome::ReopenedFreshSnapshot { welcome }) => {
                                            scanner = GhostSnpBoundaryScanner::new();
                                            apc_framer = RexApcFramer::new(welcome.channel_nonce);
                                            emit_stream(DataStreamEventKind::ReopenedFreshSnapshot {
                                                welcome,
                                            });
                                            recovered = true;
                                            break;
                                        }
                                        Err(err) if err.is_not_found() => {
                                            tracing::debug!(
                                                block_id = %key.block_id,
                                                error = %err,
                                                "data stream target no longer exists during recovery; stopping retries"
                                            );
                                            emit_stream(DataStreamEventKind::Closed {
                                                action: DataCloseAction::BlockClosed,
                                            });
                                            return;
                                        }
                                        Err(err) if err.is_conflict() => {
                                            tracing::debug!(
                                                block_id = %key.block_id,
                                                error = %err,
                                                "data stream recovery hit 409 conflict; re-attaching session"
                                            );
                                            tokio::select! {
                                                biased;
                                                _ = &mut cancel_rx => {
                                                    let _ = stream.close_clean().await;
                                                    emit_stream(DataStreamEventKind::Closed {
                                                        action: DataCloseAction::StreamEnded,
                                                    });
                                                    return;
                                                }
                                                _ = attach_state.ensure_attached(&control, &key.session_id, true) => {}
                                            }
                                            backoff = (backoff * 2).min(Duration::from_secs(2));
                                        }
                                        Err(err) => {
                                            tracing::debug!(
                                                block_id = %key.block_id,
                                                error = %err,
                                                "data stream recovery attempt failed"
                                            );
                                            backoff = (backoff * 2).min(Duration::from_secs(2));
                                        }
                                    }
                                }
                                if !recovered {
                                    emit_stream(DataStreamEventKind::Closed { action });
                                    return;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        emit_stream(DataStreamEventKind::Error {
                            message: err.to_string(),
                        });
                        return;
                    }
                }
            }
        }
    }
}

fn update_apc_framer_nonce(
    framer: &mut RexApcFramer,
    new_nonce: u64,
    bytes_received: u64,
    mut emit: impl FnMut(DataStreamEventKind),
) {
    if framer.expected_nonce() != new_nonce {
        for item in framer.finish() {
            if let FramedChunk::VtBytes(vt) = item {
                emit(DataStreamEventKind::LiveVtChunk {
                    bytes: vt,
                    bytes_received,
                });
            }
        }
        *framer = RexApcFramer::new(new_nonce);
    }
}

fn dispatch_framed_live<F>(framer: &mut RexApcFramer, bytes: &[u8], bytes_received: u64, emit: &F)
where
    F: Fn(DataStreamEventKind),
{
    for item in framer.feed(bytes) {
        match item {
            FramedChunk::VtBytes(vt) => {
                emit(DataStreamEventKind::LiveVtChunk {
                    bytes: vt,
                    bytes_received,
                });
            }
            FramedChunk::Control(ctrl) => {
                emit(DataStreamEventKind::RexApc(ctrl));
            }
        }
    }
}

const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
const MAX_PORTS_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// Fast probe returning `true` if `endpoint` currently accepts a local Unix or TCP connection.
async fn endpoint_is_reachable(endpoint: &RexEndpoint) -> bool {
    match endpoint {
        RexEndpoint::Unix(path) => tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::UnixStream::connect(path),
        )
        .await
        .is_ok_and(|res| res.is_ok()),
        RexEndpoint::Tcp { host, port, .. } => tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::TcpStream::connect((host.as_str(), *port)),
        )
        .await
        .is_ok_and(|res| res.is_ok()),
        RexEndpoint::Ssh { .. } => false,
    }
}

/// Waits up to `timeout` for a stopping local Rex server endpoint to stop accepting connections.
async fn wait_for_endpoint_down(endpoint: &RexEndpoint, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if !endpoint_is_reachable(endpoint).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Starts the local Rex server cleanly (preferring an enabled systemd user unit such as
/// `rex-server.service` or `rex.service`, otherwise falling back to `rex server start`)
/// and waits until `endpoint` becomes reachable.
async fn start_local_rex_server(endpoint: &RexEndpoint) -> Result<String, String> {
    if endpoint_is_reachable(endpoint).await {
        return Ok("Local Rex server is already running".to_owned());
    }

    let endpoint_clone = endpoint.clone();
    let launch_note = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let is_default_unix = endpoint_clone == RexEndpoint::discover_default();
        if is_default_unix {
            for unit in ["rex-server.service", "rex.service"] {
                let enabled = std::process::Command::new("systemctl")
                    .args(["--user", "is-enabled", "--quiet", unit])
                    .status()
                    .is_ok_and(|s| s.success());
                if enabled {
                    let out = std::process::Command::new("systemctl")
                        .args(["--user", "start", unit])
                        .output()
                        .map_err(|e| format!("failed to run systemctl for {unit}: {e}"))?;
                    if out.status.success() {
                        return Ok(format!("Started local Rex server via {unit}"));
                    }
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    return Err(if stderr.is_empty() {
                        format!("systemctl --user start {unit} failed")
                    } else {
                        stderr
                    });
                }
            }
        }

        let mut cmd = std::process::Command::new("rex");
        cmd.args(["server", "start"]);
        if let RexEndpoint::Unix(path) = &endpoint_clone
            && !is_default_unix
        {
            cmd.args(["--listen", &format!("unix://{}", path.display())]);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("failed to spawn `rex server start`: {e}"))?;
        if out.status.success() {
            Ok("Started local Rex server".to_owned())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(if detail.is_empty() {
                format!("`rex server start` exited with {}", out.status)
            } else {
                detail
            })
        }
    })
    .await
    .map_err(|e| format!("server start task failed: {e}"))??;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if endpoint_is_reachable(endpoint).await {
            return Ok(launch_note);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    Err("Rex server started, but its socket did not become ready within 5s".to_owned())
}

/// Local filesystem fallback for `com.superlogical.terminal.list_dir` when local Rex block is
/// offline/headless.
pub fn list_dir_local_fs(
    path: &str,
    prefix: Option<&str>,
    include_files: bool,
    limit: u32,
) -> Result<TerminalListDirResponse, String> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let home_str = home.to_string_lossy().into_owned();
    let expanded = if path.trim().is_empty() || path == "~" {
        home.clone()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    };
    let display_path = expanded.to_string_lossy().into_owned();
    let meta = match std::fs::metadata(&expanded) {
        Ok(m) => m,
        Err(err) => {
            let status = match err.kind() {
                std::io::ErrorKind::NotFound => ListDirStatus::Missing,
                std::io::ErrorKind::PermissionDenied => ListDirStatus::Denied,
                _ => ListDirStatus::Missing,
            };
            return Ok(TerminalListDirResponse {
                status,
                path: display_path,
                home: home_str,
                entries: Vec::new(),
                truncated: false,
            });
        }
    };
    if !meta.is_dir() {
        return Ok(TerminalListDirResponse {
            status: ListDirStatus::NotDir,
            path: display_path,
            home: home_str,
            entries: Vec::new(),
            truncated: false,
        });
    }
    let read_dir = match std::fs::read_dir(&expanded) {
        Ok(rd) => rd,
        Err(err) => {
            let status = if err.kind() == std::io::ErrorKind::PermissionDenied {
                ListDirStatus::Denied
            } else {
                ListDirStatus::Missing
            };
            return Ok(TerminalListDirResponse {
                status,
                path: display_path,
                home: home_str,
                entries: Vec::new(),
                truncated: false,
            });
        }
    };

    let prefix_lower = prefix
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let cap = if limit == 0 { 2000 } else { limit as usize };

    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(pref) = &prefix_lower
            && !name.to_ascii_lowercase().starts_with(pref)
        {
            continue;
        }
        let symlink = entry.file_type().is_ok_and(|ft| ft.is_symlink());
        let is_dir = entry.path().is_dir();
        if !include_files && !is_dir {
            continue;
        }
        entries.push(ProtoDirEntry {
            name,
            file: !is_dir,
            symlink,
        });
    }
    entries.sort_by(|a, b| {
        a.file.cmp(&b.file).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    let truncated = entries.len() > cap;
    entries.truncate(cap);
    Ok(TerminalListDirResponse {
        status: ListDirStatus::Ok,
        path: display_path,
        home: home_str,
        entries,
        truncated,
    })
}

async fn read_clipboard_paginated(
    client: &ControlClient,
    session_id: &str,
    block_id: &str,
    clipboard_id: u64,
    expected_bytes: u64,
) -> Result<String, String> {
    let cap = (expected_bytes as usize).min(MAX_CLIPBOARD_BYTES);
    let mut out = String::with_capacity(cap.min(256 * 1024));
    let mut offset = 0u64;
    for _ in 0..256 {
        let (resp, _) = client
            .terminal_clipboard_read(
                session_id,
                block_id,
                TerminalClipboardReadArgs {
                    id: Some(clipboard_id),
                    offset: Some(offset),
                    max_bytes: Some(49_152),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        if resp.id != clipboard_id {
            return Err("clipboard buffer superseded".to_owned());
        }
        if out.len().saturating_add(resp.data.len()) > MAX_CLIPBOARD_BYTES {
            return Err("clipboard payload exceeds 4 MiB limit".to_owned());
        }
        offset = offset.saturating_add(resp.data.len() as u64);
        out.push_str(&resp.data);
        if resp.eof || resp.data.is_empty() {
            return Ok(out);
        }
    }
    Err("clipboard read pagination limit exceeded".to_owned())
}

async fn read_ports_blob_paginated(
    client: &ControlClient,
    session_id: &str,
    block_id: &str,
    blob_id: u64,
) -> Result<TerminalPortsResponse, String> {
    let mut json_buf = String::new();
    let mut offset = 0u64;
    for _ in 0..64 {
        let (resp, _) = client
            .terminal_blob_read(
                session_id,
                block_id,
                TerminalBlobReadArgs {
                    id: Some(blob_id),
                    offset: Some(offset),
                    max_bytes: Some(49_152),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        if json_buf.len().saturating_add(resp.data.len()) > MAX_PORTS_BLOB_BYTES {
            return Err("ports blob exceeds 2 MiB limit".to_owned());
        }
        offset = offset.saturating_add(resp.data.len() as u64);
        json_buf.push_str(&resp.data);
        if resp.eof || resp.data.is_empty() {
            return serde_json::from_str::<TerminalPortsResponse>(&json_buf)
                .map_err(|e| format!("invalid ports blob JSON: {e}"));
        }
    }
    Err("ports blob pagination limit exceeded".to_owned())
}

async fn run_port_tunnel(
    client: ControlClient,
    tunnel_id: u64,
    key: BlockKey,
    remote_host: String,
    remote_port: u16,
    mut cancel_rx: watch::Receiver<bool>,
    emitter: EventEmitter,
) {
    if *cancel_rx.borrow() {
        return;
    }

    let listener = match TcpListener::bind(("127.0.0.1", remote_port)).await {
        Ok(l) => l,
        Err(_) => match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(err) => {
                if !*cancel_rx.borrow() {
                    emitter.emit(RuntimeEvent::TunnelFailed {
                        tunnel_id,
                        key,
                        remote_port,
                        error: format!("failed to bind local listener: {err}"),
                    });
                }
                return;
            }
        },
    };
    let local_port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            if !*cancel_rx.borrow() {
                emitter.emit(RuntimeEvent::TunnelFailed {
                    tunnel_id,
                    key,
                    remote_port,
                    error: err.to_string(),
                });
            }
            return;
        }
    };

    if *cancel_rx.borrow() {
        return;
    }

    let dial_opts = TunnelDialOptions {
        host: remote_host,
        port: remote_port,
        client_address: Some(format!("127.0.0.1:{local_port}")),
    };
    let req = SessionNewBlockRequest {
        session_id: key.session_id.clone(),
        flavor: "com.superlogical.tunnel.dial".to_owned(),
        label: Some(format!("forward :{local_port} -> :{remote_port}")),
        options: serde_json::to_value(dial_opts).ok(),
    };
    let tunnel_block_id = match client.session_new_block(&req).await {
        Ok((resp, _)) => match resp.block_id {
            Some(id) if !id.is_empty() => id,
            _ => {
                if !*cancel_rx.borrow() {
                    emitter.emit(RuntimeEvent::TunnelFailed {
                        tunnel_id,
                        key,
                        remote_port,
                        error: "tunnel.dial returned no block_id".to_owned(),
                    });
                }
                return;
            }
        },
        Err(err) => {
            if !*cancel_rx.borrow() {
                emitter.emit(RuntimeEvent::TunnelFailed {
                    tunnel_id,
                    key,
                    remote_port,
                    error: err.to_string(),
                });
            }
            return;
        }
    };

    // If cancelled while `session_new_block` was in flight, immediately close the newly created
    // server-side tunnel block and exit WITHOUT emitting `TunnelStarted`!
    if *cancel_rx.borrow() {
        let _ = client
            .block_close(&BlockCloseRequest {
                session_id: key.session_id,
                block_id: tunnel_block_id,
                undoable: Some(false),
            })
            .await;
        return;
    }

    emitter.emit(RuntimeEvent::TunnelStarted {
        tunnel_id,
        key: key.clone(),
        tunnel_block_id: tunnel_block_id.clone(),
        remote_port,
        local_port,
    });

    let mut conn_seq = 0u64;
    loop {
        if *cancel_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((tcp, _peer)) = accepted else {
                    break;
                };
                let _ = tcp.set_nodelay(true);
                conn_seq = conn_seq.saturating_add(1);
                let data_ref_id = format!("conn:{tunnel_id}:{conn_seq}");
                let c = client.clone();
                let sess = key.session_id.clone();
                let tblk = tunnel_block_id.clone();
                let conn_cancel = cancel_rx.clone();
                tokio::spawn(async move {
                    let Ok((ticket_resp, _)) = c
                        .data_connect(&DataConnectRequest {
                            session_id: sess,
                            block_id: tblk,
                            data_ref_id,
                            subprotocol: Some(rex_proto::DATA_BYTES_SUBPROTOCOL.to_owned()),
                        })
                        .await
                    else {
                        return;
                    };
                    let Ok(stream) =
                        BytesDataStream::connect_with_ticket(c.endpoint(), &ticket_resp.ticket)
                            .await
                    else {
                        return;
                    };
                    let _ = stream.bridge_io(tcp, conn_cancel).await;
                });
            }
        }
    }
}

/// Test-only driver exercising the exact production `HostSlotPhase`, `accepts_host_established`,
/// `stream_ended_matches`, and `HostAttachState` transitions while emitting JSONL traces matching
/// `formal/app/HostManagerLifecycle.tla` for `everystate conform`.
#[cfg(test)]
pub struct HostManagerConformDriver {
    slot: Option<HostSlotPhase>,
    next_host_epoch: u64,
    next_stream_gen: u64,
    tracked_stream: Option<(u64, u64)>,
    attach_state: HostAttachState,
    lines: Vec<String>,
}

#[cfg(test)]
impl HostManagerConformDriver {
    pub fn new() -> Self {
        let mut driver = Self {
            slot: None,
            next_host_epoch: 0,
            next_stream_gen: 0,
            tracked_stream: None,
            attach_state: HostAttachState::default(),
            lines: Vec::new(),
        };
        let init = serde_json::json!({
            "state": driver.conform_state(),
        });
        driver.lines.push(init.to_string());
        driver
    }

    pub fn conform_state(&self) -> serde_json::Value {
        let (host_state, established_epoch) = match self.slot {
            None => ("Removed", 0),
            Some(HostSlotPhase::Dialing { .. }) => ("Dialing", 0),
            Some(HostSlotPhase::Connected { epoch }) => ("Connected", epoch),
            Some(HostSlotPhase::Restarting { .. } | HostSlotPhase::Stopping { .. }) => {
                ("Removed", 0)
            }
        };
        serde_json::json!({
            "hostState": host_state,
            "hostEpoch": self.next_host_epoch,
            "establishedEpoch": established_epoch,
            "trackedStreamGen": self.tracked_stream.map_or(0, |(g, _)| g),
            "attachEpoch": self.attach_state.current_epoch(),
            "attached": self.attach_state.is_attached("s1"),
        })
    }

    fn push_action(&mut self, action: &str) {
        let obs = serde_json::json!({
            "action": action,
            "state": self.conform_state(),
        });
        self.lines.push(obs.to_string());
    }

    /// Records a transition for state-variable-quantified TLA+ actions (`DialComplete`,
    /// `RecvHostEstablished`, `StreamFinish`, `RecvStreamEnded`, `AttachCompleteOk`) where
    /// `everystate conform` matches via `state` (omitting `action`; `step` is informational).
    fn push_quantified_step(&mut self, step: &str, detail: serde_json::Value) {
        let obs = serde_json::json!({
            "step": step,
            "detail": detail,
            "state": self.conform_state(),
        });
        self.lines.push(obs.to_string());
    }

    pub fn cmd_add_host(&mut self) -> u64 {
        let epoch = alloc_monotonic_id(&mut self.next_host_epoch);
        self.slot = Some(HostSlotPhase::Dialing { epoch });
        self.push_action("CmdAddHost");
        epoch
    }

    pub fn dial_complete(&mut self, epoch: u64) {
        self.push_quantified_step("DialComplete", serde_json::json!([epoch]));
    }

    pub fn recv_host_established(&mut self, epoch: u64) -> bool {
        let accepted = accepts_host_established(self.slot, epoch);
        if accepted {
            if self
                .tracked_stream
                .is_some_and(|(_, host_epoch)| host_epoch != epoch)
            {
                self.tracked_stream = None;
            }
            self.slot = Some(HostSlotPhase::Connected { epoch });
        }
        self.push_quantified_step("RecvHostEstablished", serde_json::json!([epoch]));
        accepted
    }

    pub fn cmd_remove_host(&mut self) {
        self.slot = None;
        self.tracked_stream = None;
        self.push_action("CmdRemoveHost");
    }

    pub fn cmd_open_stream(&mut self) -> Option<u64> {
        let Some(HostSlotPhase::Connected { epoch }) = self.slot else {
            return None;
        };
        if self.tracked_stream.is_some() {
            return None;
        }
        let stream_gen = alloc_monotonic_id(&mut self.next_stream_gen);
        self.tracked_stream = Some((stream_gen, epoch));
        self.push_action("CmdOpenStream");
        Some(stream_gen)
    }

    pub fn cmd_close_stream(&mut self) {
        self.tracked_stream = None;
        self.push_action("CmdCloseStream");
    }

    pub fn stream_finish(&mut self) {
        self.push_quantified_step("StreamFinish", serde_json::json!([]));
    }

    pub fn recv_stream_ended(&mut self, stream_gen: u64) -> bool {
        let removed = stream_ended_matches(self.tracked_stream.map(|(g, _)| g), stream_gen);
        if removed {
            self.tracked_stream = None;
        }
        self.push_quantified_step("RecvStreamEnded", serde_json::json!([stream_gen]));
        removed
    }

    pub fn attach_begin(&mut self) -> u64 {
        let my_epoch = {
            let mut g = self
                .attach_state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur = g.epoch;
            g.slots.insert(
                "s1".to_owned(),
                SessionAttachSlot::Attaching {
                    epoch: cur,
                    notify: Arc::new(Notify::new()),
                },
            );
            cur
        };
        self.push_action("AttachBegin");
        my_epoch
    }

    pub fn attach_reconnect_clear(&mut self) {
        self.attach_state.clear_all();
        self.push_action("AttachReconnectClear");
    }

    pub fn attach_complete_ok(&mut self, my_epoch: u64) -> bool {
        let notify = self
            .attach_state
            .complete_attach_for_epoch("s1", my_epoch, true);
        let applied = notify.is_some();
        if let Some(n) = notify {
            n.notify_waiters();
        }
        self.push_quantified_step("AttachCompleteOk", serde_json::json!([my_epoch]));
        applied
    }

    pub fn to_jsonl(&self) -> String {
        let mut out = self.lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
impl Default for HostManagerConformDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::*;

    fn make_synthetic_ghostsnp_stream(nonce: u64) -> (Vec<u8>, usize) {
        let mut buf = Vec::new();
        // Header: GHOSTSNP v1 (10 bytes)
        buf.extend_from_slice(b"GHOSTSNP");
        buf.extend_from_slice(&1u16.to_le_bytes());

        // Record 1: TERMINAL (tag=1, payload=4 bytes)
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&[1, 2, 3, 4]);

        // Record 2: FINISH (tag=6, payload=0 bytes)
        buf.extend_from_slice(&6u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());

        let snapshot_len = buf.len();
        // Post-snapshot authenticated resize APC + plain VT bytes
        let apc = format!(
            "\x1b_rex1;{nonce};{{\"type\":\"resize\",\"cols\":120,\"rows\":40,\"cell_width_px\":8,\"cell_height_px\":16,\"owner\":null}}\x1b\\"
        );
        buf.extend_from_slice(apc.as_bytes());
        buf.extend_from_slice(b"prompt$ ");
        (buf, snapshot_len)
    }

    #[test]
    fn ghostsnp_boundary_scanner_splits_snapshot_and_verifies_trailing_rex_apcs() {
        let nonce = 777_888_999_u64;
        let (raw, expected_snap_len) = make_synthetic_ghostsnp_stream(nonce);

        for chunk_size in [1usize, 2, 5, 17, raw.len()] {
            let mut scanner = GhostSnpBoundaryScanner::new();
            let mut framer = RexApcFramer::new(nonce);
            let mut snap_out = Vec::new();
            let mut vt_out = Vec::new();
            let mut apcs = Vec::new();
            let mut finished_at = None;

            for chunk in raw.chunks(chunk_size) {
                let (snap, live, fin) = scanner.scan_split(chunk);
                snap_out.extend_from_slice(snap);
                if let Some(n) = fin {
                    finished_at = Some(n);
                }
                if !live.is_empty() {
                    for item in framer.feed(live) {
                        match item {
                            FramedChunk::VtBytes(b) => vt_out.extend_from_slice(&b),
                            FramedChunk::Control(c) => apcs.push(c),
                        }
                    }
                }
            }

            assert_eq!(snap_out.len(), expected_snap_len, "chunk_size={chunk_size}");
            assert_eq!(
                finished_at,
                Some(expected_snap_len as u64),
                "chunk_size={chunk_size}"
            );
            assert_eq!(vt_out, b"prompt$ ", "chunk_size={chunk_size}");
            assert_eq!(
                apcs,
                vec![RexControlMessage::Resize {
                    cols: 120,
                    rows: 40,
                    cell_width_px: 8,
                    cell_height_px: 16,
                    owner: None,
                }],
                "chunk_size={chunk_size}"
            );
        }
    }

    /// Strictly read-only live integration test against local `/run/user/1000/rex/server.sock`.
    ///
    /// Skips cleanly if local Rex server socket is absent. Never creates, modifies, focuses,
    /// owns, or closes any session/window/block.
    #[tokio::test]
    async fn live_host_manager_receives_bootstrap_keymap_and_data_stream() {
        let sock = match RexEndpoint::discover_default() {
            RexEndpoint::Unix(p) if p.exists() => p,
            _ => {
                let fallback = Path::new("/run/user/1000/rex/server.sock");
                if fallback.exists() {
                    fallback.to_path_buf()
                } else {
                    eprintln!("skipping live HostManager test: local server.sock absent");
                    return;
                }
            }
        };

        let cfg = HostManagerConfig {
            local_endpoint: Some(RexEndpoint::Unix(sock)),
            saved_hosts: Vec::new(),
            preferred_local_session_id: None,
            client_label: Some("omarex-hostmgr-readonly-test".into()),
            initial_keymap_request: ClientKeymapRequest::default(),
            start_theme_watchers: false,
            start_notifier: false,
            material: MaterialStyle::Classic,
            wake_ui: None,
            initial_dial_retry: InitialDialRetryConfig::default(),
        };

        let (mgr, mut events) = HostManager::spawn(cfg);

        let mut saw_connected = false;
        let mut saw_bootstrap = false;
        let mut saw_keymap = false;
        let mut t3_session_id: Option<String> = None;
        let mut t3_window_count: Option<usize> = None;
        let mut opened_stream_block: Option<(String, String)> = None;
        let mut saw_opened = false;
        let mut saw_snapshot_magic = false;
        let mut saw_snapshot_complete = false;
        let mut saw_resize_apc = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(remaining, events.recv()).await else {
                break;
            };
            match ev {
                RuntimeEvent::HostConnected {
                    host_id,
                    api_revision,
                    ..
                } => {
                    assert_eq!(host_id, LOCAL_HOST_ID);
                    assert_eq!(api_revision, rex_proto::TARGET_API_REVISION);
                    saw_connected = true;
                }
                RuntimeEvent::BootstrapReady {
                    host_id, bootstrap, ..
                } => {
                    assert_eq!(host_id, LOCAL_HOST_ID);
                    assert!(bootstrap.server_status.pid > 0);
                    saw_bootstrap = true;

                    // Verify live "T3 Code" session & its SessionView if present on this machine.
                    if let Some(t3) = bootstrap
                        .attach_all
                        .sessions
                        .iter()
                        .find(|s| s.label == "T3 Code")
                    {
                        t3_session_id = Some(t3.session_id.clone());
                        if let Some(sel) = &bootstrap.selected_session
                            && sel.session.session_id == t3.session_id
                        {
                            t3_window_count = Some(sel.view.windows.len());
                        } else {
                            mgr.send(HostCommand::FetchView {
                                host_id: LOCAL_HOST_ID.into(),
                                session_id: t3.session_id.clone(),
                            })
                            .expect("enqueue FetchView for T3 Code");
                        }
                    }

                    // If a live terminal ticket was issued, open a read-only data stream for it.
                    if let Some(grant) = bootstrap.data_tickets.first() {
                        opened_stream_block =
                            Some((grant.session_id.clone(), grant.block_id.clone()));
                        mgr.send(HostCommand::OpenBlockStream {
                            host_id: LOCAL_HOST_ID.into(),
                            session_id: grant.session_id.clone(),
                            block_id: grant.block_id.clone(),
                            ticket: Some(grant.ticket.clone()),
                        })
                        .expect("enqueue OpenBlockStream");
                    }
                }
                RuntimeEvent::SessionViewUpdated {
                    host_id,
                    session_id,
                    view,
                    ..
                } => {
                    assert_eq!(host_id, LOCAL_HOST_ID);
                    if t3_session_id.as_deref() == Some(session_id.as_str()) {
                        t3_window_count = Some(view.windows.len());
                    }
                }
                RuntimeEvent::KeymapUpdated {
                    host_id, keymap, ..
                } => {
                    assert_eq!(host_id, LOCAL_HOST_ID);
                    assert!(!keymap.config.instance_id.is_empty());
                    saw_keymap = true;
                }
                RuntimeEvent::DataStream(ds) => match ds.kind {
                    DataStreamEventKind::Opened { welcome } => {
                        assert_ne!(welcome.channel_nonce, 0);
                        saw_opened = true;
                    }
                    DataStreamEventKind::SnapshotChunk { bytes, .. } => {
                        if !saw_snapshot_magic && bytes.len() >= 8 {
                            assert_eq!(&bytes[..8], b"GHOSTSNP");
                            saw_snapshot_magic = true;
                        }
                    }
                    DataStreamEventKind::SnapshotComplete { snapshot_bytes } => {
                        assert!(snapshot_bytes >= 10);
                        saw_snapshot_complete = true;
                    }
                    DataStreamEventKind::RexApc(RexControlMessage::Resize {
                        cols, rows, ..
                    }) => {
                        assert!(cols > 0 && rows > 0);
                        saw_resize_apc = true;
                    }
                    DataStreamEventKind::Error { message } => {
                        panic!("unexpected data stream error: {message}");
                    }
                    _ => {}
                },
                RuntimeEvent::HostError {
                    context, message, ..
                } => {
                    panic!("unexpected host error during {context}: {message}");
                }
                _ => {}
            }

            let t3_done = t3_session_id.is_none() || t3_window_count.is_some();
            let stream_done = opened_stream_block.is_none()
                || (saw_opened && saw_snapshot_magic && saw_snapshot_complete && saw_resize_apc);
            if saw_connected && saw_bootstrap && saw_keymap && t3_done && stream_done {
                break;
            }
        }

        assert!(saw_connected, "expected HostConnected");
        assert!(saw_bootstrap, "expected BootstrapReady");
        assert!(saw_keymap, "expected KeymapUpdated");
        if t3_session_id.is_some() {
            let count = t3_window_count.expect("expected T3 Code SessionView");
            assert!(count > 0, "expected active windows in live T3 Code session");
            eprintln!("live HostManager verified T3 Code SessionView with {count} windows");
        }
        if let Some((session_id, block_id)) = opened_stream_block {
            assert!(saw_opened, "expected DataStream Opened");
            assert!(saw_snapshot_magic, "expected GHOSTSNP magic");
            assert!(saw_snapshot_complete, "expected SnapshotComplete");
            assert!(saw_resize_apc, "expected authenticated rex1 resize APC");
            let _ = mgr.send(HostCommand::CloseBlockStream {
                host_id: LOCAL_HOST_ID.into(),
                session_id,
                block_id,
            });
        }

        mgr.shutdown();
    }

    #[test]
    fn rpc_error_classifier_suppresses_lifecycle_races_and_keeps_actionable_errors() {
        use rex_proto::{ProtoError, RpcError};

        let sess_404 = ProtoError::Rpc(RpcError {
            code: "session_not_found".into(),
            message: "session session:dead not found".into(),
            status: 404,
        });
        let block_404 = ProtoError::Rpc(RpcError {
            code: "not_found".into(),
            message: "block not found".into(),
            status: 404,
        });
        let bad_400 = ProtoError::Rpc(RpcError {
            code: "bad_request".into(),
            message: "not attached".into(),
            status: 400,
        });
        let conflict_409 = ProtoError::Rpc(RpcError {
            code: "conflict".into(),
            message: "client not attached".into(),
            status: 409,
        });
        let internal_500 = ProtoError::Rpc(RpcError {
            code: "internal".into(),
            message: "server panic".into(),
            status: 500,
        });
        let closed = ProtoError::Closed("socket reset".into());
        let timeout = ProtoError::Timeout("timed out".into());

        // Expected 404 teardown / shared-prompt races are suppressed (debug-logged only).
        for ctx in [
            "session.view",
            "session.attach",
            "com.superlogical.terminal.write",
            "com.superlogical.terminal.resize",
            "com.superlogical.terminal.set_theme",
            "block.event",
            "block.close",
            "session.close_window",
            "session.destroy",
            "session.focus_window",
            "session.focus_block",
            "client.reply",
        ] {
            assert!(
                !should_surface_rpc_error(ctx, &sess_404),
                "{ctx} 404 session_not_found should not toast"
            );
            assert!(
                !should_surface_rpc_error(ctx, &block_404),
                "{ctx} 404 not_found should not toast"
            );
            assert!(
                should_surface_rpc_error(ctx, &internal_500),
                "{ctx} 500 internal must still surface"
            );
        }

        // Ownership races (400/404/409) are suppressed, while 500 still surfaces.
        for ctx in ["session.own_block", "session.disown_block"] {
            assert!(!should_surface_rpc_error(ctx, &sess_404));
            assert!(!should_surface_rpc_error(ctx, &bad_400));
            assert!(!should_surface_rpc_error(ctx, &conflict_409));
            assert!(should_surface_rpc_error(ctx, &internal_500));
        }

        // Transient disconnects do not toast for background/RPC commands, but DO surface on connect.
        assert!(!should_surface_rpc_error("session.view", &closed));
        assert!(!should_surface_rpc_error("session.bootstrap", &timeout));
        assert!(should_surface_rpc_error("connect", &closed));
        assert!(should_surface_rpc_error("connect", &timeout));

        // Explicit user creation/action failures still surface.
        assert!(should_surface_rpc_error("session.create", &bad_400));
        assert!(should_surface_rpc_error("client.action(t3_new)", &bad_400));
    }

    #[tokio::test]
    async fn host_attach_state_tracks_sessions_and_wakes_in_flight_waiters() {
        let state = Arc::new(HostAttachState::default());
        assert!(!state.is_attached("s1"));

        // Register an in-flight attach manually and verify `wait_if_attaching` blocks until resolved.
        {
            let mut g = state.inner.lock().unwrap();
            let cur_epoch = g.epoch;
            g.slots.insert(
                "s1".into(),
                SessionAttachSlot::Attaching {
                    epoch: cur_epoch,
                    notify: Arc::new(Notify::new()),
                },
            );
        }

        let waiter_state = Arc::clone(&state);
        let waiter = tokio::spawn(async move {
            waiter_state.wait_if_attaching("s1").await;
            waiter_state.is_attached("s1")
        });

        tokio::task::yield_now().await;
        state.mark_attached("s1");

        let attached_after_wake = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter should wake immediately on mark_attached")
            .expect("waiter join");
        assert!(attached_after_wake);

        state.clear_session("s1");
        assert!(!state.is_attached("s1"));

        state.mark_attached("s1");
        state.mark_attached("s2");
        state.clear_all();
        assert!(!state.is_attached("s1"));
        assert!(!state.is_attached("s2"));
    }

    #[tokio::test]
    async fn host_attach_state_epoch_guards_stale_attach_and_drop_guard_across_reconnect() {
        let state = Arc::new(HostAttachState::default());

        // Epoch 1 begins attaching `s1` and arms an `AttachInFlightGuard`.
        let epoch1 = {
            let mut g = state.inner.lock().unwrap();
            let ep = g.epoch;
            g.slots.insert(
                "s1".into(),
                SessionAttachSlot::Attaching {
                    epoch: ep,
                    notify: Arc::new(Notify::new()),
                },
            );
            ep
        };
        let stale_guard = AttachInFlightGuard {
            state: &state,
            session_id: "s1".to_owned(),
            my_epoch: epoch1,
            armed: true,
        };

        // Non-resumed reconnect calls `clear_all()`, advancing epoch -> 2.
        state.clear_all();
        let epoch2 = state.current_epoch();
        assert_eq!(epoch2, epoch1 + 1);

        // Epoch 2 begins attaching `s1`.
        {
            let mut g = state.inner.lock().unwrap();
            g.slots.insert(
                "s1".into(),
                SessionAttachSlot::Attaching {
                    epoch: epoch2,
                    notify: Arc::new(Notify::new()),
                },
            );
        }

        // Stale epoch-1 completion MUST be rejected without corrupting epoch-2 `Attaching`.
        assert!(
            state
                .complete_attach_for_epoch("s1", epoch1, true)
                .is_none()
        );
        assert!(!state.is_attached("s1"));

        // Dropping stale epoch-1 guard MUST NOT delete epoch-2's `Attaching` slot.
        drop(stale_guard);
        {
            let g = state.inner.lock().unwrap();
            assert!(matches!(
                g.slots.get("s1"),
                Some(SessionAttachSlot::Attaching { epoch, .. }) if *epoch == epoch2
            ));
        }

        // Epoch-2 completion succeeds cleanly.
        let notify = state.complete_attach_for_epoch("s1", epoch2, true);
        assert!(notify.is_some());
        if let Some(n) = notify {
            n.notify_waiters();
        }
        assert!(state.is_attached("s1"));
    }

    #[test]
    fn host_manager_lifecycle_guards_zombie_host_stale_stream_and_attach_races() {
        let mut drv = HostManagerConformDriver::new();

        // 1. AddHost(e1) -> DialComplete(e1) queues HostEstablished -> RemoveHost ->
        //    stale RecvHostEstablished(e1) MUST be rejected!
        let e1 = drv.cmd_add_host();
        drv.dial_complete(e1);
        drv.cmd_remove_host();
        assert!(
            !drv.recv_host_established(e1),
            "stale HostEstablished after RemoveHost must be rejected"
        );

        // 2. AddHost(e2) -> DialComplete(e2) -> RecvHostEstablished(e2) succeeds!
        let e2 = drv.cmd_add_host();
        drv.dial_complete(e2);
        assert!(drv.recv_host_established(e2));

        // 3. OpenStream(g1) -> CloseStream -> OpenStream(g2) -> StreamFinish(g1) -> RecvStreamEnded(g1)
        //    MUST NOT clobber newer stream g2!
        let g1 = drv.cmd_open_stream().expect("open g1");
        drv.cmd_close_stream();
        let g2 = drv.cmd_open_stream().expect("open g2");
        assert_ne!(g1, g2);
        drv.stream_finish();
        assert!(
            !drv.recv_stream_ended(g1),
            "stale StreamEnded(g1) must not remove newer stream g2"
        );
        assert_eq!(drv.tracked_stream, Some((g2, e2)));

        // 4. AttachBegin(ae1) -> AttachReconnectClear(ae2) -> stale AttachCompleteOk(ae1) rejected!
        let ae1 = drv.attach_begin();
        drv.attach_reconnect_clear();
        assert!(
            !drv.attach_complete_ok(ae1),
            "pre-reconnect attach completion must not mark new epoch attached"
        );
        assert!(!drv.attach_state.is_attached("s1"));

        let jsonl = drv.to_jsonl();
        assert!(jsonl.contains("\"RecvHostEstablished\""));
        assert!(jsonl.contains("\"RecvStreamEnded\""));
        assert!(jsonl.contains("\"AttachCompleteOk\""));
    }

    #[test]
    fn apc_framer_nonce_updates_cleanly_on_resumed_nonce_rotation() {
        let mut framer = RexApcFramer::new(111);
        let mut emitted = Vec::new();
        // Partial prefix left in framer before nonce rotation must flush cleanly as VT bytes.
        for item in framer.feed(b"\x1b_") {
            if let FramedChunk::VtBytes(vt) = item {
                emitted.push(DataStreamEventKind::LiveVtChunk {
                    bytes: vt,
                    bytes_received: 2,
                });
            }
        }
        update_apc_framer_nonce(&mut framer, 222, 2, |ev| emitted.push(ev));
        assert_eq!(framer.expected_nonce(), 222);
        assert_eq!(emitted.len(), 1);

        // New nonce (222) is accepted; old nonce (111) is rejected!
        let msg_new = "\x1b_rex1;222;{\"type\":\"child_exited\",\"exit_code\":0}\x1b\\";
        let msg_old = "\x1b_rex1;111;{\"type\":\"child_exited\",\"exit_code\":9}\x1b\\";
        let mut controls = Vec::new();
        for item in framer.feed(msg_old.as_bytes()) {
            if let FramedChunk::Control(c) = item {
                controls.push(c);
            }
        }
        for item in framer.feed(msg_new.as_bytes()) {
            if let FramedChunk::Control(c) = item {
                controls.push(c);
            }
        }
        assert_eq!(
            controls,
            vec![RexControlMessage::ChildExited { exit_code: 0 }]
        );
    }

    #[test]
    fn list_dir_local_fs_handles_dirs_files_symlinks_and_missing_paths() {
        let base = std::env::temp_dir().join(format!("omarex-listdir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("sub_dir");
        let empty = base.join("empty_dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        let file = base.join("notes.txt");
        std::fs::write(&file, b"hello").unwrap();
        std::fs::write(base.join(".hidden"), b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sub, base.join("link_to_sub")).unwrap();

        let all = list_dir_local_fs(base.to_str().unwrap(), None, true, 50).unwrap();
        assert_eq!(all.status, rex_proto::types::ListDirStatus::Ok);
        assert!(all.entries.iter().any(|e| e.name == "sub_dir" && !e.file));
        assert!(all.entries.iter().any(|e| e.name == "notes.txt" && e.file));
        #[cfg(unix)]
        assert!(
            all.entries
                .iter()
                .any(|e| e.name == "link_to_sub" && !e.file && e.symlink)
        );

        let dirs_only = list_dir_local_fs(base.to_str().unwrap(), None, false, 50).unwrap();
        assert_eq!(dirs_only.status, rex_proto::types::ListDirStatus::Ok);
        assert!(dirs_only.entries.iter().all(|e| !e.file));
        assert!(!dirs_only.entries.iter().any(|e| e.name == "notes.txt"));

        let prefixed = list_dir_local_fs(base.to_str().unwrap(), Some("."), true, 50).unwrap();
        assert!(prefixed.entries.iter().any(|e| e.name == ".hidden"));

        let empty_resp = list_dir_local_fs(empty.to_str().unwrap(), None, true, 50).unwrap();
        assert_eq!(empty_resp.status, rex_proto::types::ListDirStatus::Ok);
        assert!(empty_resp.entries.is_empty());

        let missing = list_dir_local_fs(
            base.join("does-not-exist").to_str().unwrap(),
            None,
            true,
            50,
        )
        .unwrap();
        assert_eq!(missing.status, rex_proto::types::ListDirStatus::Missing);

        let not_dir = list_dir_local_fs(file.to_str().unwrap(), None, true, 50).unwrap();
        assert_eq!(not_dir.status, rex_proto::types::ListDirStatus::NotDir);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn isolated_rex_transfer_tab_preserves_pane_across_block_closed_race() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;

        if !Path::new("/usr/bin/rex").exists() {
            eprintln!("skipping isolated Rex transfer race test: /usr/bin/rex absent");
            return;
        }

        struct IsolatedRexGuard {
            dir: PathBuf,
            child: Child,
        }
        impl Drop for IsolatedRexGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let dir = PathBuf::from(format!("/tmp/omx-w2-hm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = dir.join("s.sock");
        let listen_ep = format!("unix://{}", sock_path.display());

        let child = Command::new("/usr/bin/rex")
            .args([
                "server",
                "run",
                "--listen",
                &listen_ep,
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--restore=false",
                "--exit-empty",
                "--no-fs",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated rex server");
        let _guard = IsolatedRexGuard {
            dir: dir.clone(),
            child,
        };

        let wait_start = Instant::now();
        while !sock_path.exists() {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "isolated rex socket did not appear at {}",
                sock_path.display()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let cfg = HostManagerConfig {
            local_endpoint: Some(RexEndpoint::Unix(sock_path.clone())),
            saved_hosts: Vec::new(),
            preferred_local_session_id: None,
            client_label: Some("omarex-w2-transfer-test".into()),
            initial_keymap_request: ClientKeymapRequest::default(),
            start_theme_watchers: false,
            start_notifier: false,
            material: MaterialStyle::Classic,
            wake_ui: None,
            initial_dial_retry: InitialDialRetryConfig::default(),
        };
        let (mgr, mut events) = HostManager::spawn(cfg);

        let settings = crate::config::UserSettings::default();
        let theme = omarchy_theme::Theme::default();
        let mut ctrl =
            crate::bridge::OmarexController::new(settings, dir.join("settings.json"), theme)
                .unwrap();
        ctrl.read_only = false;
        ctrl.clipboard_enabled = false;
        ctrl.attach_host_manager(mgr.clone());

        let mut ctx = ctrl.create_window_context(1280, 720, 1.0, None, None);

        // Wait for initial session + ready pane (BootstrapReady -> NewSession -> stream ready).
        let mut ready_session: Option<String> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, events.recv())
                .await
                .expect("timeout waiting for initial session")
                .expect("event channel open");
            let now = Instant::now();
            let mut contexts = [&mut ctx];
            ctrl.process_runtime_event_multi(ev, &mut contexts, Some(0), now);
            if let Some(sk) = ctx.active_session().cloned()
                && ctrl.pane_store.pane_keys().iter().any(|k| {
                    k.host_id == sk.host_id
                        && k.session_id == sk.session_id
                        && ctrl.pane_store.is_ready(k)
                })
            {
                ready_session = Some(sk.session_id);
                break;
            }
        }
        let src_sid = ready_session.expect("initial session with ready pane");

        // Create a second tab/window inside `src_sid` so transferring it leaves `src_sid` alive.
        {
            let now = Instant::now();
            ctrl.with_window_context(&mut ctx, |c| {
                c.dispatch_ui_action(
                    ui_chrome::UiAction::NewTab {
                        host_id: Some(LOCAL_HOST_ID.to_owned()),
                        session_id: Some(src_sid.clone()),
                    },
                    now,
                );
            });
        }

        let mut second_tab: Option<(String, String)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, events.recv())
                .await
                .expect("timeout waiting for second tab")
                .expect("event channel open");
            let now = Instant::now();
            if let RuntimeEvent::WindowCreated {
                session_id,
                window_id,
                block_ids,
                ..
            } = &ev
                && session_id == &src_sid
                && let Some(bid) = block_ids.first()
            {
                second_tab = Some((window_id.clone(), bid.clone()));
            }
            let mut contexts = [&mut ctx];
            ctrl.process_runtime_event_multi(ev, &mut contexts, Some(0), now);
            if let Some((_, ref bid)) = second_tab {
                let k = BlockKey::new(LOCAL_HOST_ID, &src_sid, bid);
                if ctrl.pane_store.is_ready(&k) {
                    break;
                }
            }
        }
        let (win2_id, bid2) = second_tab.expect("second tab created and ready");
        let old_key = BlockKey::new(LOCAL_HOST_ID, &src_sid, &bid2);
        assert!(ctrl.pane_store.contains(&old_key));

        // Tear off `win2_id` into a new window!
        {
            let now = Instant::now();
            ctrl.with_window_context(&mut ctx, |c| {
                c.dispatch_ui_action(
                    ui_chrome::UiAction::MoveTabToNewWindow {
                        window_id: win2_id.clone(),
                    },
                    now,
                );
            });
        }

        let mut timeline: Vec<&'static str> = Vec::new();
        let mut target_sid: Option<String> = None;
        let mut saw_reopened_stream = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, events.recv())
                .await
                .expect("timeout waiting for tab transfer")
                .expect("event channel open");
            let now = Instant::now();
            let check_closed = matches!(
                &ev,
                RuntimeEvent::ControlEvent {
                    event: box_ev,
                    ..
                } if matches!(
                    box_ev.as_ref(),
                    ServerEvent::SessionEvent {
                        session_id,
                        event: rex_proto::types::SessionEvent::BlockClosed { block_id },
                    } if session_id == &src_sid && block_id == &bid2
                )
            );
            let is_starting = matches!(&ev, RuntimeEvent::TabTransferStarting { .. });
            let is_transferred = matches!(&ev, RuntimeEvent::TabTransferredToNewWindow { .. });
            if is_starting {
                timeline.push("TabTransferStarting");
            }
            if check_closed {
                timeline.push("BlockClosed");
            }
            if let RuntimeEvent::TabTransferredToNewWindow {
                target_session_id, ..
            } = &ev
            {
                timeline.push("TabTransferredToNewWindow");
                target_sid = Some(target_session_id.clone());
            }
            if let RuntimeEvent::DataStream(ds) = &ev
                && target_sid.as_deref() == Some(ds.session_id.as_str())
                && ds.block_id == bid2
                && matches!(
                    ds.kind,
                    DataStreamEventKind::Opened { .. }
                        | DataStreamEventKind::SnapshotComplete { .. }
                )
            {
                saw_reopened_stream = true;
            }

            let mut contexts = [&mut ctx];
            ctrl.process_runtime_event_multi(ev, &mut contexts, Some(0), now);

            if check_closed {
                assert!(
                    ctrl.pane_store.contains(&old_key),
                    "PaneRuntime at {old_key:?} must survive source BlockClosed during live transfer!"
                );
            }
            if is_transferred {
                let dst_sid = target_sid.as_ref().unwrap();
                let new_key = BlockKey::new(LOCAL_HOST_ID, dst_sid, &bid2);
                assert!(
                    ctrl.pane_store.contains(&new_key),
                    "PaneRuntime must be rekeyed to {new_key:?}"
                );
            }
            if target_sid.is_some() && saw_reopened_stream {
                break;
            }
        }

        assert_eq!(
            timeline,
            vec![
                "TabTransferStarting",
                "BlockClosed",
                "TabTransferredToNewWindow"
            ],
            "expected live Rex ordering where BlockClosed precedes TabTransferredToNewWindow"
        );
        assert!(
            saw_reopened_stream,
            "expected reopened data stream on transferred session"
        );
        let _ = ctrl.take_pending_new_windows();
        mgr.shutdown();
    }

    #[test]
    fn initial_dial_retry_error_classifier_distinguishes_transient_and_permanent_errors() {
        use rex_proto::{DataRejectReason, ProtoError, RpcError};

        assert!(is_retryable_initial_dial_error(&ProtoError::Timeout(
            "timed out dialing https://macbook-pro-rex.tail78b167.ts.net/api/control after 10s"
                .into()
        )));
        assert!(is_retryable_initial_dial_error(&ProtoError::Transport(
            "TCP connect macbook-pro-rex:443: connection refused".into()
        )));
        assert!(is_retryable_initial_dial_error(&ProtoError::Io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")
        )));

        assert!(!is_retryable_initial_dial_error(&ProtoError::Endpoint(
            "invalid endpoint".into()
        )));
        assert!(!is_retryable_initial_dial_error(&ProtoError::Protocol(
            "mismatched subprotocol".into()
        )));
        assert!(!is_retryable_initial_dial_error(&ProtoError::Serde(
            "invalid json".into()
        )));
        assert!(!is_retryable_initial_dial_error(&ProtoError::Rpc(
            RpcError {
                code: "forbidden".into(),
                message: "denied".into(),
                status: 403,
            }
        )));
        assert!(!is_retryable_initial_dial_error(&ProtoError::Closed(
            "server closed control WS during handshake".into()
        )));
        assert!(!is_retryable_initial_dial_error(&ProtoError::DataRejected(
            DataRejectReason::Unknown(0xFF)
        )));
    }

    fn resolve_test_rex_binary() -> Option<PathBuf> {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join("rex");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        let fallback = PathBuf::from("/usr/bin/rex");
        fallback.is_file().then_some(fallback)
    }

    #[tokio::test]
    async fn initial_dial_retries_transient_failure_until_isolated_rex_server_comes_online() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};

        let Some(rex_bin) = resolve_test_rex_binary() else {
            eprintln!("skipping initial_dial_retries test: rex binary absent");
            return;
        };

        struct IsolatedRexGuard {
            dir: PathBuf,
            child: Option<Child>,
        }
        impl Drop for IsolatedRexGuard {
            fn drop(&mut self) {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let dir = PathBuf::from(format!("/tmp/omx-dial-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = dir.join("remote.sock");
        let listen_ep = format!("unix://{}", sock_path.display());

        let mut guard = IsolatedRexGuard {
            dir: dir.clone(),
            child: None,
        };

        let host_id = "remote-delayed";
        let cfg = HostManagerConfig {
            local_endpoint: None,
            saved_hosts: vec![SavedHost {
                id: host_id.to_owned(),
                label: "MacBook".to_owned(),
                endpoint: listen_ep.clone(),
                auto_connect: true,
            }],
            client_label: Some("omarex-dial-retry-test".into()),
            start_theme_watchers: false,
            start_notifier: false,
            initial_dial_retry: InitialDialRetryConfig {
                enabled: true,
                initial_backoff: Duration::from_millis(30),
                max_backoff: Duration::from_millis(120),
            },
            ..HostManagerConfig::default()
        };

        let (mgr, mut events) = HostManager::spawn(cfg);

        // 1. Before the server starts, initial dial must emit Reconnecting (not terminal HostError).
        let mut saw_retrying = false;
        let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < retry_deadline {
            let rem = retry_deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            match ev {
                RuntimeEvent::HostDisconnected {
                    host_id: ev_host,
                    will_reconnect,
                    reason,
                } if ev_host == host_id => {
                    assert!(
                        will_reconnect,
                        "transient initial dial failure must set will_reconnect=true"
                    );
                    assert!(!reason.is_empty());
                    saw_retrying = true;
                    break;
                }
                RuntimeEvent::HostError {
                    host_id: ev_host,
                    context,
                    message,
                } if ev_host == host_id => {
                    panic!("unexpected terminal HostError during retryable dial ({context}): {message}");
                }
                _ => {}
            }
        }
        assert!(
            saw_retrying,
            "expected HostDisconnected(will_reconnect=true) before server came online"
        );

        // 2. Bring the isolated Rex server online without sending any manual reconnect command.
        let child = Command::new(&rex_bin)
            .args([
                "server",
                "run",
                "--listen",
                &listen_ep,
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--restore=false",
                "--exit-empty",
                "--no-fs",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated rex server");
        guard.child = Some(child);

        // 3. HostManager must automatically connect and bootstrap once the socket appears.
        let mut saw_connected = false;
        let mut saw_bootstrap = false;
        let connect_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < connect_deadline {
            let rem = connect_deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            match ev {
                RuntimeEvent::HostConnected {
                    host_id: ev_host, ..
                } if ev_host == host_id => {
                    saw_connected = true;
                }
                RuntimeEvent::BootstrapReady {
                    host_id: ev_host, ..
                } if ev_host == host_id => {
                    saw_bootstrap = true;
                }
                RuntimeEvent::HostError {
                    host_id: ev_host,
                    context,
                    message,
                } if ev_host == host_id => {
                    panic!("unexpected HostError while auto-recovering ({context}): {message}");
                }
                _ => {}
            }
            if saw_connected && saw_bootstrap {
                break;
            }
        }
        assert!(
            saw_connected,
            "expected automatic HostConnected after server came online"
        );
        assert!(
            saw_bootstrap,
            "expected automatic BootstrapReady after server came online"
        );
        eprintln!(
            "verified isolated initial dial retry recovery against {}",
            rex_bin.display()
        );

        mgr.shutdown();
    }

    #[tokio::test]
    async fn initial_dial_retry_cancels_cleanly_on_remove_host() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};

        let Some(rex_bin) = resolve_test_rex_binary() else {
            eprintln!("skipping initial_dial_retry_cancels test: rex binary absent");
            return;
        };

        struct IsolatedRexGuard {
            dir: PathBuf,
            child: Option<Child>,
        }
        impl Drop for IsolatedRexGuard {
            fn drop(&mut self) {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let dir = PathBuf::from(format!("/tmp/omx-dial-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = dir.join("cancel.sock");
        let listen_ep = format!("unix://{}", sock_path.display());

        let mut guard = IsolatedRexGuard {
            dir: dir.clone(),
            child: None,
        };

        let host_id = "remote-cancel";
        let cfg = HostManagerConfig {
            local_endpoint: None,
            saved_hosts: vec![SavedHost {
                id: host_id.to_owned(),
                label: "Cancelled Host".to_owned(),
                endpoint: listen_ep.clone(),
                auto_connect: true,
            }],
            client_label: Some("omarex-dial-cancel-test".into()),
            start_theme_watchers: false,
            start_notifier: false,
            initial_dial_retry: InitialDialRetryConfig {
                enabled: true,
                initial_backoff: Duration::from_millis(30),
                max_backoff: Duration::from_millis(120),
            },
            ..HostManagerConfig::default()
        };

        let (mgr, mut events) = HostManager::spawn(cfg);

        // Wait until first retry notification arrives.
        let mut saw_retrying = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            if matches!(
                ev,
                RuntimeEvent::HostDisconnected {
                    host_id: ref h,
                    will_reconnect: true,
                    ..
                } if h == host_id
            ) {
                saw_retrying = true;
                break;
            }
        }
        assert!(saw_retrying);

        // Explicitly disconnect / remove host while dial retry loop is active.
        mgr.send(HostCommand::RemoveHost {
            host_id: host_id.to_owned(),
        })
        .expect("send RemoveHost");

        // Start the server afterwards — cancelled dial MUST NOT resurrect a zombie connection.
        let child = Command::new(&rex_bin)
            .args([
                "server",
                "run",
                "--listen",
                &listen_ep,
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--restore=false",
                "--exit-empty",
                "--no-fs",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated rex server");
        guard.child = Some(child);

        let quiet_until = tokio::time::Instant::now() + Duration::from_millis(350);
        while tokio::time::Instant::now() < quiet_until {
            let rem = quiet_until.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(rem, events.recv()).await {
                Ok(Some(RuntimeEvent::HostConnected {
                    host_id: ev_host, ..
                })) if ev_host == host_id => {
                    panic!("cancelled host dial unexpectedly connected after RemoveHost");
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        eprintln!(
            "verified RemoveHost cancelled retrying dial cleanly against {}",
            rex_bin.display()
        );

        mgr.shutdown();
    }

    #[tokio::test]
    async fn initial_dial_fails_fast_on_non_retryable_endpoint_error() {
        let cfg = HostManagerConfig {
            local_endpoint: None,
            saved_hosts: Vec::new(),
            client_label: Some("omarex-dial-perm-err-test".into()),
            start_theme_watchers: false,
            start_notifier: false,
            initial_dial_retry: InitialDialRetryConfig {
                enabled: true,
                initial_backoff: Duration::from_millis(30),
                max_backoff: Duration::from_millis(120),
            },
            ..HostManagerConfig::default()
        };

        let (mgr, mut events) = HostManager::spawn(cfg);
        mgr.send(HostCommand::AddHost {
            host_id: "bad-ssh".into(),
            label: "Bad SSH".into(),
            endpoint: RexEndpoint::Ssh {
                user: None,
                host: "-oProxyCommand=evil".into(),
                port: None,
            },
            preferred_session_id: None,
        })
        .expect("send AddHost");

        let mut saw_error = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            match ev {
                RuntimeEvent::HostError {
                    host_id,
                    context,
                    message,
                } if host_id == "bad-ssh" => {
                    assert_eq!(context, "connect");
                    assert!(message.contains("unsafe SSH host"));
                    saw_error = true;
                    break;
                }
                RuntimeEvent::HostDisconnected {
                    host_id,
                    will_reconnect: true,
                    ..
                } if host_id == "bad-ssh" => {
                    panic!("permanent endpoint error must not enter retry loop");
                }
                _ => {}
            }
        }
        assert!(
            saw_error,
            "expected immediate HostError on non-retryable endpoint error"
        );

        mgr.shutdown();
    }

    #[tokio::test]
    async fn start_local_server_cancels_retrying_dial_and_connects() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};

        let Some(rex_bin) = resolve_test_rex_binary() else {
            eprintln!("skipping start_local_server test: rex binary absent");
            return;
        };

        struct IsolatedRexGuard {
            dir: PathBuf,
            child: Option<Child>,
        }
        impl Drop for IsolatedRexGuard {
            fn drop(&mut self) {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let dir = PathBuf::from(format!("/tmp/omx-start-retrying-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sock_path = dir.join("local.sock");
        let listen_ep = format!("unix://{}", sock_path.display());

        let mut guard = IsolatedRexGuard {
            dir: dir.clone(),
            child: None,
        };

        // Long initial backoff keeps LOCAL_HOST_ID in HostSlot::Dialing while we invoke StartLocalServer.
        let cfg = HostManagerConfig {
            local_endpoint: Some(RexEndpoint::Unix(sock_path.clone())),
            saved_hosts: Vec::new(),
            client_label: Some("omarex-start-during-dial-test".into()),
            start_theme_watchers: false,
            start_notifier: false,
            initial_dial_retry: InitialDialRetryConfig {
                enabled: true,
                initial_backoff: Duration::from_secs(30),
                max_backoff: Duration::from_secs(30),
            },
            ..HostManagerConfig::default()
        };

        let (mgr, mut events) = HostManager::spawn(cfg);

        // 1. Wait until startup dial fails once and enters retry backoff in HostSlot::Dialing.
        let mut saw_retrying = false;
        let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < retry_deadline {
            let rem = retry_deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            if matches!(
                ev,
                RuntimeEvent::HostDisconnected {
                    host_id: ref h,
                    will_reconnect: true,
                    ..
                } if h == LOCAL_HOST_ID
            ) {
                saw_retrying = true;
                break;
            }
        }
        assert!(saw_retrying, "expected local startup dial to enter retry backoff");

        // 2. Bring up the isolated server socket, then trigger StartLocalServer while old dial sleeps.
        let child = Command::new(&rex_bin)
            .args([
                "server",
                "run",
                "--listen",
                &listen_ep,
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--restore=false",
                "--exit-empty",
                "--no-fs",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated rex server");
        guard.child = Some(child);

        let wait_sock = std::time::Instant::now();
        while !sock_path.exists() {
            assert!(
                wait_sock.elapsed() < Duration::from_secs(5),
                "isolated rex socket did not appear"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        mgr.send(HostCommand::StartLocalServer {
            host_id: LOCAL_HOST_ID.to_owned(),
        })
        .expect("send StartLocalServer");

        // 3. StartLocalServer must succeed (not reject with "already in progress") and connect promptly.
        let mut saw_started = false;
        let mut saw_connected = false;
        let done_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < done_deadline {
            let rem = done_deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(ev)) = tokio::time::timeout(rem, events.recv()).await else {
                break;
            };
            match ev {
                RuntimeEvent::ServerLifecycleFinished {
                    host_id,
                    action,
                    result,
                } if host_id == LOCAL_HOST_ID && action == "start" => {
                    assert!(
                        result.is_ok(),
                        "StartLocalServer while retrying dial must not fail: {result:?}"
                    );
                    saw_started = true;
                }
                RuntimeEvent::HostConnected { host_id, .. } if host_id == LOCAL_HOST_ID => {
                    saw_connected = true;
                }
                _ => {}
            }
            if saw_started && saw_connected {
                break;
            }
        }
        assert!(saw_started, "expected StartLocalServer to complete Ok");
        assert!(
            saw_connected,
            "expected immediate HostConnected after StartLocalServer cancelled sleeping dial"
        );
        eprintln!(
            "verified StartLocalServer cancelled retrying dial and connected via {}",
            rex_bin.display()
        );

        mgr.shutdown();
    }
}
