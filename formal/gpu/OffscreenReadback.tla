--------------------------- MODULE OffscreenReadback ---------------------------
(*
 * Formal model of GPU-FSM-3: OffscreenTarget staging_buffer mapped/unmapped
 * lifecycle across encode_copy_to_staging and readback_offscreen.
 *
 * Rust source mapping:
 *   - crates/gpu-renderer/src/context.rs:
 *       OffscreenTarget::encode_copy_to_staging (:279)
 *       GpuContext::readback_offscreen          (:459-511)
 *   - crates/gpu-renderer/src/lib.rs:
 *       render_into_view_shared                 (:1119-1121)
 *
 * Run with:
 *   npx -y everystate formal/gpu/OffscreenReadback.tla
 *   npx -y everystate -config formal/gpu/OffscreenReadbackCurrent.cfg formal/gpu/OffscreenReadback.tla
 *   npx -y everystate -config formal/gpu/OffscreenReadbackMutant.cfg formal/gpu/OffscreenReadback.tla
 *)

EXTENDS Naturals

CONSTANTS
    MaxOps,                  \* Number of consecutive render+readback cycles (e.g. 2)
    UseRaiiUnmapOnRangeErr,  \* FALSE = current context.rs:496 leaks Mapped buffer; TRUE = RAII guard
    UseRaiiUnmapOnPollErr    \* FALSE = current context.rs:477-492 leaks PendingMap; TRUE = RAII guard

VARIABLES
    opCount,                 \* Completed/started cycles (0..MaxOps)
    bufferState,             \* "Unmapped" | "PendingMap" | "Mapped"
    opPhase,                 \* "Idle" | "CopiedToStaging" | "Mapping" | "PolledReady" | "RangeBorrowed" | "Done"
    callbackState,           \* "None" | "Pending" | "Ok" | "Err"
    validationError          \* TRUE if wgpu Copy or MapAsync ran on non-Unmapped staging buffer

vars == <<opCount, bufferState, opPhase, callbackState, validationError>>

TypeOK ==
    /\ opCount \in 0..MaxOps
    /\ bufferState \in {"Unmapped", "PendingMap", "Mapped"}
    /\ opPhase \in {"Idle", "CopiedToStaging", "Mapping", "PolledReady", "RangeBorrowed", "Done"}
    /\ callbackState \in {"None", "Pending", "Ok", "Err"}
    /\ validationError \in BOOLEAN

Init ==
    /\ opCount = 0
    /\ bufferState = "Unmapped"
    /\ opPhase = "Idle"
    /\ callbackState = "None"
    /\ validationError = FALSE

\* OffscreenTarget::encode_copy_to_staging + queue.submit (context.rs:279, lib.rs:1120)
EncodeCopyToStaging ==
    /\ opPhase = "Idle"
    /\ opCount < MaxOps
    /\ validationError' = (validationError \/ (bufferState /= "Unmapped"))
    /\ opCount' = opCount + 1
    /\ opPhase' = "CopiedToStaging"
    /\ UNCHANGED <<bufferState, callbackState>>

\* slice.map_async(MapMode::Read, cb) (context.rs:467)
StartMapAsync ==
    /\ opPhase = "CopiedToStaging"
    /\ validationError' = (validationError \/ (bufferState /= "Unmapped"))
    /\ bufferState' = "PendingMap"
    /\ callbackState' = "Pending"
    /\ opPhase' = "Mapping"
    /\ UNCHANGED <<opCount>>

\* device.poll(Wait) succeeds and callback reports Ok(()) (context.rs:472-486)
PollWaitOkCallbackOk ==
    /\ opPhase = "Mapping"
    /\ bufferState' = "Mapped"
    /\ callbackState' = "Ok"
    /\ opPhase' = "PolledReady"
    /\ UNCHANGED <<opCount, validationError>>

\* device.poll(Wait) succeeds and callback reports Err(BufferAsyncError) (context.rs:487)
PollWaitOkCallbackErr ==
    /\ opPhase = "Mapping"
    /\ bufferState' = "Unmapped"
    /\ callbackState' = "Err"
    /\ opPhase' = IF opCount = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<opCount, validationError>>

\* device.poll(Wait) returns Err OR callback did not complete before return (context.rs:477,479-492)
PollWaitErrOrIncomplete ==
    /\ opPhase = "Mapping"
    /\ bufferState' = IF UseRaiiUnmapOnPollErr THEN "Unmapped" ELSE bufferState
    /\ callbackState' = "None"
    /\ opPhase' = IF opCount = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<opCount, validationError>>

\* slice.get_mapped_range() succeeds (context.rs:495)
GetMappedRangeOk ==
    /\ opPhase = "PolledReady"
    /\ opPhase' = "RangeBorrowed"
    /\ UNCHANGED <<opCount, bufferState, callbackState, validationError>>

\* slice.get_mapped_range() returns Err(BufferMap) (context.rs:496-497)
GetMappedRangeErr ==
    /\ opPhase = "PolledReady"
    /\ bufferState' = IF UseRaiiUnmapOnRangeErr THEN "Unmapped" ELSE bufferState
    /\ callbackState' = "None"
    /\ opPhase' = IF opCount = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<opCount, validationError>>

\* Copy rows out, drop mapped view, call staging_buffer.unmap() (context.rs:503-510)
CopyRowsAndUnmap ==
    /\ opPhase = "RangeBorrowed"
    /\ bufferState' = "Unmapped"
    /\ callbackState' = "None"
    /\ opPhase' = IF opCount = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<opCount, validationError>>

DoneStutter ==
    /\ opPhase = "Done"
    /\ UNCHANGED vars

Next ==
    \/ EncodeCopyToStaging
    \/ StartMapAsync
    \/ PollWaitOkCallbackOk
    \/ PollWaitOkCallbackErr
    \/ PollWaitErrOrIncomplete
    \/ GetMappedRangeOk
    \/ GetMappedRangeErr
    \/ CopyRowsAndUnmap
    \/ DoneStutter

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(Next)

\* ---- Safety Promises ----

\* Promise 1: wgpu copy_texture_to_buffer and map_async NEVER run on a mapped/pending buffer.
NoWgpuValidationError ==
    ~validationError

\* Promise 2: Whenever readback_offscreen is at rest (Idle/Done), staging_buffer is guaranteed Unmapped.
NoLeakedMappingAtRest ==
    (opPhase \in {"Idle", "Done"}) => (bufferState = "Unmapped")

\* Promise 3: Mapped view is only borrowed while staging_buffer is actually Mapped.
RangeBorrowedRequiresMapped ==
    (opPhase = "RangeBorrowed") => (bufferState = "Mapped")

\* ---- Liveness Promise ----

EventuallyCompletes ==
    <>(opPhase = "Done")

================================================================================
