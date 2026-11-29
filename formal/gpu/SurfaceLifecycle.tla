--------------------------- MODULE SurfaceLifecycle ----------------------------
(*
 * Formal model of GPU-FSM-2: Windowed swapchain acquire / resize / stale-size
 * / suboptimal present lifecycle in `render_surface_state`.
 *
 * Rust source mapping:
 *   - crates/gpu-renderer/src/context.rs:
 *       SurfaceState::resize / acquire_frame / reconfigure (:166-218)
 *   - crates/gpu-renderer/src/lib.rs:
 *       render_surface_state                               (:837-899)
 *
 * Run with:
 *   npx -y everystate formal/gpu/SurfaceLifecycle.tla
 *   npx -y everystate -config formal/gpu/SurfaceLifecycleCurrent.cfg formal/gpu/SurfaceLifecycle.tla
 *   npx -y everystate -config formal/gpu/SurfaceLifecycleMutant.cfg formal/gpu/SurfaceLifecycle.tla
 *)

EXTENDS Naturals

CONSTANTS
    MaxFrames,                     \* Consecutive frames to model-check (e.g. 2)
    PreserveSuboptimalStats,       \* FALSE = current lib.rs:896 returns Ok(None) after present!
    GuardStaleSwapchainSize        \* TRUE = current/fixed guard lib.rs:872-885; FALSE = mutant

VARIABLES
    frameNum,                      \* 0..MaxFrames
    phase,                         \* "Idle" | "Acquiring" | "RetryAcquire" | "Acquired" | "Returned" | "Done"
    acquiredSuboptimal,            \* BOOLEAN
    texMatchesFrameSize,           \* BOOLEAN (Hyprland resize can lag swapchain image dimensions)
    presentedThisFrame,            \* BOOLEAN
    reconfiguredAfterPresent,      \* BOOLEAN
    outcome                        \* "None" | "Presented" | "PresentedAndReconfigured" | "Skipped" | "ResizedRetry"

vars == <<
    frameNum, phase, acquiredSuboptimal, texMatchesFrameSize,
    presentedThisFrame, reconfiguredAfterPresent, outcome
>>

TypeOK ==
    /\ frameNum \in 0..MaxFrames
    /\ phase \in {"Idle", "Acquiring", "RetryAcquire", "Acquired", "Returned", "Done"}
    /\ acquiredSuboptimal \in BOOLEAN
    /\ texMatchesFrameSize \in BOOLEAN
    /\ presentedThisFrame \in BOOLEAN
    /\ reconfiguredAfterPresent \in BOOLEAN
    /\ outcome \in {"None", "Presented", "PresentedAndReconfigured", "Skipped", "ResizedRetry"}

Init ==
    /\ frameNum = 0
    /\ phase = "Idle"
    /\ acquiredSuboptimal = FALSE
    /\ texMatchesFrameSize = TRUE
    /\ presentedThisFrame = FALSE
    /\ reconfiguredAfterPresent = FALSE
    /\ outcome = "None"

\* Enter render_surface_state + pre-acquire resize check (lib.rs:843-854)
BeginPresent ==
    /\ phase = "Idle"
    /\ frameNum < MaxFrames
    /\ frameNum' = frameNum + 1
    /\ phase' = "Acquiring"
    /\ acquiredSuboptimal' = FALSE
    /\ texMatchesFrameSize' = TRUE
    /\ presentedThisFrame' = FALSE
    /\ reconfiguredAfterPresent' = FALSE
    /\ outcome' = "None"

\* acquire_frame returns Ready { texture, suboptimal } (lib.rs:856-860, context.rs:194-201)
AcquireReady(subopt, sizeOk) ==
    /\ phase \in {"Acquiring", "RetryAcquire"}
    /\ acquiredSuboptimal' = subopt
    /\ texMatchesFrameSize' = sizeOk
    /\ phase' = "Acquired"
    /\ UNCHANGED <<frameNum, presentedThisFrame, reconfiguredAfterPresent, outcome>>

