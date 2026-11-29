---- MODULE PaneLifecycleAndBridge ----
(***************************************************************************
 * Formal model of per-pane VT snapshot/live-stream lifecycle and bridge
 * close/transfer/restart races:
 *   - `crates/omarex/src/pane_store.rs` (`PaneRuntime`, `handle_data_stream_event`,
 *     `step_background_snapshots`, `remove_block`, `rekey_block`)
 *   - `crates/omarex/src/bridge/events.rs` (`handle_data_stream_event_multi`,
 *     `remove_closed_block`, `TabTransferStarting/BlockClosed/TabTransferred/Failed`,
 *     `BootstrapReady` `server_restarted`)
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - StreamEmitOpened         -> host_manager.rs:3157 DataStreamEventKind::Opened
 *   - StreamEmitSnapshotReady  -> pane_store.rs:732    SnapshotFeedStatus::Ready
 *   - StreamEmitLiveChunk      -> host_manager.rs:3306 DataStreamEventKind::LiveVtChunk
 *   - StreamEmitSnapshotFinish -> host_manager.rs:3189 SnapshotComplete + trailing_bytes
 *   - StreamEmitReopen         -> host_manager.rs:3242 ReopenedFreshSnapshot
 *   - StreamEmitClosed         -> host_manager.rs:3206/3170 Closed
 *   - UiProcessDataStream      -> bridge/events.rs:1866 handle_data_stream_event_multi
 *                                 -> pane_store.rs:679 handle_data_stream_event
 *   - UiStepBackgroundFinish   -> pane_store.rs:925 step_background_snapshots (Finished)
 *   - UiBlockClosed            -> bridge/events.rs:1688 SessionEvent::BlockClosed
 *   - UiStartTabTransfer       -> bridge/events.rs:460  TabTransferStarting
 *   - UiFinishTabTransfer      -> bridge/events.rs:492  TabTransferredToNewWindow
 *   - UiFailTabTransfer        -> bridge/events.rs:475  TabTransferFailed
 *
 * Run:
 *   npx -y everystate -config PaneLifecycleAndBridgeCurrent.cfg PaneLifecycleAndBridge.tla
 *   npx -y everystate PaneLifecycleAndBridge.tla
 ***************************************************************************)

EXTENDS Naturals, Sequences

CONSTANTS
    GuardClosedPaneEvents,   \* FALSE = current code (bridge/events.rs:1885 calls ensure_pane_mut
                             \*         on closed block -> resurrects zombie PaneRuntime!)
                             \* TRUE  = fixed code (drop DataStreamEvent if block closed & not transferring)
    ExplicitPaneStateEnum,   \* FALSE = current code (Closed before READY sets decoder=None with terminal=None!)
                             \* TRUE  = fixed code (PaneState enum: Loading -> ReadyBackground -> Live;
                             \*         Closed removes non-ready pane instead of leaving zombie (None,None))
    BufferLiveUntilBgFinish, \* FALSE = current code (L840 writes LiveVtChunk immediately BEFORE
                             \*         trailing_bytes in flush_post_finish_bytes L811/991!)
                             \* TRUE  = fixed code (buffer live chunks until background decoder finishes
                             \*         and flushes trailing_bytes first)
    RotateUidOnReopen        \* FALSE = current code (reset_for_fresh_snapshot L411 keeps same pane_uid
                             \*         -> stale Kitty GPU texture cache hit!)
                             \* TRUE  = fixed code (allocate new pane_uid / evict GPU cache on reopen)

