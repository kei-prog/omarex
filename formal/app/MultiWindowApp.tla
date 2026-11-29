---- MODULE MultiWindowApp ----
(***************************************************************************
 * Formal model of multi-OS-window lifecycle, focus/primary tracking,
 * duplicate CloseRequested handling, graceful shutdown, Rex prompt ownership,
 * and remote viewer download routing across `crates/omarex/src/app.rs` and
 * `crates/omarex/src/bridge/{mod.rs,events.rs}`.
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - CreateWindow           -> app.rs:337  OmarexApp::create_os_window
 *   - WindowFocused          -> app.rs:760  WindowEvent::Focused(gained)
 *   - WindowCloseRequested   -> app.rs:719  WindowEvent::CloseRequested
 *   - PromptOpenOnWindow     -> bridge/events.rs:890 RuntimeEvent::PromptRequested
 *   - StartViewerDownload    -> bridge/viewer.rs pending_viewer_downloads.insert
 *   - RecvDownloadFinished   -> bridge/events.rs:1024 RuntimeEvent::DownloadFinished
 *   - CloseSecondaryWindow   -> app.rs:487  OmarexApp::close_secondary_window
 *                               + bridge/mod.rs:1181 on_secondary_window_closed
 *   - ShutdownGracefully     -> app.rs:508  OmarexApp::shutdown_gracefully
 *   - AboutToWaitSpawn       -> app.rs:915  about_to_wait -> spawn_pending_windows
 *
 * Run:
 *   npx -y everystate -config MultiWindowAppCurrent.cfg MultiWindowApp.tla
 *   npx -y everystate MultiWindowApp.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    Windows,                   \* Set of model values e.g. {w1, w2}
    CheckMemberOnClose,        \* FALSE = current code (app.rs:720 checks `windows.len() > 1`
                               \*         WITHOUT checking `windows.contains_key(&window_id)`!)
                               \* TRUE  = fixed code (ignore CloseRequested for already-closed wid)
    GuardEventsAfterShutdown,  \* FALSE = current code (app.rs:915 about_to_wait / user_event /
                               \*         window_event never check `self.shutting_down`!)
                               \* TRUE  = fixed code (AppLifecycle::ShuttingDown ignores all events)
    ClearPointersOnShutdown,   \* FALSE = current code (app.rs:553 clears windows without clearing
                               \*         primary_window_id / focused_window_id; L762 sets focused on dead wid)
                               \* TRUE  = fixed code (explicit AppLifecycle::Running{primary,focused} / ShuttingDown)
    CleanupPromptOnWinClose,   \* FALSE = current code (bridge/mod.rs:1181 leaves Rex prompt orphaned!)
                               \* TRUE  = fixed code (cancel & reply to prompt hosted by closed window)
    TrackCancelledViewerDl     \* FALSE = current code (bridge/events.rs:1033 falls through to
                               \*         `open::that_detached` if owning window closed before DownloadFinished!)
                               \* TRUE  = fixed code (track cancelled viewer transfer_ids and drop silently)

NONE == "NONE"

VARIABLES
    openWindows,               \* SUBSET Windows
    primaryWin,                \* Windows \cup {NONE}
    focusedWin,                \* Windows \cup {NONE}
    shuttingDown,              \* BOOLEAN
    pendingSpawn,              \* BOOLEAN: a pending new-window request is queued
    queuedCloseEvents,         \* SUBSET Windows: queued winit CloseRequested (can duplicate!)
    promptOwnerWin,            \* Windows \cup {NONE}: window hosting active Rex prompt
    promptActive,              \* BOOLEAN: controller.prompts has an active prompt
    viewerDlOwnerWin,          \* Windows \cup {NONE}: window owning pending viewer download
    viewerDlInFlight,          \* BOOLEAN: HostManager has viewer download in flight
    cancelledViewerDl,         \* BOOLEAN: fixed-mode tombstone for closed window's viewer download

    \* Fault latches
    liveWindowKilledByStale,   \* BOOLEAN: stale CloseRequested for closed wid shut down app!
    spawnedAfterShutdown,      \* BOOLEAN: about_to_wait created window after shutdown_gracefully!
    orphanedPrompt,            \* BOOLEAN: active Rex prompt hosted by a closed window!
    spuriousExternalOpen       \* BOOLEAN: closed window's viewer download opened in external app!

vars == <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
          queuedCloseEvents, promptOwnerWin, promptActive, viewerDlOwnerWin,
          viewerDlInFlight, cancelledViewerDl, liveWindowKilledByStale,
          spawnedAfterShutdown, orphanedPrompt, spuriousExternalOpen>>

WinOrNone == Windows \cup {NONE}

TypeOK ==
    /\ openWindows \subseteq Windows
    /\ primaryWin \in WinOrNone
    /\ focusedWin \in WinOrNone
    /\ shuttingDown \in BOOLEAN
    /\ pendingSpawn \in BOOLEAN
    /\ queuedCloseEvents \subseteq Windows
    /\ promptOwnerWin \in WinOrNone
    /\ promptActive \in BOOLEAN
    /\ viewerDlOwnerWin \in WinOrNone
    /\ viewerDlInFlight \in BOOLEAN
    /\ cancelledViewerDl \in BOOLEAN
    /\ liveWindowKilledByStale \in BOOLEAN
    /\ spawnedAfterShutdown \in BOOLEAN
    /\ orphanedPrompt \in BOOLEAN
    /\ spuriousExternalOpen \in BOOLEAN

Init ==
    /\ openWindows = Windows           \* Start with 2 open windows (e.g. w1, w2)
    /\ primaryWin = CHOOSE w \in Windows : TRUE
    /\ focusedWin = primaryWin
    /\ shuttingDown = FALSE
    /\ pendingSpawn = FALSE
    /\ queuedCloseEvents = {}
    /\ promptOwnerWin = NONE
    /\ promptActive = FALSE
    /\ viewerDlOwnerWin = NONE
    /\ viewerDlInFlight = FALSE
    /\ cancelledViewerDl = FALSE
    /\ liveWindowKilledByStale = FALSE
    /\ spawnedAfterShutdown = FALSE
    /\ orphanedPrompt = FALSE
    /\ spuriousExternalOpen = FALSE

\* Wayland/winit queues a CloseRequested event for window `w` (may be queued twice or
\* arrive after an internal close_requested already removed `w`!).
QueueCloseEvent(w) ==
    /\ w \in Windows
    /\ queuedCloseEvents' = queuedCloseEvents \cup {w}
    /\ UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                   promptOwnerWin, promptActive, viewerDlOwnerWin, viewerDlInFlight,
                   cancelledViewerDl, liveWindowKilledByStale, spawnedAfterShutdown,
                   orphanedPrompt, spuriousExternalOpen>>

\* App receives WindowEvent::Focused(TRUE) for `w` (app.rs:760-763).
WindowGainFocus(w) ==
    /\ w \in Windows
    /\ IF GuardEventsAfterShutdown /\ shuttingDown
       THEN UNCHANGED focusedWin
       ELSE IF ClearPointersOnShutdown
            THEN IF w \in openWindows THEN focusedWin' = w ELSE UNCHANGED focusedWin
            ELSE \* Current code app.rs:762 sets focused_window_id BEFORE checking windows.contains_key!
                 focusedWin' = w
    /\ UNCHANGED <<openWindows, primaryWin, shuttingDown, pendingSpawn, queuedCloseEvents,
                   promptOwnerWin, promptActive, viewerDlOwnerWin, viewerDlInFlight,
                   cancelledViewerDl, liveWindowKilledByStale, spawnedAfterShutdown,
                   orphanedPrompt, spuriousExternalOpen>>

\* Controller opens a Rex interactive prompt on focused/target window (bridge/events.rs:890).
OpenRexPrompt(w) ==
    /\ ~shuttingDown
    /\ ~promptActive
    /\ w \in openWindows
    /\ promptActive' = TRUE
    /\ promptOwnerWin' = w
    /\ UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                   queuedCloseEvents, viewerDlOwnerWin, viewerDlInFlight, cancelledViewerDl,
                   liveWindowKilledByStale, spawnedAfterShutdown, orphanedPrompt,
                   spuriousExternalOpen>>

\* Window `w` initiates a remote viewer download (bridge/viewer.rs).
StartViewerDownload(w) ==
    /\ ~shuttingDown
    /\ ~viewerDlInFlight
    /\ w \in openWindows
    /\ viewerDlInFlight' = TRUE
    /\ viewerDlOwnerWin' = w
    /\ cancelledViewerDl' = FALSE
    /\ UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                   queuedCloseEvents, promptOwnerWin, promptActive, liveWindowKilledByStale,
                   spawnedAfterShutdown, orphanedPrompt, spuriousExternalOpen>>

\* An action queues PendingNewWindow (e.g. Ctrl+Shift+N or TabTransferredToNewWindow).
QueueNewWindow ==
    /\ ~shuttingDown
    /\ ~pendingSpawn
    /\ pendingSpawn' = TRUE
    /\ UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, queuedCloseEvents,
                   promptOwnerWin, promptActive, viewerDlOwnerWin, viewerDlInFlight,
                   cancelledViewerDl, liveWindowKilledByStale, spawnedAfterShutdown,
                   orphanedPrompt, spuriousExternalOpen>>

\* Helper: close secondary window `w` when Cardinality(openWindows) > 1 (app.rs:487-506).
CloseSecondaryHelper(w) ==
    LET rem == openWindows \ {w}
        newPrimary == IF primaryWin = w THEN CHOOSE x \in rem : TRUE ELSE primaryWin
        newFocused == IF focusedWin = w THEN newPrimary ELSE focusedWin
    IN /\ openWindows' = rem
       /\ primaryWin' = newPrimary
       /\ focusedWin' = newFocused
       /\ IF promptActive /\ promptOwnerWin = w
          THEN IF CleanupPromptOnWinClose
               THEN /\ promptActive' = FALSE
                    /\ promptOwnerWin' = NONE
                    /\ UNCHANGED orphanedPrompt
               ELSE /\ orphanedPrompt' = TRUE
                    /\ UNCHANGED <<promptActive, promptOwnerWin>>
          ELSE UNCHANGED <<promptActive, promptOwnerWin, orphanedPrompt>>
       /\ IF viewerDlInFlight /\ viewerDlOwnerWin = w
          THEN /\ viewerDlOwnerWin' = NONE
               /\ cancelledViewerDl' = TrackCancelledViewerDl
          ELSE UNCHANGED <<viewerDlOwnerWin, cancelledViewerDl>>

\* Internal close_requested closes window `w` via process_window_close_requests (app.rs:252-276).
InternalCloseWindow(w) ==
    /\ ~shuttingDown
    /\ w \in openWindows
    /\ IF Cardinality(openWindows) > 1
       THEN /\ CloseSecondaryHelper(w)
            /\ UNCHANGED <<shuttingDown, pendingSpawn, queuedCloseEvents, viewerDlInFlight,
                           liveWindowKilledByStale, spawnedAfterShutdown, spuriousExternalOpen>>
       ELSE \* Last window -> shutdown_gracefully (app.rs:508-559)
            /\ shuttingDown' = TRUE
            /\ openWindows' = {}
            /\ IF ClearPointersOnShutdown
               THEN /\ primaryWin' = NONE
                    /\ focusedWin' = NONE
               ELSE UNCHANGED <<primaryWin, focusedWin>> \* app.rs:553 clears windows, leaves stale IDs!
            /\ promptActive' = FALSE
            /\ promptOwnerWin' = NONE
            /\ viewerDlOwnerWin' = NONE
            /\ cancelledViewerDl' = (viewerDlInFlight /\ TrackCancelledViewerDl)
            /\ UNCHANGED <<pendingSpawn, queuedCloseEvents, viewerDlInFlight,
                           liveWindowKilledByStale, spawnedAfterShutdown,
                           orphanedPrompt, spuriousExternalOpen>>

\* WindowEvent::CloseRequested delivered for `w` (app.rs:719-726).
DeliverCloseRequested(w) ==
    /\ w \in queuedCloseEvents
    /\ queuedCloseEvents' = queuedCloseEvents \ {w}
    /\ IF GuardEventsAfterShutdown /\ shuttingDown
       THEN UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                        promptOwnerWin, promptActive, viewerDlOwnerWin, viewerDlInFlight,
                        cancelledViewerDl, liveWindowKilledByStale, spawnedAfterShutdown,
                        orphanedPrompt, spuriousExternalOpen>>
       ELSE IF CheckMemberOnClose /\ w \notin openWindows
            THEN \* Fixed code ignores duplicate/stale CloseRequested for an already-closed window!
                 UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                             promptOwnerWin, promptActive, viewerDlOwnerWin, viewerDlInFlight,
                             cancelledViewerDl, liveWindowKilledByStale, spawnedAfterShutdown,
                             orphanedPrompt, spuriousExternalOpen>>
            ELSE IF Cardinality(openWindows) > 1
                 THEN IF w \in openWindows
                      THEN /\ CloseSecondaryHelper(w)
                           /\ UNCHANGED <<shuttingDown, pendingSpawn, viewerDlInFlight,
                                          liveWindowKilledByStale, spawnedAfterShutdown,
                                          spuriousExternalOpen>>
                      ELSE UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown,
                                       pendingSpawn, promptOwnerWin, promptActive,
                                       viewerDlOwnerWin, viewerDlInFlight, cancelledViewerDl,
                                       liveWindowKilledByStale, spawnedAfterShutdown,
                                       orphanedPrompt, spuriousExternalOpen>>
                 ELSE \* Cardinality(openWindows) <= 1!
                      \* BUG (app.rs:720): if w \notin openWindows while 1 OTHER window is live,
                      \* this shuts down the entire app and kills the surviving window!
                      /\ liveWindowKilledByStale' =
                           (liveWindowKilledByStale \/ (w \notin openWindows /\ openWindows # {}))
                      /\ shuttingDown' = TRUE
                      /\ openWindows' = {}
                      /\ IF ClearPointersOnShutdown
                         THEN /\ primaryWin' = NONE
                              /\ focusedWin' = NONE
                         ELSE UNCHANGED <<primaryWin, focusedWin>>
                      /\ promptActive' = FALSE
                      /\ promptOwnerWin' = NONE
                      /\ viewerDlOwnerWin' = NONE
                      /\ cancelledViewerDl' = (viewerDlInFlight /\ TrackCancelledViewerDl)
                      /\ UNCHANGED <<pendingSpawn, viewerDlInFlight, spawnedAfterShutdown,
                                     orphanedPrompt, spuriousExternalOpen>>

\* HostManager delivers DownloadFinished for the viewer download (bridge/events.rs:1024-1105).
RecvViewerDownloadFinished ==
    /\ viewerDlInFlight
    /\ viewerDlInFlight' = FALSE
    /\ IF viewerDlOwnerWin \in openWindows
       THEN \* Normal delivery to still-open viewer tab.
            /\ viewerDlOwnerWin' = NONE
            /\ cancelledViewerDl' = FALSE
            /\ UNCHANGED spuriousExternalOpen
       ELSE IF cancelledViewerDl
            THEN \* Fixed code recognizes cancelled viewer transfer_id and drops cleanly.
                 /\ viewerDlOwnerWin' = NONE
                 /\ cancelledViewerDl' = FALSE
                 /\ UNCHANGED spuriousExternalOpen
            ELSE \* Current code L1033-1061: claiming_idx is None -> falls through to open::that_detached!
                 /\ spuriousExternalOpen' = TRUE
                 /\ viewerDlOwnerWin' = NONE
                 /\ UNCHANGED cancelledViewerDl
    /\ UNCHANGED <<openWindows, primaryWin, focusedWin, shuttingDown, pendingSpawn,
                   queuedCloseEvents, promptOwnerWin, promptActive, liveWindowKilledByStale,
                   spawnedAfterShutdown, orphanedPrompt>>

\* winit calls about_to_wait -> spawn_pending_windows (app.rs:915-922).
AboutToWaitSpawn ==
    /\ pendingSpawn
    /\ IF GuardEventsAfterShutdown /\ shuttingDown
       THEN \* Fixed code exits about_to_wait immediately when shuttingDown.
            /\ pendingSpawn' = FALSE
            /\ UNCHANGED <<openWindows, primaryWin, focusedWin, spawnedAfterShutdown>>
       ELSE /\ pendingSpawn' = FALSE
            /\ IF shuttingDown
               THEN \* Current code runs about_to_wait even after shutdown_gracefully()!
                    /\ spawnedAfterShutdown' = TRUE
                    /\ UNCHANGED <<openWindows, primaryWin, focusedWin>>
               ELSE IF openWindows # Windows
                    THEN LET nw == CHOOSE w \in Windows \ openWindows : TRUE
                         IN /\ openWindows' = openWindows \cup {nw}
                            /\ primaryWin' = IF primaryWin = NONE THEN nw ELSE primaryWin
                            /\ focusedWin' = nw
                            /\ UNCHANGED spawnedAfterShutdown
                    ELSE UNCHANGED <<openWindows, primaryWin, focusedWin, spawnedAfterShutdown>>
    /\ UNCHANGED <<shuttingDown, queuedCloseEvents, promptOwnerWin, promptActive,
                   viewerDlOwnerWin, viewerDlInFlight, cancelledViewerDl,
                   liveWindowKilledByStale, orphanedPrompt, spuriousExternalOpen>>

Next ==
    \/ \E w \in Windows :
        \/ QueueCloseEvent(w)
        \/ WindowGainFocus(w)
        \/ OpenRexPrompt(w)
        \/ StartViewerDownload(w)
        \/ InternalCloseWindow(w)
        \/ DeliverCloseRequested(w)
    \/ QueueNewWindow
    \/ RecvViewerDownloadFinished
    \/ AboutToWaitSpawn

Spec == Init /\ [][Next]_vars

\* Safety promises:
ValidWindowPointers ==
    /\ (primaryWin # NONE => primaryWin \in openWindows)
    /\ (focusedWin # NONE => focusedWin \in openWindows)
    /\ (openWindows # {} => primaryWin \in openWindows)

StaleCloseNeverKillsLiveWindow == ~liveWindowKilledByStale
NoWindowSpawnAfterShutdown == ~spawnedAfterShutdown
NoOrphanedPromptOnWindowClose == ~orphanedPrompt
NoSpuriousExternalOpenOnClosedViewerDownload == ~spuriousExternalOpen

====
