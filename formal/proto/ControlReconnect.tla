--------------------------- MODULE ControlReconnect ---------------------------
(*
 * Formal model of Rex Control WebSocket (`rex.control.v1`) actor lifecycle:
 *   crates/rex-proto/src/control.rs (commit 7931a4a)
 *
 * Action -> Rust code mapping:
 *   CallerEnqueueRpc      -> ControlClient::dispatch_rpc (control.rs:305-332)
 *   CallerTimeoutRpc      -> tokio::time::timeout in dispatch_rpc (control.rs:328-330)
 *   ActorSendRpc          -> run_control_actor select! + send_rpc (control.rs:1124,1168,1257-1284)
 *   ServerHandleRpc       -> Rex server executes RPC & sends response frame
 *   ActorRecvResponse     -> handle_incoming_text Response arm (control.rs:1293-1309)
 *   ActorDisconnect       -> ws error / EOF / Close -> fail_all_pending (control.rs:1147-1190)
 *   ReconnectGraceExpire  -> lost_at.elapsed() >= config.reconnect_grace (control.rs:1210-1212)
 *   ReconnectDialStart    -> dial_websocket (control.rs:1214)
 *   ReconnectHandshakeOk  -> perform_control_handshake Ok(welcome) (control.rs:1217-1237)
 *   ReconnectHandshakeTransientErr -> perform_control_handshake Err(Timeout|Transport) (control.rs:1238-1244)
 *   ServerRestart         -> Rex server restarts (resets session view revisions & invalidates token)
 *   ServerEmitViewChanged -> session_view_changed event arriving at client
 *   CallerRequestShutdown -> ControlClient::shutdown (control.rs:283-285)
 *   ActorHandleShutdown   -> shutdown_rx.recv() (control.rs:1110-1121, 1200-1206)
 *
 * Run:
 *   npx -y everystate -config ControlReconnect_Current.cfg ControlReconnect.tla
 *   npx -y everystate -config ControlReconnect_Fixed.cfg   ControlReconnect.tla
 *   npx -y everystate -config ControlReconnect_Mutated.cfg ControlReconnect.tla
 *
 * Bounds: MaxEpoch = 2, ReqIds = {r1, r2}, MaxRev = 2.
 *)

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    ReqIds,               \* Small set of RPC request IDs, e.g. {r1, r2}
    MaxEpoch,             \* Maximum connection epoch, e.g. 2
    FixQueueDrain,        \* TRUE: reject/cancel queued RPCs on disconnect & drop closed oneshots
    FixTokenPreserve,     \* TRUE: keep reconnect_token on transient handshake timeout/transport err
    FixResetRevisions,    \* TRUE: clear session_revisions on unresumed reconnect
    FixShutdownDuringDial \* TRUE: race shutdown_rx against dial & handshake

VARIABLES
    actorState,           \* "Connected" | "ReconnectingBackoff" | "ReconnectingDialing" | "Closed"
    epoch,                \* 1..MaxEpoch (increments on every successful connect/reconnect)
    serverGeneration,     \* 1..2 (increments on server restart)
    hasToken,             \* BOOLEAN: actor holds a reconnect_token
    tokenServerGen,       \* 0..2: serverGeneration that issued current token (0 if none)
    graceExpired,         \* BOOLEAN: reconnect_grace elapsed during current disconnect
    shutdownRequested,    \* BOOLEAN: ControlClient::shutdown() was called
    queued,               \* Set of [id |-> r, enqEpoch |-> e] sitting in unbounded mpsc channel
    pending,              \* Set of r in actor's `pending` HashMap
    inFlightWire,         \* Set of [id |-> r, connEpoch |-> e] sent on WS awaiting server handling
    serverResponses,      \* Set of [id |-> r, connEpoch |-> e] responses ready on WS
    callerState,          \* [ReqIds -> "Unused" | "Waiting" | "TimedOut" | "Completed" | "Failed"]
    executedOnWrongEpoch, \* BOOLEAN: violation flag (stale/timed-out RPC sent on new unresumed epoch)
    staleTokenLost,       \* BOOLEAN: violation flag (valid token cleared on transient err within grace)
    serverViewRev,        \* 1..2: current server view revision (resets to 1 on server restart)
    recordedViewRev,      \* 0..2: client's SharedState.session_revisions value
    freshViewChecked,     \* BOOLEAN: whether the post-restart rev 1 notification was evaluated
    droppedFreshView,     \* BOOLEAN: violation flag (should_fetch_view returned FALSE for fresh server rev)
    reconnectedAfterShutdown \* BOOLEAN: violation flag (new connection completed after shutdown requested)

