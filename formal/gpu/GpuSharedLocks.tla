---------------------------- MODULE GpuSharedLocks -----------------------------
(*
 * Formal model of GPU-FSM-4: GpuShared multi-window concurrent lock acquisition
 * across `atlas: Mutex<GlyphAtlas>` and `images: Mutex<ImageTextureCache>`.
 *
 * Rust source mapping:
 *   - crates/gpu-renderer/src/lib.rs:
 *       GpuShared struct & lock-order doc comment (:396-406)
 *       GpuShared::atlas / GpuShared::images      (:541-547)
 *       GpuShared::upload_image                   (:550-554)
 *       render_into_view_shared                   (:920-921, 1123-1124)
 *
 * Run with:
 *   npx -y everystate formal/gpu/GpuSharedLocks.tla
 *   npx -y everystate -config formal/gpu/GpuSharedLocksCurrent.cfg formal/gpu/GpuSharedLocks.tla
 *   npx -y everystate -config formal/gpu/GpuSharedLocksMutant.cfg formal/gpu/GpuSharedLocks.tla
 *)

EXTENDS Naturals

CONSTANTS
    AllowOutOfOrderCaller, \* TRUE = current public raw MutexGuard API; FALSE = scoped lock order
    MaxOps                 \* Operations per thread (e.g. 2)

VARIABLES
    atlasOwner,            \* "None" | "Render" | "Caller"
    imagesOwner,           \* "None" | "Render" | "Caller"
    renderPc,              \* "Idle" | "NeedAtlas" | "NeedImages" | "Working" | "Done"
    callerPc,              \* "Idle" | "NeedAtlas" | "NeedImages" | "NeedAtlasAfterImages" | "Working" | "Done"
    renderOps,             \* 0..MaxOps
    callerOps              \* 0..MaxOps

vars == <<atlasOwner, imagesOwner, renderPc, callerPc, renderOps, callerOps>>

Owners == {"None", "Render", "Caller"}

TypeOK ==
    /\ atlasOwner \in Owners
    /\ imagesOwner \in Owners
    /\ renderPc \in {"Idle", "NeedAtlas", "NeedImages", "Working", "Done"}
    /\ callerPc \in {"Idle", "NeedAtlas", "NeedImages", "NeedAtlasAfterImages", "Working", "Done"}
    /\ renderOps \in 0..MaxOps
    /\ callerOps \in 0..MaxOps

Init ==
    /\ atlasOwner = "None"
    /\ imagesOwner = "None"
    /\ renderPc = "Idle"
    /\ callerPc = "Idle"
    /\ renderOps = 0
    /\ callerOps = 0

\* ---- Render thread (lib.rs:920-921, always acquires atlas then images) ----

RenderStart ==
    /\ renderPc = "Idle"
    /\ renderOps < MaxOps
    /\ renderPc' = "NeedAtlas"
    /\ UNCHANGED <<atlasOwner, imagesOwner, callerPc, renderOps, callerOps>>

RenderAcquireAtlas ==
    /\ renderPc = "NeedAtlas"
    /\ atlasOwner = "None"
    /\ atlasOwner' = "Render"
    /\ renderPc' = "NeedImages"
    /\ UNCHANGED <<imagesOwner, callerPc, renderOps, callerOps>>

RenderAcquireImages ==
    /\ renderPc = "NeedImages"
    /\ imagesOwner = "None"
    /\ imagesOwner' = "Render"
    /\ renderPc' = "Working"
    /\ UNCHANGED <<atlasOwner, callerPc, renderOps, callerOps>>

RenderRelease ==
    /\ renderPc = "Working"
    /\ atlasOwner = "Render"
    /\ imagesOwner = "Render"
    /\ atlasOwner' = "None"
    /\ imagesOwner' = "None"
    /\ renderOps' = renderOps + 1
    /\ renderPc' = IF renderOps + 1 = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<callerPc, callerOps>>

\* ---- Caller thread (sibling window / media uploader / UI measurer) ----

\* Safe scoped operation 1: with_atlas(...) (atlas only)
CallerStartAtlasOnly ==
    /\ callerPc = "Idle"
    /\ callerOps < MaxOps
    /\ callerPc' = "NeedAtlas"
    /\ UNCHANGED <<atlasOwner, imagesOwner, renderPc, renderOps, callerOps>>

