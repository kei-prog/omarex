---------------------------- MODULE AtlasFrameEpoch ----------------------------
(*
 * Formal model of GPU-FSM-1: GlyphAtlas plane overflow reset, oversized-glyph
 * rejection, and per-frame UV epoch coherence across TerminalPaneCache and
 * unified DrawList / SceneFrame rendering.
 *
 * Rust source mapping:
 *   - crates/gpu-renderer/src/atlas.rs:
 *       AtlasPlane::allocate_and_upload   (:194)
 *       GlyphAtlas::shape_text_run        (:650)
 *       GlyphAtlas::emit_terminal_shaped_run (:963)
 *       GlyphAtlas::upload_mono_with_reset (:1401)
 *       GlyphAtlas::upload_color_with_reset(:1416)
 *       GlyphAtlas::reset_mono_plane      (:1432)
 *       GlyphAtlas::reset_color_plane     (:1447)
 *   - crates/gpu-renderer/src/terminal_pass.rs:
 *       TerminalPaneCache::build_pane     (:273)
 *       TerminalPaneCache::build_from_vt_render_state_with_cursor_override (:421)
 *       TerminalPaneCache::invalidate_if_metrics_changed (:616)
 *   - crates/gpu-renderer/src/lib.rs:
 *       render_into_view_shared           (:901-1014)
 *
 * Run with:
 *   npx -y everystate formal/gpu/AtlasFrameEpoch.tla
 *   npx -y everystate -config formal/gpu/AtlasFrameEpochCurrent.cfg formal/gpu/AtlasFrameEpoch.tla
 *   npx -y everystate -config formal/gpu/AtlasFrameEpochOversizedBug.cfg formal/gpu/AtlasFrameEpoch.tla
 *   npx -y everystate -config formal/gpu/AtlasFrameEpochMutant.cfg formal/gpu/AtlasFrameEpoch.tla
 *)

EXTENDS Naturals, FiniteSets

CONSTANTS
    PlaneCapacity,          \* Max monochrome tiles in mono plane (e.g. 3)
    MaxResets,              \* Bound on generation counter for finiteness (e.g. 3)
    MaxFrames,              \* Number of consecutive frames to check (e.g. 2)
    DistinguishOversized,   \* FALSE = current Option::None bug; TRUE = PlaneAlloc enum
    RetryOnMidFrameReset,   \* FALSE = current direct submit; TRUE = FrameGlyphBuild::AtlasResetRetry
    SplitPlaneGenerations,  \* FALSE = shared generation; TRUE = separate mono_gen / color_gen
    InvalidateCacheOnRetry  \* TRUE in fixed design; FALSE in mutant to test cache-stale catch

VARIABLES
    monoGen,                \* Current monochrome atlas generation (0..MaxResets)
    colorGen,               \* Current color atlas generation (0..MaxResets)
    priorTiles,             \* Occupied mono tiles from prior frames/fonts (0..PlaneCapacity-1)
    monoResident,           \* Current frame glyph keys resident in mono_plane (SUBSET {"r1","r2","ui"})
    cacheGen,               \* TerminalPaneCache.last_atlas_generation
    cachedRows,             \* Rows cached in TerminalPaneCache (SUBSET {1, 2})
    cachedRowEpoch,         \* [ {1,2} -> 0..MaxResets ] epoch of UVs stored in CachedRow
    frameNum,               \* Current frame index (0..MaxFrames)
    framePhase,             \* "Idle" | "TermRows" | "UiChrome" | "RetryNeeded" | "Submitted" | "Done"
    nextRow,                \* Next terminal row to process (1..3)
    frameStartMonoGen,      \* Mono generation observed at frame build start
    emittedEpochs,          \* Set of mono epochs referenced by staged GlyphInstances for this frame
    oversizedResetTriggered,\* TRUE if an oversized/empty request wiped the atlas
    colorResetWipedMono     \* TRUE if a color-plane overflow bumped monoGen / invalidated mono cache

vars == <<
    monoGen, colorGen, priorTiles, monoResident, cacheGen, cachedRows,
    cachedRowEpoch, frameNum, framePhase, nextRow, frameStartMonoGen,
    emittedEpochs, oversizedResetTriggered, colorResetWipedMono
>>