vars == <<
    actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
    shutdownRequested, queued, pending, inFlightWire, serverResponses, callerState,
    executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
    freshViewChecked, droppedFreshView, reconnectedAfterShutdown
>>

ReqEntries == [id : ReqIds, enqEpoch : 1..MaxEpoch]
WireEntries == [id : ReqIds, connEpoch : 1..MaxEpoch]

TypeOK ==
    /\ actorState \in {"Connected", "ReconnectingBackoff", "ReconnectingDialing", "Closed"}
    /\ epoch \in 1..MaxEpoch
    /\ serverGeneration \in 1..2
    /\ hasToken \in BOOLEAN
    /\ tokenServerGen \in 0..2
    /\ graceExpired \in BOOLEAN
    /\ shutdownRequested \in BOOLEAN
    /\ queued \subseteq ReqEntries
    /\ pending \subseteq ReqIds
    /\ inFlightWire \subseteq WireEntries
    /\ serverResponses \subseteq WireEntries
    /\ callerState \in [ReqIds -> {"Unused", "Waiting", "TimedOut", "Completed", "Failed"}]
    /\ executedOnWrongEpoch \in BOOLEAN
    /\ staleTokenLost \in BOOLEAN
    /\ serverViewRev \in 1..2
    /\ recordedViewRev \in 0..2
    /\ freshViewChecked \in BOOLEAN
    /\ droppedFreshView \in BOOLEAN
    /\ reconnectedAfterShutdown \in BOOLEAN

Init ==
    /\ actorState = "Connected"
    /\ epoch = 1
    /\ serverGeneration = 1
    /\ hasToken = TRUE
    /\ tokenServerGen = 1
    /\ graceExpired = FALSE
    /\ shutdownRequested = FALSE
    /\ queued = {}
    /\ pending = {}
    /\ inFlightWire = {}
    /\ serverResponses = {}
    /\ callerState = [r \in ReqIds |-> "Unused"]
    /\ executedOnWrongEpoch = FALSE
    /\ staleTokenLost = FALSE
    /\ serverViewRev = 2
    /\ recordedViewRev = 2   \* Client already observed rev 2 on initial bootstrap/view
    /\ freshViewChecked = FALSE
    /\ droppedFreshView = FALSE
    /\ reconnectedAfterShutdown = FALSE

\* Caller calls ControlClient::dispatch_rpc (control.rs:305-332).
\* In Fixed mode, if actor is not Connected, dispatch fails fast or actor immediately rejects.
CallerEnqueueRpc(r) ==
    /\ callerState[r] = "Unused"
    /\ actorState # "Closed"
    /\ IF FixQueueDrain /\ actorState # "Connected"
       THEN \* Fail-fast when reconnecting: do not queue stale RPCs across reconnect
            /\ callerState' = [callerState EXCEPT ![r] = "Failed"]
            /\ UNCHANGED <<queued>>
       ELSE /\ queued' = queued \cup {[id |-> r, enqEpoch |-> epoch]}
            /\ callerState' = [callerState EXCEPT ![r] = "Waiting"]
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, pending, inFlightWire, serverResponses,
                   executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
                   freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Caller hits tokio::time::timeout(rpc_timeout, rx) in dispatch_rpc (control.rs:328-330).
CallerTimeoutRpc(r) ==
    /\ callerState[r] = "Waiting"
    /\ callerState' = [callerState EXCEPT ![r] = "TimedOut"]
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, pending, inFlightWire, serverResponses,
                   executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
                   freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Actor pops queued RPC for request r and sends over WS (control.rs:1124, 1168, 1257-1284).
