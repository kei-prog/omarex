---- MODULE MultiClientResizeOwnership ----
(***************************************************************************
 * Formal model of multi-device & multi-window terminal resize ownership
 * (`crates/omarex/src/workspace.rs:884-1059, 1198-1217` and
 * `crates/omarex/src/bridge/mod.rs:2970-2991, 3252-3291`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - ServerSendSizeChanged    -> workspace.rs:1198-1217 apply_block_event_to_state("size_changed")
 *   - ClientRenderMaybeResize  -> bridge/mod.rs:2970-2991 + 3252-3291 maybe_queue_pane_resize
 *                                 -> workspace.rs:969-1059 queue_resize / drain_ready_resizes
 *   - OtherDeviceTakeAndResize -> remote device B takes ownership and resizes PTY to SizeB
 *   - LocalWindowFocusSwitch   -> app.rs:760 WindowEvent::Focused switches between local windows W1/W2
 *
 * Run:
 *   npx -y everystate -config MultiClientResizeOwnershipCurrent.cfg MultiClientResizeOwnership.tla
 *   npx -y everystate MultiClientResizeOwnership.tla
 ***************************************************************************)

EXTENDS Naturals

CONSTANTS
    CheckOwnerOnSizeChanged,   \* FALSE = current code (workspace.rs:1206 clears last_sent_resize
                               \*         WITHOUT checking owned_by_other & BEFORE updating owner!)
                               \* TRUE  = fixed code (update owner first; preserve last_sent_resize when owned by other)
    OnlyFocusedWindowResizes   \* FALSE = current code (bridge/mod.rs:2970 runs maybe_queue_pane_resize
                               \*         even when !window_focused -> W1/W2 local resize ping-pong!)
                               \* TRUE  = fixed code (only focused local window queues resize when sharing client_id)

\* Sizes: 1 = W1's grid (200x50), 2 = W2's grid (98x50), 3 = Remote Device B's grid (82x50)
Sizes == {1, 2, 3}
Owners == {"Local", "RemoteB"}

VARIABLES
    serverOwner,               \* "Local" | "RemoteB"
    serverSize,                \* 1 | 2 | 3
    \* Local WorkspaceState::BlockRuntimeState
    localKnownOwner,           \* "Local" | "RemoteB"
    lastServerSize,            \* 1 | 2 | 3
    lastSentResize,            \* 0 | 1 | 2 (0 = None)
    \* Two local OS windows sharing `client_id = "Local"`, viewing the same pane
    focusedLocalWin,           \* 1 | 2
    \* Queued size_changed event from server -> local client
    pendingSizeChanged,        \* BOOLEAN
    \* Fault latches
    resizedWhileRemoteOwned,   \* BOOLEAN: local client sent TerminalResize while RemoteB owns block!
    unfocusedWinResized        \* BOOLEAN: unfocused local window fought focused local window's size!

vars == <<serverOwner, serverSize, localKnownOwner, lastServerSize, lastSentResize,
          focusedLocalWin, pendingSizeChanged, resizedWhileRemoteOwned, unfocusedWinResized>>

TypeOK ==
    /\ serverOwner \in Owners
    /\ serverSize \in Sizes
    /\ localKnownOwner \in Owners
    /\ lastServerSize \in Sizes
    /\ lastSentResize \in {0, 1, 2}
    /\ focusedLocalWin \in {1, 2}
    /\ pendingSizeChanged \in BOOLEAN
    /\ resizedWhileRemoteOwned \in BOOLEAN
    /\ unfocusedWinResized \in BOOLEAN

Init ==
    /\ serverOwner = "Local"
    /\ serverSize = 1
    /\ localKnownOwner = "Local"
    /\ lastServerSize = 1
    /\ lastSentResize = 1
    /\ focusedLocalWin = 1
    /\ pendingSizeChanged = FALSE
    /\ resizedWhileRemoteOwned = FALSE
    /\ unfocusedWinResized = FALSE

\* Remote Device B explicitly interacts, takes ownership, and resizes block to Size 3 (82x50).
RemoteDeviceTakesAndResizes ==
    /\ serverOwner = "Local"
    /\ serverOwner' = "RemoteB"
    /\ serverSize' = 3
    /\ pendingSizeChanged' = TRUE
    /\ UNCHANGED <<localKnownOwner, lastServerSize, lastSentResize, focusedLocalWin,
                   resizedWhileRemoteOwned, unfocusedWinResized>>

\* Local client receives BlockEvent("size_changed") (workspace.rs:1198-1217).
LocalRecvSizeChanged ==
    /\ pendingSizeChanged
    /\ pendingSizeChanged' = FALSE
    /\ lastServerSize' = serverSize
    /\ localKnownOwner' = serverOwner
    /\ IF CheckOwnerOnSizeChanged
       THEN \* Fixed code: update owner FIRST; only clear last_sent_resize if NOT owned by another client!
            IF serverOwner = "Local" /\ lastSentResize # 0 /\ lastSentResize # serverSize
            THEN lastSentResize' = 0
            ELSE UNCHANGED lastSentResize
       ELSE \* Current code L1206-1216: clears last_sent_resize = None unconditionally!
            IF lastSentResize # 0 /\ lastSentResize # serverSize
            THEN lastSentResize' = 0
            ELSE UNCHANGED lastSentResize
    /\ UNCHANGED <<serverOwner, serverSize, focusedLocalWin,
                   resizedWhileRemoteOwned, unfocusedWinResized>>

\* Local OS window `w` (1 or 2) renders a frame and runs maybe_queue_pane_resize (bridge/mod.rs:2970, 3252).
LocalWindowRenderResize(w) ==
    /\ w \in {1, 2}
    /\ LET desiredSize == w
           isFocused == (w = focusedLocalWin)
           ownedByOther == (localKnownOwner = "RemoteB")
           serverDiverges == (lastServerSize # desiredSize)
           canResize ==
               /\ (OnlyFocusedWindowResizes => isFocused)
               /\ (CheckOwnerOnSizeChanged => ~ownedByOther)
               /\ serverDiverges
               /\ (lastSentResize # desiredSize)
       IN /\ canResize
          /\ lastSentResize' = desiredSize
          /\ serverSize' = desiredSize
          /\ lastServerSize' = desiredSize
          /\ resizedWhileRemoteOwned' = (resizedWhileRemoteOwned \/ (localKnownOwner = "RemoteB"))
          /\ unfocusedWinResized' = (unfocusedWinResized \/ ~isFocused)
    /\ UNCHANGED <<serverOwner, localKnownOwner, focusedLocalWin, pendingSizeChanged>>

\* User switches focus between local windows 1 and 2.
SwitchLocalFocus ==
    /\ focusedLocalWin' = IF focusedLocalWin = 1 THEN 2 ELSE 1
    /\ UNCHANGED <<serverOwner, serverSize, localKnownOwner, lastServerSize, lastSentResize,
                   pendingSizeChanged, resizedWhileRemoteOwned, unfocusedWinResized>>

Next ==
    \/ RemoteDeviceTakesAndResizes
    \/ LocalRecvSizeChanged
    \/ \E w \in {1, 2} : LocalWindowRenderResize(w)
    \/ SwitchLocalFocus

Spec == Init /\ [][Next]_vars

\* Safety promises:
NeverResizeRemoteOwnedBlock == ~resizedWhileRemoteOwned
NeverFightUnfocusedLocalWindow == ~unfocusedWinResized

====