GlyphKeys == {"r1", "r2", "ui"}
RowKey(r) == IF r = 1 THEN "r1" ELSE "r2"
MonoUsed == priorTiles + Cardinality(monoResident)

TypeOK ==
    /\ monoGen \in 0..MaxResets
    /\ colorGen \in 0..MaxResets
    /\ priorTiles \in 0..PlaneCapacity
    /\ monoResident \subseteq GlyphKeys
    /\ MonoUsed <= PlaneCapacity
    /\ cacheGen \in 0..MaxResets
    /\ cachedRows \subseteq {1, 2}
    /\ cachedRowEpoch \in [{1, 2} -> 0..MaxResets]
    /\ frameNum \in 0..MaxFrames
    /\ framePhase \in {"Idle", "TermRows", "UiChrome", "RetryNeeded", "Submitted", "Done"}
    /\ nextRow \in 1..3
    /\ frameStartMonoGen \in 0..MaxResets
    /\ emittedEpochs \subseteq (0..MaxResets)
    /\ oversizedResetTriggered \in BOOLEAN
    /\ colorResetWipedMono \in BOOLEAN

Init ==
    /\ monoGen = 0
    /\ colorGen = 0
    /\ priorTiles \in 0..(PlaneCapacity - 1)
    /\ monoResident = {}
    /\ cacheGen = 0
    /\ cachedRows = {}
    /\ cachedRowEpoch = [r \in {1, 2} |-> 0]
    /\ frameNum = 0
    /\ framePhase = "Idle"
    /\ nextRow = 1
    /\ frameStartMonoGen = 0
    /\ emittedEpochs = {}
    /\ oversizedResetTriggered = FALSE
    /\ colorResetWipedMono = FALSE

\* TerminalPaneCache::build_pane entry + invalidate_if_metrics_changed (terminal_pass.rs:283,616)
BeginFrame ==
    /\ framePhase = "Idle"
    /\ frameNum < MaxFrames
    /\ frameNum' = frameNum + 1
    /\ framePhase' = "TermRows"
    /\ nextRow' = 1
    /\ frameStartMonoGen' = monoGen
    /\ emittedEpochs' = {}
    /\ IF cacheGen /= monoGen
       THEN /\ cachedRows' = {}
            /\ cacheGen' = monoGen
       ELSE /\ UNCHANGED <<cachedRows, cacheGen>>
    /\ UNCHANGED <<
        monoGen, colorGen, priorTiles, monoResident, cachedRowEpoch,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* Clean row cache hit in TerminalPaneCache::build_pane (terminal_pass.rs:327,364)
EmitCachedRow(r) ==
    /\ framePhase = "TermRows"
    /\ nextRow = r
    /\ r \in cachedRows
    /\ emittedEpochs' = emittedEpochs \cup {cachedRowEpoch[r]}
    /\ nextRow' = r + 1
    /\ framePhase' = IF r = 2 THEN "UiChrome" ELSE "TermRows"
    /\ UNCHANGED <<
        monoGen, colorGen, priorTiles, monoResident, cacheGen, cachedRows,
        cachedRowEpoch, frameNum, frameStartMonoGen,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* Dirty row rebuild where glyph is already resident or fits in mono_plane (atlas.rs:1408)
BuildDirtyRowFit(r) ==
    /\ framePhase = "TermRows"
    /\ nextRow = r
    /\ LET k == RowKey(r) IN
       /\ (k \in monoResident) \/ (MonoUsed < PlaneCapacity)
       /\ monoResident' = monoResident \cup {k}
       /\ cachedRows' = cachedRows \cup {r}
       /\ cachedRowEpoch' = [cachedRowEpoch EXCEPT ![r] = monoGen]
       /\ emittedEpochs' = emittedEpochs \cup {monoGen}
       /\ nextRow' = r + 1
       /\ framePhase' = IF r = 2 THEN "UiChrome" ELSE "TermRows"
       /\ UNCHANGED <<
            monoGen, colorGen, priorTiles, cacheGen, frameNum,
            frameStartMonoGen, oversizedResetTriggered, colorResetWipedMono
          >>