ActorSendRpc(r) ==
    /\ actorState = "Connected"
    /\ \E entry \in queued :
        /\ entry.id = r
        /\ queued' = queued \ {entry}
        /\ IF FixQueueDrain /\ (callerState[r] # "Waiting" \/ entry.enqEpoch # epoch)
           THEN \* Fixed: drop cancelled/timed-out/stale-epoch RPC before touching the wire!
                /\ UNCHANGED <<pending, inFlightWire, executedOnWrongEpoch>>
           ELSE /\ pending' = pending \cup {r}
                /\ inFlightWire' = inFlightWire \cup {[id |-> r, connEpoch |-> epoch]}
                /\ executedOnWrongEpoch' =
                       (executedOnWrongEpoch
                        \/ callerState[r] = "TimedOut"
                        \/ entry.enqEpoch # epoch)
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, serverResponses, callerState, staleTokenLost,
                   serverViewRev, recordedViewRev, freshViewChecked, droppedFreshView,
                   reconnectedAfterShutdown>>

\* Server handles an in-flight RPC for request r and sends a response frame (or drops it on disconnect).
ServerHandleRpc(r) ==
    /\ actorState = "Connected"
    /\ \E w \in inFlightWire :
        /\ w.id = r
        /\ w.connEpoch = epoch
        /\ inFlightWire' = inFlightWire \ {w}
        /\ serverResponses' = serverResponses \cup {w}
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, pending, callerState, executedOnWrongEpoch,
                   staleTokenLost, serverViewRev, recordedViewRev, freshViewChecked,
                   droppedFreshView, reconnectedAfterShutdown>>

\* Actor receives response frame for request r (control.rs:1293-1309).
ActorRecvResponse(r) ==
    /\ actorState = "Connected"
    /\ \E w \in serverResponses :
        /\ w.id = r
        /\ w.connEpoch = epoch
        /\ serverResponses' = serverResponses \ {w}
    /\ pending' = pending \ {r}
    /\ callerState' =
           IF callerState[r] = "Waiting"
           THEN [callerState EXCEPT ![r] = "Completed"]
           ELSE callerState
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, inFlightWire, executedOnWrongEpoch,
                   staleTokenLost, serverViewRev, recordedViewRev, freshViewChecked,
                   droppedFreshView, reconnectedAfterShutdown>>

\* Fixed mode garbage-collects closed oneshot senders from pending on periodic/tick sweep.
ActorPruneTimedOutPending(r) ==
    /\ FixQueueDrain
    /\ actorState = "Connected"
    /\ r \in pending
    /\ callerState[r] = "TimedOut"
    /\ pending' = pending \ {r}
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, inFlightWire, serverResponses, callerState,
                   executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
                   freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Transport drop / EOF / Close (control.rs:1147-1196).
ActorDisconnect ==
    /\ actorState = "Connected"
    /\ epoch < MaxEpoch
    /\ actorState' = "ReconnectingBackoff"
    /\ graceExpired' = FALSE
    /\ pending' = {}
    /\ inFlightWire' = {}
    /\ serverResponses' = {}
    /\ IF FixQueueDrain
       THEN \* Drain queued RPCs immediately on disconnect so they cannot fire on a future session
            /\ queued' = {}
            /\ callerState' = [r \in ReqIds |->
                   IF r \in pending \/ (\E q \in queued : q.id = r)
                   THEN (IF callerState[r] = "Waiting" THEN "Failed" ELSE callerState[r])
                   ELSE callerState[r]]
       ELSE /\ UNCHANGED queued
            /\ callerState' = [r \in ReqIds |->
                   IF r \in pending /\ callerState[r] = "Waiting"
                   THEN "Failed"
                   ELSE callerState[r]]
    /\ UNCHANGED <<epoch, serverGeneration, hasToken, tokenServerGen, shutdownRequested,
                   executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
                   freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Server restarts while client is disconnected (revisions reset to 1, old reconnect token invalid).