\* Safe scoped operation 2: with_images(...) / upload_image(...) (images only)
CallerStartImagesOnly ==
    /\ callerPc = "Idle"
    /\ callerOps < MaxOps
    /\ callerPc' = "NeedImages"
    /\ UNCHANGED <<atlasOwner, imagesOwner, renderPc, renderOps, callerOps>>

\* Safe scoped operation 3: with_atlas_and_images(...) (atlas -> images, canonical order)
CallerAcquireAtlasForSingleOrBoth ==
    /\ callerPc = "NeedAtlas"
    /\ atlasOwner = "None"
    /\ atlasOwner' = "Caller"
    /\ callerPc' \in {"Working", "NeedImages"}
    /\ UNCHANGED <<imagesOwner, renderPc, renderOps, callerOps>>

\* Acquiring images either as images-only OR after already holding atlas
CallerAcquireImages ==
    /\ callerPc = "NeedImages"
    /\ imagesOwner = "None"
    /\ imagesOwner' = "Caller"
    /\ IF AllowOutOfOrderCaller /\ atlasOwner = "None"
       THEN callerPc' \in {"Working", "NeedAtlasAfterImages"}
       ELSE callerPc' = "Working"
    /\ UNCHANGED <<atlasOwner, renderPc, renderOps, callerOps>>

\* Current code footgun: caller holding images() calls atlas() (lib.rs:541,545)
CallerAcquireAtlasOutOfOrder ==
    /\ callerPc = "NeedAtlasAfterImages"
    /\ atlasOwner = "None"
    /\ atlasOwner' = "Caller"
    /\ callerPc' = "Working"
    /\ UNCHANGED <<imagesOwner, renderPc, renderOps, callerOps>>

CallerRelease ==
    /\ callerPc = "Working"
    /\ atlasOwner' = IF atlasOwner = "Caller" THEN "None" ELSE atlasOwner
    /\ imagesOwner' = IF imagesOwner = "Caller" THEN "None" ELSE imagesOwner
    /\ callerOps' = callerOps + 1
    /\ callerPc' = IF callerOps + 1 = MaxOps THEN "Done" ELSE "Idle"
    /\ UNCHANGED <<renderPc, renderOps>>

DoneStutter ==
    /\ renderPc = "Done"
    /\ callerPc = "Done"
    /\ UNCHANGED vars

Next ==
    \/ RenderStart
    \/ RenderAcquireAtlas
    \/ RenderAcquireImages
    \/ RenderRelease
    \/ CallerStartAtlasOnly
    \/ CallerStartImagesOnly
    \/ CallerAcquireAtlasForSingleOrBoth
    \/ CallerAcquireImages
    \/ CallerAcquireAtlasOutOfOrder
    \/ CallerRelease
    \/ DoneStutter

\* Weak fairness on all progress actions so liveness checks starvation/deadlock
Spec ==
    Init /\ [][Next]_vars
    /\ WF_vars(RenderStart) /\ WF_vars(RenderAcquireAtlas)
    /\ WF_vars(RenderAcquireImages) /\ WF_vars(RenderRelease)
    /\ WF_vars(CallerStartAtlasOnly) /\ WF_vars(CallerStartImagesOnly)
    /\ WF_vars(CallerAcquireAtlasForSingleOrBoth) /\ WF_vars(CallerAcquireImages)
    /\ WF_vars(CallerAcquireAtlasOutOfOrder) /\ WF_vars(CallerRelease)

\* ---- Safety Promises ----

\* Promise 1: Classic AB-BA circular wait is unreachable.
NoCircularWait ==
    ~(atlasOwner = "Render" /\ renderPc = "NeedImages"
      /\ imagesOwner = "Caller" /\ callerPc = "NeedAtlasAfterImages")

\* Promise 2: When both threads finish, no locks remain held.
NoLeakedLocks ==
    (renderPc = "Done" /\ callerPc = "Done") =>
        (atlasOwner = "None" /\ imagesOwner = "None")

\* ---- Liveness Promise ----

EventuallyBothFinish ==
    <>(renderPc = "Done" /\ callerPc = "Done")

================================================================================