\* Dirty row rebuild overflowing mono_plane -> upload_mono_with_reset (atlas.rs:1411-1413)
BuildDirtyRowOverflow(r) ==
    /\ framePhase = "TermRows"
    /\ nextRow = r
    /\ LET k == RowKey(r) IN
       /\ k \notin monoResident
       /\ MonoUsed = PlaneCapacity
       /\ monoGen < MaxResets
       /\ monoGen' = monoGen + 1
       /\ priorTiles' = 0
       /\ monoResident' = {k}
       /\ cachedRows' = cachedRows \cup {r}
       /\ cachedRowEpoch' = [cachedRowEpoch EXCEPT ![r] = monoGen + 1]
       /\ emittedEpochs' = emittedEpochs \cup {monoGen + 1}
       /\ nextRow' = r + 1
       /\ framePhase' = IF r = 2 THEN "UiChrome" ELSE "TermRows"
       /\ UNCHANGED <<
            colorGen, cacheGen, frameNum, frameStartMonoGen,
            oversizedResetTriggered, colorResetWipedMono
          >>

\* UI text/icon shaping in render_into_view_shared fitting in mono_plane (lib.rs:997-1007)
EmitUiTextFit ==
    /\ framePhase = "UiChrome"
    /\ ("ui" \in monoResident) \/ (MonoUsed < PlaneCapacity)
    /\ monoResident' = monoResident \cup {"ui"}
    /\ emittedEpochs' = emittedEpochs \cup {monoGen}
    /\ framePhase' = IF RetryOnMidFrameReset /\ monoGen /= frameStartMonoGen
                     THEN "RetryNeeded"
                     ELSE "Submitted"
    /\ UNCHANGED <<
        monoGen, colorGen, priorTiles, cacheGen, cachedRows, cachedRowEpoch,
        frameNum, nextRow, frameStartMonoGen,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* UI text/icon shaping overflowing mono_plane mid-frame (lib.rs:997-1007, atlas.rs:1412)
EmitUiTextOverflow ==
    /\ framePhase = "UiChrome"
    /\ "ui" \notin monoResident
    /\ MonoUsed = PlaneCapacity
    /\ monoGen < MaxResets
    /\ monoGen' = monoGen + 1
    /\ priorTiles' = 0
    /\ monoResident' = {"ui"}
    /\ emittedEpochs' = emittedEpochs \cup {monoGen + 1}
    /\ framePhase' = IF RetryOnMidFrameReset THEN "RetryNeeded" ELSE "Submitted"
    /\ UNCHANGED <<
        colorGen, cacheGen, cachedRows, cachedRowEpoch,
        frameNum, nextRow, frameStartMonoGen,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* Oversized glyph/icon (padded > MONO_ATLAS_SIZE) in AtlasPlane::allocate_and_upload (atlas.rs:206,1408)
EmitOversizedGlyph ==
    /\ framePhase = "UiChrome"
    /\ IF DistinguishOversized
       THEN /\ framePhase' = IF RetryOnMidFrameReset /\ monoGen /= frameStartMonoGen
                             THEN "RetryNeeded"
                             ELSE "Submitted"
            /\ UNCHANGED <<
                monoGen, colorGen, priorTiles, monoResident, cacheGen,
                cachedRows, cachedRowEpoch, frameNum, nextRow,
                frameStartMonoGen, emittedEpochs,
                oversizedResetTriggered, colorResetWipedMono
               >>
       ELSE /\ monoGen < MaxResets
            /\ monoGen' = monoGen + 1
            /\ priorTiles' = 0
            /\ monoResident' = {}
            /\ oversizedResetTriggered' = TRUE
            /\ framePhase' = IF RetryOnMidFrameReset THEN "RetryNeeded" ELSE "Submitted"
            /\ UNCHANGED <<
                colorGen, cacheGen, cachedRows, cachedRowEpoch,
                frameNum, nextRow, frameStartMonoGen, emittedEpochs,
                colorResetWipedMono
               >>