ServerRestart ==
    /\ actorState \in {"ReconnectingBackoff", "ReconnectingDialing"}
    /\ serverGeneration = 1
    /\ serverGeneration' = 2
    /\ serverViewRev' = 1
    /\ UNCHANGED <<actorState, epoch, hasToken, tokenServerGen, graceExpired, shutdownRequested,
                   queued, pending, inFlightWire, serverResponses, callerState,
                   executedOnWrongEpoch, staleTokenLost, recordedViewRev, freshViewChecked,
                   droppedFreshView, reconnectedAfterShutdown>>

\* Grace window expires during backoff (control.rs:1210-1212).
ReconnectGraceExpire ==
    /\ actorState = "ReconnectingBackoff"
    /\ ~graceExpired
    /\ graceExpired' = TRUE
    /\ hasToken' = FALSE
    /\ tokenServerGen' = 0
    /\ UNCHANGED <<actorState, epoch, serverGeneration, shutdownRequested, queued, pending,
                   inFlightWire, serverResponses, callerState, executedOnWrongEpoch,
                   staleTokenLost, serverViewRev, recordedViewRev, freshViewChecked,
                   droppedFreshView, reconnectedAfterShutdown>>

\* Backoff timer fires -> start dial_websocket + perform_control_handshake (control.rs:1214-1218).
ReconnectDialStart ==
    /\ actorState = "ReconnectingBackoff"
    /\ ~shutdownRequested   \* Backoff select! checks shutdown_rx with `biased`
    /\ actorState' = "ReconnectingDialing"
    /\ UNCHANGED <<epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, pending, inFlightWire, serverResponses,
                   callerState, executedOnWrongEpoch, staleTokenLost, serverViewRev,
                   recordedViewRev, freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Handshake fails with a transient timeout/transport error during ReconnectingDialing (control.rs:1238-1244).
ReconnectHandshakeTransientErr ==
    /\ actorState = "ReconnectingDialing"
    /\ ~(FixShutdownDuringDial /\ shutdownRequested)
    /\ actorState' = "ReconnectingBackoff"
    /\ IF FixTokenPreserve
       THEN /\ UNCHANGED <<hasToken, tokenServerGen, staleTokenLost>>
       ELSE \* Current code unconditionally clears reconnect_token = None even on transient Timeout/Transport!
            /\ staleTokenLost' = (staleTokenLost \/ (hasToken /\ ~graceExpired /\ tokenServerGen = serverGeneration))
            /\ hasToken' = FALSE
            /\ tokenServerGen' = 0
    /\ UNCHANGED <<epoch, serverGeneration, graceExpired, shutdownRequested, queued, pending,
                   inFlightWire, serverResponses, callerState, executedOnWrongEpoch,
                   serverViewRev, recordedViewRev, freshViewChecked, droppedFreshView,
                   reconnectedAfterShutdown>>

\* Handshake succeeds -> Connected at epoch + 1 (control.rs:1220-1236).
ReconnectHandshakeOk ==
    /\ actorState = "ReconnectingDialing"
    /\ epoch < MaxEpoch
    /\ ~(FixShutdownDuringDial /\ shutdownRequested)
    /\ LET resumed == hasToken /\ ~graceExpired /\ tokenServerGen = serverGeneration
       IN
       /\ actorState' = "Connected"
       /\ epoch' = epoch + 1
       /\ hasToken' = TRUE
       /\ tokenServerGen' = serverGeneration
       /\ graceExpired' = FALSE
       /\ recordedViewRev' = IF FixResetRevisions /\ ~resumed THEN 0 ELSE recordedViewRev
       /\ reconnectedAfterShutdown' = (reconnectedAfterShutdown \/ shutdownRequested)
    /\ UNCHANGED <<serverGeneration, shutdownRequested, queued, pending, inFlightWire,
                   serverResponses, callerState, executedOnWrongEpoch, staleTokenLost,
                   serverViewRev, freshViewChecked, droppedFreshView>>