\* acquire_frame returns Reconfigured -> retry once (lib.rs:861)
AcquireReconfiguredFirst ==
    /\ phase = "Acquiring"
    /\ phase' = "RetryAcquire"
    /\ UNCHANGED <<frameNum, acquiredSuboptimal, texMatchesFrameSize,
                   presentedThisFrame, reconfiguredAfterPresent, outcome>>

\* acquire_frame returns Skipped, or Reconfigured twice in a row (lib.rs:866-868)
AcquireSkippedOrSecondReconfig ==
    /\ phase \in {"Acquiring", "RetryAcquire"}
    /\ phase' = "Returned"
    /\ outcome' = "Skipped"
    /\ UNCHANGED <<frameNum, acquiredSuboptimal, texMatchesFrameSize,
                   presentedThisFrame, reconfiguredAfterPresent>>

\* Stale swapchain size detected -> drop texture, resize, ask caller to retry (lib.rs:872-885)
DropStaleSizeAndRetry ==
    /\ phase = "Acquired"
    /\ ~texMatchesFrameSize
    /\ GuardStaleSwapchainSize
    /\ phase' = "Returned"
    /\ outcome' = "ResizedRetry"
    /\ UNCHANGED <<frameNum, acquiredSuboptimal, texMatchesFrameSize,
                   presentedThisFrame, reconfiguredAfterPresent>>

\* Render into view and queue.present(surface_tex) (lib.rs:891-898)
RenderAndPresent ==
    /\ phase = "Acquired"
    /\ (texMatchesFrameSize \/ ~GuardStaleSwapchainSize)
    /\ presentedThisFrame' = TRUE
    /\ reconfiguredAfterPresent' = acquiredSuboptimal
    /\ outcome' = IF acquiredSuboptimal
                  THEN IF PreserveSuboptimalStats
                       THEN "PresentedAndReconfigured"
                       ELSE "Skipped"   \* CURRENT CODE BUG (lib.rs:896): returns Ok(None)!
                  ELSE "Presented"
    /\ phase' = "Returned"
    /\ UNCHANGED <<frameNum, acquiredSuboptimal, texMatchesFrameSize>>

FinishFrame ==
    /\ phase = "Returned"
    /\ phase' = IF frameNum = MaxFrames THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<frameNum, acquiredSuboptimal, texMatchesFrameSize,
                   presentedThisFrame, reconfiguredAfterPresent, outcome>>

DoneStutter ==
    /\ phase = "Done"
    /\ UNCHANGED vars

Next ==
    \/ BeginPresent
    \/ \E s \in BOOLEAN, ok \in BOOLEAN : AcquireReady(s, ok)
    \/ AcquireReconfiguredFirst
    \/ AcquireSkippedOrSecondReconfig
    \/ DropStaleSizeAndRetry
    \/ RenderAndPresent
    \/ FinishFrame
    \/ DoneStutter

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(Next)

\* ---- Safety Promises ----

\* Promise 1: Whenever a frame was presented to the swapchain, the return outcome
\* preserves FrameStats and NEVER misreports Skipped/None.
PresentedImpliesStatsReported ==
    (phase = "Returned" /\ presentedThisFrame) =>
        outcome \in {"Presented", "PresentedAndReconfigured"}

\* Promise 2: A swapchain texture whose dimensions lag behind frame dimensions is never presented.
NeverPresentStaleSize ==
    presentedThisFrame => texMatchesFrameSize

\* Promise 3: Suboptimal presentations always trigger swapchain reconfiguration.
SuboptimalAlwaysReconfigured ==
    (phase = "Returned" /\ presentedThisFrame /\ acquiredSuboptimal) =>
        reconfiguredAfterPresent

\* ---- Liveness Promise ----

EventuallyDone ==
    <>(phase = "Done")

================================================================================