\* Color atlas overflow (emoji/brand SVG) during UI pass (atlas.rs:1416-1457)
ColorPlaneOverflow ==
    /\ framePhase = "UiChrome"
    /\ colorGen < MaxResets
    /\ IF SplitPlaneGenerations
       THEN /\ colorGen' = colorGen + 1
            /\ framePhase' = IF RetryOnMidFrameReset /\ monoGen /= frameStartMonoGen
                             THEN "RetryNeeded"
                             ELSE "Submitted"
            /\ UNCHANGED <<
                monoGen, priorTiles, monoResident, cacheGen, cachedRows,
                cachedRowEpoch, frameNum, nextRow, frameStartMonoGen,
                emittedEpochs, oversizedResetTriggered, colorResetWipedMono
               >>
       ELSE /\ monoGen < MaxResets
            /\ colorGen' = colorGen + 1
            /\ monoGen' = monoGen + 1
            /\ colorResetWipedMono' = TRUE
            /\ framePhase' = IF RetryOnMidFrameReset THEN "RetryNeeded" ELSE "Submitted"
            /\ UNCHANGED <<
                priorTiles, monoResident, cacheGen, cachedRows,
                cachedRowEpoch, frameNum, nextRow, frameStartMonoGen,
                emittedEpochs, oversizedResetTriggered
               >>

\* Fixed design: mid-frame atlas reset discards staged glyphs, invalidates row cache, re-emits once
RetryFrameAfterAtlasReset ==
    /\ framePhase = "RetryNeeded"
    /\ framePhase' = "TermRows"
    /\ nextRow' = 1
    /\ frameStartMonoGen' = monoGen
    /\ emittedEpochs' = {}
    /\ IF InvalidateCacheOnRetry
       THEN /\ cachedRows' = {}
            /\ cacheGen' = monoGen
       ELSE /\ UNCHANGED <<cachedRows, cacheGen>>
    /\ UNCHANGED <<
        monoGen, colorGen, priorTiles, monoResident, cachedRowEpoch,
        frameNum, oversizedResetTriggered, colorResetWipedMono
       >>

\* Frame submitted to GPU queue (lib.rs:1126)
CompleteFrame ==
    /\ framePhase = "Submitted"
    /\ framePhase' = IF frameNum = MaxFrames THEN "Done" ELSE "Idle"
    /\ emittedEpochs' = {}
    /\ UNCHANGED <<
        monoGen, colorGen, priorTiles, monoResident, cacheGen, cachedRows,
        cachedRowEpoch, frameNum, nextRow, frameStartMonoGen,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* Between frames, external UI work / font scaling can occupy additional prior tiles
ExternalFontWork ==
    /\ framePhase = "Idle"
    /\ frameNum < MaxFrames
    /\ MonoUsed < PlaneCapacity
    /\ priorTiles' = priorTiles + 1
    /\ UNCHANGED <<
        monoGen, colorGen, monoResident, cacheGen, cachedRows, cachedRowEpoch,
        frameNum, framePhase, nextRow, frameStartMonoGen, emittedEpochs,
        oversizedResetTriggered, colorResetWipedMono
       >>

\* Terminal stutter so built-in deadlock checking flags only unexpected stalls
DoneStutter ==
    /\ framePhase = "Done"
    /\ UNCHANGED vars

Next ==
    \/ BeginFrame
    \/ \E r \in {1, 2} : EmitCachedRow(r)
    \/ \E r \in {1, 2} : BuildDirtyRowFit(r)
    \/ \E r \in {1, 2} : BuildDirtyRowOverflow(r)
    \/ EmitUiTextFit
    \/ EmitUiTextOverflow
    \/ EmitOversizedGlyph
    \/ ColorPlaneOverflow
    \/ RetryFrameAfterAtlasReset
    \/ CompleteFrame
    \/ ExternalFontWork
    \/ DoneStutter

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(Next)

\* ---- Safety Promises ----

\* Promise 1: Every submitted frame references ONLY the current monochrome atlas epoch.
\* Zero stale/overwritten UVs ever reach the GPU render pass.
SubmittedFrameCoherent ==
    framePhase = "Submitted" =>
        \A e \in emittedEpochs : e = monoGen

\* Promise 2: Oversized/empty glyphs NEVER trigger an atlas wipe/reset.
NoOversizedResetThrash ==
    ~oversizedResetTriggered

\* Promise 3: Color-plane overflow never forces monochrome cache invalidation.
MonoCacheIsolatedFromColorReset ==
    ~colorResetWipedMono

\* ---- Liveness Promise ----

\* Promise 4: Every run eventually finishes all frames (no retry livelock).
EventuallyAllFramesComplete ==
    <>(framePhase = "Done")

================================================================================