VARIABLES
    \* Workspace & bridge state for one block
    wsBlockLive,             \* BOOLEAN: block currently exists in WorkspaceState
    transferState,           \* "None" | "InFlight" | "SourceClosedInFlight" | "Transferred"
    openedStreamTracked,     \* BOOLEAN: key in `OmarexController.opened_streams`

    \* PaneStore runtime state (`PaneRuntime`)
    paneExists,              \* BOOLEAN: key in `PaneStore.panes`
    hasDecoder,              \* BOOLEAN: pane.decoder.is_some()
    hasTerminal,             \* BOOLEAN: pane.terminal.is_some()
    bgHasTrailingBytes,      \* BOOLEAN: decoder holds post-FINISH trailing VT bytes not yet flushed
    deferredLiveCount,       \* 0..2: queued live chunks awaiting READY/FINISH
    vtOrderSeq,              \* Seq of {"Trailing", "Live"} written to Terminal (checks ordering!)
    paneUid,                 \* 0..3: current pane_uid (0 = no pane)
    gpuCachedUid,            \* 0..3: pane_uid whose Kitty image(gen=0) is cached in ImageTextureCache
    reopenEpoch,             \* 1..2: snapshot epoch (2 after ReopenedFreshSnapshot)
    gpuCachedEpoch,          \* 0..2: snapshot epoch of cached Kitty texture

    \* Bounded in-flight event queue from HostManager -> UI (`ev_rx`, length <= 3)
    inFlightEvents,          \* Seq of {"Ready", "Live", "Reopen", "Closed"}

    \* Fault latches
    zombieResurrected,       \* BOOLEAN: closed non-transferring block re-created in PaneStore!
    deadDecoderZombie,       \* BOOLEAN: paneExists /\ ~hasDecoder /\ ~hasTerminal
    outOfOrderVt,            \* BOOLEAN: "Live" written to Terminal BEFORE "Trailing"!
    staleKittyTextureHit     \* BOOLEAN: gpuCachedUid = paneUid /\ gpuCachedEpoch # reopenEpoch

vars == <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
          hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
          gpuCachedUid, reopenEpoch, gpuCachedEpoch, inFlightEvents,
          zombieResurrected, deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

EventKinds == {"Ready", "Live", "Reopen", "Closed"}

TypeOK ==
    /\ wsBlockLive \in BOOLEAN
    /\ transferState \in {"None", "InFlight", "SourceClosedInFlight", "Transferred"}
    /\ openedStreamTracked \in BOOLEAN
    /\ paneExists \in BOOLEAN
    /\ hasDecoder \in BOOLEAN
    /\ hasTerminal \in BOOLEAN
    /\ bgHasTrailingBytes \in BOOLEAN
    /\ deferredLiveCount \in 0..2
    /\ vtOrderSeq \in Seq({"Trailing", "Live"})
    /\ Len(vtOrderSeq) <= 4
    /\ paneUid \in 0..3
    /\ gpuCachedUid \in 0..3
    /\ reopenEpoch \in 1..2
    /\ gpuCachedEpoch \in 0..2
    /\ inFlightEvents \in Seq(EventKinds)
    /\ Len(inFlightEvents) <= 2
    /\ zombieResurrected \in BOOLEAN
    /\ deadDecoderZombie \in BOOLEAN
    /\ outOfOrderVt \in BOOLEAN
    /\ staleKittyTextureHit \in BOOLEAN

Init ==
    /\ wsBlockLive = TRUE
    /\ transferState = "None"
    /\ openedStreamTracked = TRUE
    /\ paneExists = TRUE
    /\ hasDecoder = TRUE
    /\ hasTerminal = FALSE
    /\ bgHasTrailingBytes = FALSE
    /\ deferredLiveCount = 0
    /\ vtOrderSeq = <<>>
    /\ paneUid = 1
    /\ gpuCachedUid = 0
    /\ reopenEpoch = 1
    /\ gpuCachedEpoch = 0
    /\ inFlightEvents = <<>>
    /\ zombieResurrected = FALSE
    /\ deadDecoderZombie = FALSE
    /\ outOfOrderVt = FALSE
    /\ staleKittyTextureHit = FALSE

\* --- HostManager asynchronously enqueues DataStreamEvents ---

HostEnqueueEvent(ev) ==
    /\ Len(inFlightEvents) < 2
    /\ (ev = "Ready" => ~hasTerminal)
    /\ (ev = "Reopen" => reopenEpoch = 1)
    /\ inFlightEvents' = Append(inFlightEvents, ev)
    /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
                   hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                   gpuCachedUid, reopenEpoch, gpuCachedEpoch, zombieResurrected,
                   deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

