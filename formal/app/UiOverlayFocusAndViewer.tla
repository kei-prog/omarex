---- MODULE UiOverlayFocusAndViewer ----
(***************************************************************************
 * Formal model of `ui-chrome` overlay focus stack, Viewer async tab load
 * generation + cross-tab search invalidation, and FilePicker loading/request_id
 * interleavings (`crates/ui-chrome/src/{lib.rs,viewer.rs,modal.rs}`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - OpenModal / CloseModal          -> ui-chrome/src/lib.rs:293-331
 *   - OpenContextMenu / CloseContext  -> ui-chrome/src/lib.rs:348-358
 *   - ViewerOpenLoading               -> ui-chrome/src/viewer.rs:1519 open_loading_tab
 *   - ViewerLoadComplete              -> ui-chrome/src/viewer.rs:1535 set_tab_content
 *   - ViewerOpenSearch / SwitchTab    -> ui-chrome/src/viewer.rs:1578, 1940
 *   - FilePickerNavigate / KeyAccept  -> ui-chrome/src/modal.rs:660-728
 *   - FilePickerRecvDirList           -> ui-chrome/src/modal.rs:582 set_file_picker_entries
 *
 * Run:
 *   npx -y everystate -config UiOverlayFocusAndViewerCurrent.cfg UiOverlayFocusAndViewer.tla
 *   npx -y everystate UiOverlayFocusAndViewer.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxGen,                   \* Bound on load / request generations (e.g. 2)
    PriorityFocusRestore,     \* FALSE = current code (lib.rs:353 close_context_menu blindly calls restore_terminal()
                              \*         stealing focus from still-open modal!)
                              \* TRUE  = fixed code (overlay-priority focus stack restores Modal if open)
    TagViewerLoadGen,         \* FALSE = current code (viewer.rs:1496 reuses tab_id with no load_gen -> stale load clobbers!)
                              \* TRUE  = fixed code (Loading { load_gen } rejects stale completions)
    ClearSearchOnTabSwitch,   \* FALSE = current code (viewer.rs:1578 select_tab leaves Tab 1's matches active on Tab 2!)
                              \* TRUE  = fixed code (tab switch invalidates/recomputes ViewerSearchState)
    GateFilePickerOnLoading   \* FALSE = current code (modal.rs:660 never checks loading & has no request_id!)
                              \* TRUE  = fixed code (FilePickerPhase::Loading blocks accept & tags request_id)

VARIABLES
    \* UiTree overlay & focus state
    modalOpen,                \* BOOLEAN
    contextMenuOpen,          \* BOOLEAN
    focusOwner,               \* "Terminal" | "Modal" | "ContextMenu"

    \* Viewer state (2 tabs: 1, 2; async load gen on tab 1)
    viewerActiveTab,          \* 1 | 2
    tab1LoadGen,              \* 0..MaxGen: latest load generation issued for tab 1
    tab1DisplayedGen,         \* 0..MaxGen: generation currently displayed in tab 1
    inFlightTab1Loads,        \* SUBSET (1..MaxGen)
    searchOpen,               \* BOOLEAN
    searchBoundTab,           \* 0..2 (tab whose row_map matches were computed against; 0 = none)

    \* FilePicker state
    fpPhase,                  \* "Ready" | "Loading"
    fpReqId,                  \* 0..MaxGen: latest request_id issued
    fpDisplayedDir,           \* 0..MaxGen: directory currently displayed
    inFlightDirReqs,          \* SUBSET (1..MaxGen)

    \* Fault latches
    focusStolenFromModal,     \* BOOLEAN: focusOwner="Terminal" while modalOpen=TRUE
    staleViewerLoadClobbered, \* BOOLEAN: older async load overwrote newer tab 1 content
    crossTabSearchDesync,     \* BOOLEAN: searchOpen /\ searchBoundTab # viewerActiveTab
    fpAcceptedWhileLoading,   \* BOOLEAN: Enter accepted stale FilePicker row while Loading
    fpStaleDirClobbered       \* BOOLEAN: older list_dir response overwrote newer navigation

vars == <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
          tab1DisplayedGen, inFlightTab1Loads, searchOpen, searchBoundTab,
          fpPhase, fpReqId, fpDisplayedDir, inFlightDirReqs,
          focusStolenFromModal, staleViewerLoadClobbered, crossTabSearchDesync,
          fpAcceptedWhileLoading, fpStaleDirClobbered>>

Gens == 1..MaxGen

TypeOK ==
    /\ modalOpen \in BOOLEAN
    /\ contextMenuOpen \in BOOLEAN
    /\ focusOwner \in {"Terminal", "Modal", "ContextMenu"}
    /\ viewerActiveTab \in {1, 2}
    /\ tab1LoadGen \in 0..MaxGen
    /\ tab1DisplayedGen \in 0..MaxGen
    /\ inFlightTab1Loads \subseteq Gens
    /\ searchOpen \in BOOLEAN
    /\ searchBoundTab \in 0..2
    /\ fpPhase \in {"Ready", "Loading"}
    /\ fpReqId \in 0..MaxGen
    /\ fpDisplayedDir \in 0..MaxGen
    /\ inFlightDirReqs \subseteq Gens
    /\ focusStolenFromModal \in BOOLEAN
    /\ staleViewerLoadClobbered \in BOOLEAN
    /\ crossTabSearchDesync \in BOOLEAN
    /\ fpAcceptedWhileLoading \in BOOLEAN
    /\ fpStaleDirClobbered \in BOOLEAN

Init ==
    /\ modalOpen = FALSE
    /\ contextMenuOpen = FALSE
    /\ focusOwner = "Terminal"
    /\ viewerActiveTab = 1
    /\ tab1LoadGen = 0
    /\ tab1DisplayedGen = 0
    /\ inFlightTab1Loads = {}
    /\ searchOpen = FALSE
    /\ searchBoundTab = 0
    /\ fpPhase = "Ready"
    /\ fpReqId = 0
    /\ fpDisplayedDir = 0
    /\ inFlightDirReqs = {}
    /\ focusStolenFromModal = FALSE
    /\ staleViewerLoadClobbered = FALSE
    /\ crossTabSearchDesync = FALSE
    /\ fpAcceptedWhileLoading = FALSE
    /\ fpStaleDirClobbered = FALSE

\* --- UiTree overlay focus (ui-chrome/src/lib.rs:293-358) ---

OpenModal ==
    /\ ~modalOpen
    /\ modalOpen' = TRUE
    /\ focusOwner' = "Modal"
    /\ UNCHANGED <<contextMenuOpen, viewerActiveTab, tab1LoadGen, tab1DisplayedGen,
                   inFlightTab1Loads, searchOpen, searchBoundTab, fpPhase, fpReqId,
                   fpDisplayedDir, inFlightDirReqs, focusStolenFromModal,
                   staleViewerLoadClobbered, crossTabSearchDesync,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

CloseModal ==
    /\ modalOpen
    /\ modalOpen' = FALSE
    /\ focusOwner' = IF contextMenuOpen THEN "ContextMenu" ELSE "Terminal"
    /\ UNCHANGED <<contextMenuOpen, viewerActiveTab, tab1LoadGen, tab1DisplayedGen,
                   inFlightTab1Loads, searchOpen, searchBoundTab, fpPhase, fpReqId,
                   fpDisplayedDir, inFlightDirReqs, focusStolenFromModal,
                   staleViewerLoadClobbered, crossTabSearchDesync,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

OpenContextMenu ==
    /\ ~contextMenuOpen
    /\ contextMenuOpen' = TRUE
    /\ focusOwner' = "ContextMenu"
    /\ UNCHANGED <<modalOpen, viewerActiveTab, tab1LoadGen, tab1DisplayedGen,
                   inFlightTab1Loads, searchOpen, searchBoundTab, fpPhase, fpReqId,
                   fpDisplayedDir, inFlightDirReqs, focusStolenFromModal,
                   staleViewerLoadClobbered, crossTabSearchDesync,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

CloseContextMenu ==
    /\ contextMenuOpen
    /\ contextMenuOpen' = FALSE
    /\ IF PriorityFocusRestore
       THEN /\ focusOwner' = IF modalOpen THEN "Modal" ELSE "Terminal"
            /\ UNCHANGED focusStolenFromModal
       ELSE \* Current code lib.rs:353 blindly calls focus.restore_terminal() even if modal is open!
            /\ focusOwner' = "Terminal"
            /\ focusStolenFromModal' = (focusStolenFromModal \/ modalOpen)
    /\ UNCHANGED <<modalOpen, viewerActiveTab, tab1LoadGen, tab1DisplayedGen,
                   inFlightTab1Loads, searchOpen, searchBoundTab, fpPhase, fpReqId,
                   fpDisplayedDir, inFlightDirReqs, staleViewerLoadClobbered,
                   crossTabSearchDesync, fpAcceptedWhileLoading, fpStaleDirClobbered>>

\* --- Viewer async load + cross-tab search (ui-chrome/src/viewer.rs:1489-1609, 1940) ---

ViewerStartLoadTab1 ==
    /\ tab1LoadGen < MaxGen
    /\ LET g == tab1LoadGen + 1
       IN /\ tab1LoadGen' = g
          /\ inFlightTab1Loads' = inFlightTab1Loads \cup {g}
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab,
                   tab1DisplayedGen, searchOpen, searchBoundTab, fpPhase, fpReqId,
                   fpDisplayedDir, inFlightDirReqs, focusStolenFromModal,
                   staleViewerLoadClobbered, crossTabSearchDesync,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

ViewerCompleteLoadTab1(g) ==
    /\ g \in inFlightTab1Loads
    /\ inFlightTab1Loads' = inFlightTab1Loads \ {g}
    /\ IF TagViewerLoadGen /\ g < tab1LoadGen
       THEN UNCHANGED <<tab1DisplayedGen, staleViewerLoadClobbered>>
       ELSE /\ staleViewerLoadClobbered' = (staleViewerLoadClobbered \/ g < tab1DisplayedGen)
            /\ tab1DisplayedGen' = g
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
                   searchOpen, searchBoundTab, fpPhase, fpReqId, fpDisplayedDir,
                   inFlightDirReqs, focusStolenFromModal, crossTabSearchDesync,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

ViewerOpenSearch ==
    /\ ~searchOpen
    /\ searchOpen' = TRUE
    /\ searchBoundTab' = viewerActiveTab
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
                   tab1DisplayedGen, inFlightTab1Loads, fpPhase, fpReqId, fpDisplayedDir,
                   inFlightDirReqs, focusStolenFromModal, staleViewerLoadClobbered,
                   crossTabSearchDesync, fpAcceptedWhileLoading, fpStaleDirClobbered>>

ViewerSwitchTab ==
    /\ LET nextTab == IF viewerActiveTab = 1 THEN 2 ELSE 1
       IN /\ viewerActiveTab' = nextTab
          /\ IF ClearSearchOnTabSwitch
             THEN /\ searchOpen' = FALSE
                  /\ searchBoundTab' = 0
                  /\ UNCHANGED crossTabSearchDesync
             ELSE \* Current code viewer.rs:1578 leaves search open with old tab's byte matches!
                  /\ crossTabSearchDesync' = (crossTabSearchDesync \/ (searchOpen /\ searchBoundTab # nextTab))
                  /\ UNCHANGED <<searchOpen, searchBoundTab>>
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, tab1LoadGen, tab1DisplayedGen,
                   inFlightTab1Loads, fpPhase, fpReqId, fpDisplayedDir, inFlightDirReqs,
                   focusStolenFromModal, staleViewerLoadClobbered,
                   fpAcceptedWhileLoading, fpStaleDirClobbered>>

\* --- FilePicker async navigation vs keyboard accept (ui-chrome/src/modal.rs:660-728) ---

FilePickerStartNavigate ==
    /\ fpReqId < MaxGen
    /\ LET r == fpReqId + 1
       IN /\ fpReqId' = r
          /\ fpPhase' = "Loading"
          /\ inFlightDirReqs' = inFlightDirReqs \cup {r}
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
                   tab1DisplayedGen, inFlightTab1Loads, searchOpen, searchBoundTab,
                   fpDisplayedDir, focusStolenFromModal, staleViewerLoadClobbered,
                   crossTabSearchDesync, fpAcceptedWhileLoading, fpStaleDirClobbered>>

FilePickerPressEnter ==
    /\ IF GateFilePickerOnLoading
       THEN /\ fpPhase = "Ready"
            /\ UNCHANGED fpAcceptedWhileLoading
       ELSE \* Current code modal.rs:660 never checks `loading`!
            fpAcceptedWhileLoading' = (fpAcceptedWhileLoading \/ fpPhase = "Loading")
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
                   tab1DisplayedGen, inFlightTab1Loads, searchOpen, searchBoundTab,
                   fpPhase, fpReqId, fpDisplayedDir, inFlightDirReqs,
                   focusStolenFromModal, staleViewerLoadClobbered, crossTabSearchDesync,
                   fpStaleDirClobbered>>

FilePickerRecvDirList(r) ==
    /\ r \in inFlightDirReqs
    /\ inFlightDirReqs' = inFlightDirReqs \ {r}
    /\ IF GateFilePickerOnLoading /\ r # fpReqId
       THEN UNCHANGED <<fpPhase, fpDisplayedDir, fpStaleDirClobbered>>
       ELSE /\ fpStaleDirClobbered' = (fpStaleDirClobbered \/ r < fpDisplayedDir)
            /\ fpDisplayedDir' = r
            /\ fpPhase' = "Ready"
    /\ UNCHANGED <<modalOpen, contextMenuOpen, focusOwner, viewerActiveTab, tab1LoadGen,
                   tab1DisplayedGen, inFlightTab1Loads, searchOpen, searchBoundTab,
                   fpReqId, focusStolenFromModal, staleViewerLoadClobbered,
                   crossTabSearchDesync, fpAcceptedWhileLoading>>

Next ==
    \/ OpenModal
    \/ CloseModal
    \/ OpenContextMenu
    \/ CloseContextMenu
    \/ ViewerStartLoadTab1
    \/ \E g \in inFlightTab1Loads : ViewerCompleteLoadTab1(g)
    \/ ViewerOpenSearch
    \/ ViewerSwitchTab
    \/ FilePickerStartNavigate
    \/ FilePickerPressEnter
    \/ \E r \in inFlightDirReqs : FilePickerRecvDirList(r)

Spec == Init /\ [][Next]_vars

\* Safety promises:
ModalNeverLosesFocusToTerminal == ~focusStolenFromModal
NoStaleViewerLoadClobber == ~staleViewerLoadClobbered
NoCrossTabSearchDesync == ~crossTabSearchDesync
FilePickerNeverAcceptsWhileLoading == ~fpAcceptedWhileLoading
FilePickerNeverClobberedByStaleDir == ~fpStaleDirClobbered

====