\* Server emits first post-restart session_view_changed(revision = 1); client checks should_fetch_view (control.rs:274-280).
ServerEmitViewChanged ==
    /\ actorState = "Connected"
    /\ epoch > 1
    /\ serverGeneration = 2  \* After server restart, revision reset to 1
    /\ ~freshViewChecked
    /\ freshViewChecked' = TRUE
    /\ IF serverViewRev > recordedViewRev
       THEN /\ recordedViewRev' = serverViewRev
            /\ UNCHANGED droppedFreshView
       ELSE /\ droppedFreshView' = TRUE
            /\ UNCHANGED recordedViewRev
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, queued, pending, inFlightWire, serverResponses,
                   callerState, executedOnWrongEpoch, staleTokenLost, serverViewRev,
                   reconnectedAfterShutdown>>

\* Caller calls ControlClient::shutdown() (control.rs:283-285).
CallerRequestShutdown ==
    /\ ~shutdownRequested
    /\ actorState # "Closed"
    /\ shutdownRequested' = TRUE
    /\ UNCHANGED <<actorState, epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   queued, pending, inFlightWire, serverResponses, callerState,
                   executedOnWrongEpoch, staleTokenLost, serverViewRev, recordedViewRev,
                   freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

\* Actor handles shutdown_rx.recv() (control.rs:1110-1121, 1200-1206).
\* Note: In current code, shutdown_rx is NOT polled during ReconnectingDialing!
ActorHandleShutdown ==
    /\ shutdownRequested
    /\ actorState # "Closed"
    /\ (FixShutdownDuringDial \/ actorState # "ReconnectingDialing")
    /\ actorState' = "Closed"
    /\ queued' = {}
    /\ pending' = {}
    /\ inFlightWire' = {}
    /\ serverResponses' = {}
    /\ callerState' = [r \in ReqIds |->
           IF callerState[r] = "Waiting" THEN "Failed" ELSE callerState[r]]
    /\ UNCHANGED <<epoch, serverGeneration, hasToken, tokenServerGen, graceExpired,
                   shutdownRequested, executedOnWrongEpoch, staleTokenLost, serverViewRev,
                   recordedViewRev, freshViewChecked, droppedFreshView, reconnectedAfterShutdown>>

Next ==
    \/ \E r \in ReqIds : CallerEnqueueRpc(r)
    \/ \E r \in ReqIds : CallerTimeoutRpc(r)
    \/ \E r \in ReqIds : ActorSendRpc(r)
    \/ \E r \in ReqIds : ServerHandleRpc(r)
    \/ \E r \in ReqIds : ActorRecvResponse(r)
    \/ \E r \in ReqIds : ActorPruneTimedOutPending(r)
    \/ ActorDisconnect
    \/ ServerRestart
    \/ ReconnectGraceExpire
    \/ ReconnectDialStart
    \/ ReconnectHandshakeTransientErr
    \/ ReconnectHandshakeOk
    \/ ServerEmitViewChanged
    \/ CallerRequestShutdown
    \/ ActorHandleShutdown

\* ==================== SAFETY INVARIANTS ====================

\* Promise 1: Never transmit a timed-out/cancelled RPC or a pre-disconnect RPC on a new epoch.
NoStaleOrCancelledRpcSent == ~executedOnWrongEpoch

\* Promise 2: A transient handshake timeout/transport error within grace window never wipes a valid token.
TransientHandshakePreservesToken == ~staleTokenLost

\* Promise 3: After an unresumed reconnect (e.g., server restart), fresh view revisions are never dropped.
FreshSessionViewsNotDropped == ~droppedFreshView

\* Promise 4: Once shutdown() is requested, the actor never completes a fresh reconnect.
ShutdownCancelsReconnect == ~reconnectedAfterShutdown

\* ==================== LIVENESS PROPERTIES ====================

\* Under fairness on actor handling shutdown and pruning, shutdown always leads to Closed,
\* and timed-out pending entries are eventually cleaned up.
Fairness ==
    /\ WF_vars(ActorHandleShutdown)
    /\ \A r \in ReqIds : WF_vars(ActorPruneTimedOutPending(r))

Spec == Init /\ [][Next]_vars /\ Fairness

EventuallyClosedOnShutdown == shutdownRequested ~> (actorState = "Closed")
TimedOutPendingCleaned == \A r \in ReqIds : (callerState[r] = "TimedOut" /\ r \in pending) ~> (r \notin pending)

=============================================================================