\* --- GPU render uploads Kitty image (gen=0) for current ready pane ---
GpuUploadKittyImage ==
    /\ paneExists /\ hasTerminal
    /\ gpuCachedUid = 0
    /\ gpuCachedUid' = paneUid
    /\ gpuCachedEpoch' = reopenEpoch
    /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
                   hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                   reopenEpoch, inFlightEvents, zombieResurrected, deadDecoderZombie,
                   outOfOrderVt, staleKittyTextureHit>>

\* --- UI processes head of in-flight DataStreamEvent queue (bridge/events.rs:1866) ---

UiProcessReady ==
    /\ Len(inFlightEvents) > 0
    /\ Head(inFlightEvents) = "Ready"
    /\ inFlightEvents' = Tail(inFlightEvents)
    /\ IF GuardClosedPaneEvents /\ (~openedStreamTracked \/ ~paneExists \/ (~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
       THEN UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
                        hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                        gpuCachedUid, reopenEpoch, gpuCachedEpoch, zombieResurrected,
                        deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>
       ELSE /\ IF ~paneExists
               THEN /\ zombieResurrected' = (zombieResurrected \/ (~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
                    /\ paneExists' = TRUE
                    /\ paneUid' = IF paneUid < 3 THEN paneUid + 1 ELSE paneUid
               ELSE /\ UNCHANGED <<zombieResurrected, paneExists, paneUid>>
            /\ hasTerminal' = TRUE
            /\ hasDecoder' = TRUE          \* Still decoding scrollback/images in background
            /\ bgHasTrailingBytes' = TRUE  \* Post-FINISH trailing bytes exist in decoder
            \* If GPU cache already holds a texture under this exact paneUid from an earlier epoch,
            \* `has_generation(compose_kitty_image_id(pane_uid, img_id), 0)` falsely hits stale texture!
            /\ staleKittyTextureHit' =
                 (staleKittyTextureHit \/ (gpuCachedUid = paneUid' /\ gpuCachedEpoch # 0 /\ gpuCachedEpoch # reopenEpoch))
            /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, deferredLiveCount,
                           vtOrderSeq, gpuCachedUid, reopenEpoch, gpuCachedEpoch,
                           deadDecoderZombie, outOfOrderVt>>

UiProcessLive ==
    /\ Len(inFlightEvents) > 0
    /\ Head(inFlightEvents) = "Live"
    /\ inFlightEvents' = Tail(inFlightEvents)
    /\ IF GuardClosedPaneEvents /\ (~openedStreamTracked \/ ~paneExists \/ (~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
       THEN UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
                        hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                        gpuCachedUid, reopenEpoch, gpuCachedEpoch, zombieResurrected,
                        deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>
       ELSE IF ~paneExists
            THEN \* Current code `pane_store.rs:831` calls `ensure_pane_mut` -> resurrects zombie!
                 /\ zombieResurrected' = (zombieResurrected \/ (~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
                 /\ paneExists' = TRUE
                 /\ hasDecoder' = TRUE
                 /\ hasTerminal' = FALSE
                 /\ deferredLiveCount' = IF deferredLiveCount < 2 THEN deferredLiveCount + 1 ELSE 2
                 /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, bgHasTrailingBytes,
                                vtOrderSeq, paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch,
                                deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>
            ELSE IF hasTerminal /\ (~BufferLiveUntilBgFinish \/ ~hasDecoder)
                 THEN \* Written immediately to terminal! If bgHasTrailingBytes is TRUE, Live races AHEAD of Trailing!
                      /\ outOfOrderVt' = (outOfOrderVt \/ bgHasTrailingBytes)
                      /\ vtOrderSeq' = IF Len(vtOrderSeq) < 4 THEN Append(vtOrderSeq, "Live") ELSE vtOrderSeq
                      /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists,
                                     hasDecoder, hasTerminal, bgHasTrailingBytes, deferredLiveCount,
                                     paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch,
                                     zombieResurrected, deadDecoderZombie, staleKittyTextureHit>>
                 ELSE \* Buffered in deferred_live_chunks
                      /\ deferredLiveCount' = IF deferredLiveCount < 2 THEN deferredLiveCount + 1 ELSE 2
                      /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists,
                                     hasDecoder, hasTerminal, bgHasTrailingBytes, vtOrderSeq,
                                     paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch,
                                     zombieResurrected, deadDecoderZombie, outOfOrderVt,
                                     staleKittyTextureHit>>

UiProcessReopen ==
    /\ Len(inFlightEvents) > 0
    /\ Head(inFlightEvents) = "Reopen"
    /\ inFlightEvents' = Tail(inFlightEvents)
    /\ IF GuardClosedPaneEvents /\ (~openedStreamTracked \/ (~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
       THEN UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasDecoder,
                        hasTerminal, bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                        gpuCachedUid, reopenEpoch, gpuCachedEpoch, zombieResurrected,
                        deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>
       ELSE /\ reopenEpoch' = 2
            /\ paneExists' = TRUE
            /\ hasDecoder' = TRUE
            /\ hasTerminal' = FALSE
            /\ bgHasTrailingBytes' = FALSE
            /\ deferredLiveCount' = 0
            /\ vtOrderSeq' = <<>>
            /\ zombieResurrected' = (zombieResurrected \/ (~paneExists /\ ~wsBlockLive /\ transferState \notin {"InFlight", "SourceClosedInFlight"}))
            /\ IF RotateUidOnReopen
               THEN paneUid' = IF paneUid < 3 THEN paneUid + 1 ELSE 3
               ELSE UNCHANGED paneUid  \* Current code reset_for_fresh_snapshot keeps old pane_uid!
            /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, gpuCachedUid,
                           gpuCachedEpoch, deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

UiProcessClosed ==
    /\ Len(inFlightEvents) > 0
    /\ Head(inFlightEvents) = "Closed"
    /\ inFlightEvents' = Tail(inFlightEvents)
    /\ openedStreamTracked' = FALSE
    /\ IF paneExists
       THEN IF ExplicitPaneStateEnum
            THEN IF hasTerminal
                 THEN /\ hasDecoder' = FALSE
                      /\ bgHasTrailingBytes' = FALSE
                      /\ UNCHANGED <<paneExists, hasTerminal, deferredLiveCount, deadDecoderZombie>>
                 ELSE \* Non-ready pane closed: remove cleanly instead of leaving (None, None) zombie!
                      /\ paneExists' = FALSE
                      /\ hasDecoder' = FALSE
                      /\ hasTerminal' = FALSE
                      /\ bgHasTrailingBytes' = FALSE
                      /\ deferredLiveCount' = 0
                      /\ UNCHANGED deadDecoderZombie
            ELSE \* Current code pane_store.rs:909: sets pane.decoder = None, leaving terminal=None!
                 /\ hasDecoder' = FALSE
                 /\ deadDecoderZombie' = (deadDecoderZombie \/ ~hasTerminal)
                 /\ UNCHANGED <<paneExists, hasTerminal, bgHasTrailingBytes, deferredLiveCount>>
       ELSE UNCHANGED <<paneExists, hasDecoder, hasTerminal, bgHasTrailingBytes, deferredLiveCount,
                        deadDecoderZombie>>
    /\ UNCHANGED <<wsBlockLive, transferState, vtOrderSeq, paneUid, gpuCachedUid, reopenEpoch,
                   gpuCachedEpoch, zombieResurrected, outOfOrderVt, staleKittyTextureHit>>

\* Background decoder finishes and flushes trailing_bytes + deferred_live_chunks (pane_store.rs:974-997).
UiStepBackgroundFinish ==
    /\ paneExists /\ hasDecoder /\ hasTerminal
    /\ hasDecoder' = FALSE
    /\ bgHasTrailingBytes' = FALSE
    /\ LET seq1 == IF bgHasTrailingBytes /\ Len(vtOrderSeq) < 4
                   THEN Append(vtOrderSeq, "Trailing")
                   ELSE vtOrderSeq
           seq2 == IF deferredLiveCount > 0 /\ Len(seq1) < 4
                   THEN Append(seq1, "Live")
                   ELSE seq1
       IN vtOrderSeq' = seq2
    /\ deferredLiveCount' = 0
    /\ UNCHANGED <<wsBlockLive, transferState, openedStreamTracked, paneExists, hasTerminal,
                   paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch, inFlightEvents,
                   zombieResurrected, deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

\* --- Bridge block close & tab transfer lifecycle (bridge/events.rs:460-588, 1571, 1688) ---

UiStartTabTransfer ==
    /\ wsBlockLive
    /\ transferState = "None"
    /\ transferState' = "InFlight"
    /\ UNCHANGED <<wsBlockLive, openedStreamTracked, paneExists, hasDecoder, hasTerminal,
                   bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid, gpuCachedUid,
                   reopenEpoch, gpuCachedEpoch, inFlightEvents, zombieResurrected,
                   deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

UiBlockClosed ==
    /\ wsBlockLive
    /\ wsBlockLive' = FALSE
    /\ IF transferState = "InFlight"
       THEN \* Protected by pending_transfer_blocks (bridge/events.rs:1690-1691)!
            /\ transferState' = "SourceClosedInFlight"
            /\ UNCHANGED <<openedStreamTracked, paneExists, hasDecoder, hasTerminal,
                           bgHasTrailingBytes, deferredLiveCount, vtOrderSeq, paneUid,
                           gpuCachedUid, reopenEpoch, gpuCachedEpoch>>
       ELSE \* Normal close: remove_closed_block (bridge/events.rs:1571-1587)
            /\ openedStreamTracked' = FALSE
            /\ paneExists' = FALSE
            /\ hasDecoder' = FALSE
            /\ hasTerminal' = FALSE
            /\ bgHasTrailingBytes' = FALSE
            /\ deferredLiveCount' = 0
            /\ vtOrderSeq' = <<>>
            /\ UNCHANGED <<transferState, paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch>>
    /\ UNCHANGED <<inFlightEvents, zombieResurrected, deadDecoderZombie, outOfOrderVt,
                   staleKittyTextureHit>>

UiFinishTabTransfer ==
    /\ transferState \in {"InFlight", "SourceClosedInFlight"}
    /\ transferState' = "Transferred"
    /\ wsBlockLive' = TRUE
    /\ openedStreamTracked' = TRUE
    /\ UNCHANGED <<paneExists, hasDecoder, hasTerminal, bgHasTrailingBytes, deferredLiveCount,
                   vtOrderSeq, paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch, inFlightEvents,
                   zombieResurrected, deadDecoderZombie, outOfOrderVt, staleKittyTextureHit>>

UiFailTabTransfer ==
    /\ transferState \in {"InFlight", "SourceClosedInFlight"}
    /\ IF transferState = "SourceClosedInFlight"
       THEN \* Source block was closed during failed transfer -> remove_closed_block (L484-488)
            /\ paneExists' = FALSE
            /\ hasDecoder' = FALSE
            /\ hasTerminal' = FALSE
            /\ bgHasTrailingBytes' = FALSE
            /\ deferredLiveCount' = 0
            /\ openedStreamTracked' = FALSE
       ELSE UNCHANGED <<paneExists, hasDecoder, hasTerminal, bgHasTrailingBytes, deferredLiveCount,
                        openedStreamTracked>>
    /\ transferState' = "None"
    /\ UNCHANGED <<wsBlockLive, vtOrderSeq, paneUid, gpuCachedUid, reopenEpoch, gpuCachedEpoch,
                   inFlightEvents, zombieResurrected, deadDecoderZombie, outOfOrderVt,
                   staleKittyTextureHit>>

Next ==
    \/ \E ev \in EventKinds : HostEnqueueEvent(ev)
    \/ GpuUploadKittyImage
    \/ UiProcessReady
    \/ UiProcessLive
    \/ UiProcessReopen
    \/ UiProcessClosed
    \/ UiStepBackgroundFinish
    \/ UiStartTabTransfer
    \/ UiBlockClosed
    \/ UiFinishTabTransfer
    \/ UiFailTabTransfer

Spec == Init /\ [][Next]_vars

\* Safety promises:
NoZombiePaneAfterClose == ~zombieResurrected
NoDeadDecoderState == ~deadDecoderZombie
InOrderVtDelivery == ~outOfOrderVt
NoStaleKittyTextureOnReopen == ~staleKittyTextureHit
TabTransferPreservesPane ==
    (transferState = "SourceClosedInFlight") => (paneExists \/ ~openedStreamTracked)

====
