---- MODULE WaylandDnd ----
(***************************************************************************
 * Formal model of native Wayland drag-and-drop receiver and off-thread drop
 * reader (`crates/omarex/src/wayland_dnd.rs`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - CompositorEnter       -> wayland_dnd.rs:497 wl_data_device::Event::Enter
 *   - OfferMime             -> wayland_dnd.rs:456 wl_data_offer::Event::Offer
 *   - CompositorLeave       -> wayland_dnd.rs:564 wl_data_device::Event::Leave
 *   - CompositorDrop        -> wayland_dnd.rs:571 wl_data_device::Event::Drop
 *   - ReaderFinishOk/Fail   -> wayland_dnd.rs:607-639 spawned `omarex-dnd-read` thread
 *   - HandleDropStart/End   -> wayland_dnd.rs:154-162 WaylandDndHandle::drop
 *   - DisplayDestroy        -> app.rs:174 winit destroys `wl_display` after handle drop
 *
 * Run:
 *   npx -y everystate -config WaylandDndCurrent.cfg WaylandDnd.tla
 *   npx -y everystate WaylandDnd.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxDrags,               \* Bound on drag sessions (e.g. 2)
    JoinReadersOnDrop,      \* FALSE = current code (detached `omarex-dnd-read` at L607!)
                            \* TRUE  = fixed code (track & join/cancel reader threads before drop)
    FinishOnlyOnSuccess,    \* FALSE = current code (unconditional offer.finish() at L630!)
                            \* TRUE  = fixed code (call finish() only when payload is Some)
    TagHoverGeneration,     \* FALSE = current code (untagged Leave at L637 clobbers new drag!)
                            \* TRUE  = fixed code (generation-tagged Leave/Drop + Enter cleanup)
    RequireAcceptedOnDrop   \* FALSE = current code (L578 falls back to unaccepted choose_best_mime)
                            \* TRUE  = fixed code (drop only receives an accepted MIME)

VARIABLES
    nextDragId,             \* 1..(MaxDrags + 1)
    displayAlive,           \* BOOLEAN: TRUE while winit's foreign wl_display is valid
    handleState,            \* "Attached" | "Dropping" | "Dropped"
    \* Active Wayland offer currently hovering over our window (0 = None)
    activeDragId,           \* 0..MaxDrags
    activeAccepted,         \* BOOLEAN: whether offer.accept(Some(mime)) was sent
    activeHasMime,          \* BOOLEAN: whether offer_mimes has a supported MIME
    \* UI hover overlay state observed by app.rs / bridge (0 = hidden, >0 = drag id hovered)
    uiHoverDrag,            \* 0..MaxDrags
    \* In-flight off-thread `omarex-dnd-read` workers: set of [id, accepted]
    readers,                \* SUBSET (1..MaxDrags \X BOOLEAN)
    \* Fault latches recording safety violations
    uafOccurred,            \* BOOLEAN: reader touched wl_data_offer/Connection after display destroyed
    invalidFinishOccurred,  \* BOOLEAN: offer.finish() called on failed drop or unaccepted offer
    staleLeaveClobbered,    \* BOOLEAN: old reader's Leave cleared a NEWER active drag's hover
    stuckHoverOnReenter     \* BOOLEAN: Enter replaced/rejected offer without clearing prior hover

vars == <<nextDragId, displayAlive, handleState, activeDragId, activeAccepted,
          activeHasMime, uiHoverDrag, readers, uafOccurred, invalidFinishOccurred,
          staleLeaveClobbered, stuckHoverOnReenter>>

DragIds == 1..MaxDrags

TypeOK ==
    /\ nextDragId \in 1..(MaxDrags + 1)
    /\ displayAlive \in BOOLEAN
    /\ handleState \in {"Attached", "Dropping", "Dropped"}
    /\ activeDragId \in 0..MaxDrags
    /\ activeAccepted \in BOOLEAN
    /\ activeHasMime \in BOOLEAN
    /\ uiHoverDrag \in 0..MaxDrags
    /\ readers \subseteq (DragIds \X BOOLEAN)
    /\ uafOccurred \in BOOLEAN
    /\ invalidFinishOccurred \in BOOLEAN
    /\ staleLeaveClobbered \in BOOLEAN
    /\ stuckHoverOnReenter \in BOOLEAN

Init ==
    /\ nextDragId = 1
    /\ displayAlive = TRUE
    /\ handleState = "Attached"
    /\ activeDragId = 0
    /\ activeAccepted = FALSE
    /\ activeHasMime = FALSE
    /\ uiHoverDrag = 0
    /\ readers = {}
    /\ uafOccurred = FALSE
    /\ invalidFinishOccurred = FALSE
    /\ staleLeaveClobbered = FALSE
    /\ stuckHoverOnReenter = FALSE

\* Drag enters our target wl_surface with a supported MIME already offered (wayland_dnd.rs:497-550).
CompositorEnterWithMime ==
    /\ handleState = "Attached"
    /\ nextDragId <= MaxDrags
    /\ activeDragId' = nextDragId
    /\ nextDragId' = nextDragId + 1
    /\ activeHasMime' = TRUE
    /\ activeAccepted' = TRUE
    /\ uiHoverDrag' = nextDragId
    /\ UNCHANGED <<displayAlive, handleState, readers, uafOccurred,
                   invalidFinishOccurred, staleLeaveClobbered, stuckHoverOnReenter>>

\* Drag enters our target wl_surface BEFORE Offer delivers a supported MIME (accepted_mime = None).
CompositorEnterWithoutMime ==
    /\ handleState = "Attached"
    /\ nextDragId <= MaxDrags
    /\ LET prevWasHovered == uiHoverDrag # 0
       IN /\ activeDragId' = nextDragId
          /\ nextDragId' = nextDragId + 1
          /\ activeHasMime' = FALSE
          /\ activeAccepted' = FALSE
          /\ IF TagHoverGeneration
             THEN /\ uiHoverDrag' = 0
                  /\ UNCHANGED stuckHoverOnReenter
             ELSE \* Current code L505-543: takes prev without emitting Leave when new best == None!
                  /\ UNCHANGED uiHoverDrag
                  /\ stuckHoverOnReenter' = (stuckHoverOnReenter \/ prevWasHovered)
    /\ UNCHANGED <<displayAlive, handleState, readers, uafOccurred,
                   invalidFinishOccurred, staleLeaveClobbered>>

\* Late wl_data_offer::Event::Offer arrives after Enter, negotiating MIME (wayland_dnd.rs:456-477).
OfferMimeLate ==
    /\ handleState = "Attached"
    /\ activeDragId # 0
    /\ ~activeHasMime
    /\ activeHasMime' = TRUE
    /\ activeAccepted' = TRUE
    /\ uiHoverDrag' = activeDragId
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, activeDragId, readers,
                   uafOccurred, invalidFinishOccurred, staleLeaveClobbered, stuckHoverOnReenter>>

\* Offer receives a supported MIME in offer_mimes WITHOUT active negotiation completing before Drop
\* (models wayland_dnd.rs:578 fallback `active.accepted_mime.or_else(|| choose_best_mime(&mimes))`).
OfferMimeUnaccepted ==
    /\ ~RequireAcceptedOnDrop
    /\ handleState = "Attached"
    /\ activeDragId # 0
    /\ ~activeHasMime
    /\ ~activeAccepted
    /\ activeHasMime' = TRUE
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, activeDragId, activeAccepted,
                   uiHoverDrag, readers, uafOccurred, invalidFinishOccurred,
                   staleLeaveClobbered, stuckHoverOnReenter>>

\* Drag leaves window without dropping (wayland_dnd.rs:564-570).
CompositorLeave ==
    /\ handleState = "Attached"
    /\ activeDragId # 0
    /\ activeDragId' = 0
    /\ activeHasMime' = FALSE
    /\ activeAccepted' = FALSE
    /\ uiHoverDrag' = 0
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, readers, uafOccurred,
                   invalidFinishOccurred, staleLeaveClobbered, stuckHoverOnReenter>>

\* User drops onto window (wayland_dnd.rs:571-640).
CompositorDrop ==
    /\ handleState = "Attached"
    /\ activeDragId # 0
    /\ LET canReceive == IF RequireAcceptedOnDrop THEN activeAccepted ELSE activeHasMime
       IN IF canReceive
          THEN /\ readers' = readers \cup {<<activeDragId, activeAccepted>>}
               /\ activeDragId' = 0
               /\ activeHasMime' = FALSE
               /\ activeAccepted' = FALSE
               /\ UNCHANGED uiHoverDrag \* UI keeps hover until drop payload arrives or cancels
          ELSE /\ activeDragId' = 0
               /\ activeHasMime' = FALSE
               /\ activeAccepted' = FALSE
               /\ uiHoverDrag' = 0
               /\ UNCHANGED readers
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, uafOccurred,
                   invalidFinishOccurred, staleLeaveClobbered, stuckHoverOnReenter>>

\* Off-thread `omarex-dnd-read` finishes reading payload successfully (wayland_dnd.rs:610-638).
ReaderFinishOk(r) ==
    /\ r \in readers
    /\ LET dragId == r[1]
           wasAccepted == r[2]
       IN /\ readers' = readers \ {r}
          \* Accessing `offer.finish()`, `offer.destroy()`, `conn.flush()` after display destroyed = UAF!
          /\ uafOccurred' = (uafOccurred \/ ~displayAlive)
          \* Calling `offer.finish()` on an unaccepted offer violates Wayland wl_data_offer v3 spec.
          /\ invalidFinishOccurred' = (invalidFinishOccurred \/ ~wasAccepted)
          /\ IF uiHoverDrag = dragId \/ (~TagHoverGeneration /\ handleState = "Attached")
             THEN uiHoverDrag' = IF TagHoverGeneration /\ uiHoverDrag # dragId
                                 THEN uiHoverDrag
                                 ELSE 0
             ELSE UNCHANGED uiHoverDrag
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, activeDragId, activeAccepted,
                   activeHasMime, staleLeaveClobbered, stuckHoverOnReenter>>

\* Off-thread `omarex-dnd-read` fails / exceeds 512 MiB / gets empty pipe (payload = None, L629-638).
ReaderFinishFail(r) ==
    /\ r \in readers
    /\ LET dragId == r[1]
       IN /\ readers' = readers \ {r}
          /\ uafOccurred' = (uafOccurred \/ ~displayAlive)
          \* Current code L629-630 calls offer.finish() even when payload == None!
          \* Under DndAction::Move this causes source file deletion (data loss) or invalid_finish!
          /\ invalidFinishOccurred' = (invalidFinishOccurred \/ ~FinishOnlyOnSuccess)
          /\ IF TagHoverGeneration
             THEN /\ IF uiHoverDrag = dragId THEN uiHoverDrag' = 0 ELSE UNCHANGED uiHoverDrag
                  /\ UNCHANGED staleLeaveClobbered
             ELSE \* Current code L637 unconditionally calls cb(WaylandDndEvent::Leave)!
                  /\ staleLeaveClobbered' = (staleLeaveClobbered \/ (uiHoverDrag # 0 /\ uiHoverDrag # dragId))
                  /\ uiHoverDrag' = 0
    /\ UNCHANGED <<nextDragId, displayAlive, handleState, activeDragId, activeAccepted,
                   activeHasMime, stuckHoverOnReenter>>

\* Window closing calls WaylandDndHandle::drop (wayland_dnd.rs:154-162).
HandleBeginDrop ==
    /\ handleState = "Attached"
    /\ handleState' = "Dropping"
    /\ activeDragId' = 0
    /\ activeHasMime' = FALSE
    /\ activeAccepted' = FALSE
    /\ uiHoverDrag' = 0
    /\ UNCHANGED <<nextDragId, displayAlive, readers, uafOccurred,
                   invalidFinishOccurred, staleLeaveClobbered, stuckHoverOnReenter>>

\* WaylandDndHandle::drop finishes joining thread(s).
\* - Current code (JoinReadersOnDrop = FALSE) joins only `omarex-wl-dnd`, NOT `omarex-dnd-read`!
\* - Fixed code (JoinReadersOnDrop = TRUE) waits/cancels all reader threads before returning.
HandleFinishDrop ==
    /\ handleState = "Dropping"
    /\ (JoinReadersOnDrop => readers = {})
    /\ handleState' = "Dropped"
    /\ UNCHANGED <<nextDragId, displayAlive, activeDragId, activeAccepted, activeHasMime,
                   uiHoverDrag, readers, uafOccurred, invalidFinishOccurred,
                   staleLeaveClobbered, stuckHoverOnReenter>>

\* After WaylandDndHandle::drop returns, winit destroys Window / wl_display (app.rs:174).
DisplayDestroy ==
    /\ handleState = "Dropped"
    /\ displayAlive = TRUE
    /\ displayAlive' = FALSE
    /\ UNCHANGED <<nextDragId, handleState, activeDragId, activeAccepted, activeHasMime,
                   uiHoverDrag, readers, uafOccurred, invalidFinishOccurred,
                   staleLeaveClobbered, stuckHoverOnReenter>>

Next ==
    \/ CompositorEnterWithMime
    \/ CompositorEnterWithoutMime
    \/ OfferMimeLate
    \/ OfferMimeUnaccepted
    \/ CompositorLeave
    \/ CompositorDrop
    \/ \E r \in readers : ReaderFinishOk(r) \/ ReaderFinishFail(r)
    \/ HandleBeginDrop
    \/ HandleFinishDrop
    \/ DisplayDestroy

Fairness ==
    /\ WF_vars(HandleFinishDrop)
    /\ \A id \in DragIds, acc \in BOOLEAN :
        WF_vars(ReaderFinishOk(<<id, acc>>) \/ ReaderFinishFail(<<id, acc>>))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety promises:
NoUseAfterFreeOnDisplayDrop == ~uafOccurred
FinishOnlyOnSuccessfulAcceptedDrop == ~invalidFinishOccurred
NoStaleLeaveClobberingNewHover == ~staleLeaveClobbered
NoStuckHoverOnReenter == ~stuckHoverOnReenter

\* Liveness promise: if handle starts dropping, it eventually finishes dropping cleanly.
DropEventuallyCompletes ==
    (handleState = "Dropping") ~> (handleState = "Dropped" /\ readers = {})

====
