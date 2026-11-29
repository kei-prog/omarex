---- MODULE VtSnapshotRenderLifecycle ----
(***************************************************************************
 * Formal model of `vt-engine` streaming snapshot decoder, two-phase
 * `RenderState` update, Kitty image cross-lock TOCTOU, and `Weak`-referenced
 * `TerminalSearch`/`SelectionGesture` teardown races:
 *   - `crates/vt-engine/src/snapshot.rs` (`SnapshotDecoder`)
 *   - `crates/vt-engine/src/lib.rs` (`RenderState`, `TerminalInner`)
 *   - `crates/vt-engine/src/images.rs` (`read_kitty_image`)
 *   - `crates/vt-engine/src/selection.rs` (`TerminalSearch::drop`)
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - FeedFinishBeforeReady   -> snapshot.rs:489-495 advance_record_scanner
 *   - FeedReadyFromRawFail    -> snapshot.rs:234-243 ghostty_snapshot_decoder_ready + Terminal::from_raw
 *   - RenderBeginUpdate       -> vt-engine/src/lib.rs:2168 RenderState::begin_update
 *   - RenderEndUpdate         -> vt-engine/src/lib.rs:2245 RenderState::end_update
 *   - RenderQueryKitty        -> vt-engine/src/lib.rs:2446 RenderState::kitty_placements
 *   - TerminalScreenSwitch    -> vt-engine/src/lib.rs:1338 Terminal::write (alt-screen / image replace)
 *   - ReadKittyImagePixels    -> vt-engine/src/images.rs:255 read_kitty_image
 *   - TermBeginFree           -> vt-engine/src/lib.rs:816 TerminalInner::drop (Arc refcount -> 0)
 *   - SearchDropFree          -> vt-engine/src/selection.rs:2404 TerminalSearch::drop (Weak::upgrade)
 *
 * Run:
 *   npx -y everystate -config VtSnapshotRenderLifecycleCurrent.cfg VtSnapshotRenderLifecycle.tla
 *   npx -y everystate VtSnapshotRenderLifecycle.tla
 ***************************************************************************)

EXTENDS Naturals

CONSTANTS
    ValidateReadyBeforeFinish, \* FALSE = current code (snapshot.rs:491 sets finish_end without ready_end -> stall!)
                               \* TRUE  = fixed code (FINISH without READY immediately returns InvalidSnapshot -> Poisoned)
    PoisonOnFromRawFail,       \* FALSE = current code (snapshot.rs:240 `?` leaves phase=BeforeReady with freed raw_term!)
                               \* TRUE  = fixed code (from_raw error poisons decoder and releases C handle cleanly)
    EnforceRenderTypestate,    \* FALSE = current code (lib.rs:2446 allows kitty_placements() before end_update()!)
                               \* TRUE  = fixed code (PendingRenderUpdate typestate forbids reads until end_update)
    AtomicKittyReadOrCheckGen, \* FALSE = current code (images.rs:255 reads active screen after separate lock without gen check!)
                               \* TRUE  = fixed code (read_kitty_image verifies captured screen & generation under lock)
    StrongOrSerializedDrop     \* FALSE = current code (selection.rs:2408 Weak::upgrade()==None races TerminalInner::drop!)
                               \* TRUE  = fixed code (TerminalSearch holds Arc<Mutex<TerminalInner>> or shared teardown lock)

VARIABLES
    \* SnapshotDecoder state
    decPhase,                  \* "BeforeReady" | "BackgroundHistory" | "Finished" | "Poisoned"
    rawTermDangling,           \* BOOLEAN: C decoder holds raw_term already freed by failed from_raw
    stalledWithoutReady,       \* BOOLEAN: finish_end set while ready_end is None (infinite NeedMoreData)

    \* RenderState 2-phase update state
    renderPhase,               \* "Uninitialized" | "Updating" | "Ready"
    capturedScreen,            \* "Primary" | "Alt" (screen captured in begin_update)
    capturedImgGen,            \* 1..2 (image generation captured in begin_update)

    \* Terminal & Search lifecycle state
    activeScreen,              \* "Primary" | "Alt"
    activeImgGen,              \* 1..2
    termDropPhase,             \* "Alive" | "FreeingC" | "Freed"
    searchState,               \* "Alive" | "Freed"

    \* Fault latches
    uafDoubleReady,            \* BOOLEAN: decoder stayed BeforeReady after from_raw freed raw_term
    renderPreconditionViolated,\* BOOLEAN: kitty_placements called while renderPhase # "Ready"
    kittyToctouMismatch,       \* BOOLEAN: read_kitty_image read wrong screen or wrong generation
    concurrentFreeRace         \* BOOLEAN: ghostty_search_free ran while TerminalInner was in FreeingC!

vars == <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase, capturedScreen,
          capturedImgGen, activeScreen, activeImgGen, termDropPhase, searchState,
          uafDoubleReady, renderPreconditionViolated, kittyToctouMismatch, concurrentFreeRace>>

TypeOK ==
    /\ decPhase \in {"BeforeReady", "BackgroundHistory", "Finished", "Poisoned"}
    /\ rawTermDangling \in BOOLEAN
    /\ stalledWithoutReady \in BOOLEAN
    /\ renderPhase \in {"Uninitialized", "Updating", "Ready"}
    /\ capturedScreen \in {"Primary", "Alt"}
    /\ capturedImgGen \in {1, 2}
    /\ activeScreen \in {"Primary", "Alt"}
    /\ activeImgGen \in {1, 2}
    /\ termDropPhase \in {"Alive", "FreeingC", "Freed"}
    /\ searchState \in {"Alive", "Freed"}
    /\ uafDoubleReady \in BOOLEAN
    /\ renderPreconditionViolated \in BOOLEAN
    /\ kittyToctouMismatch \in BOOLEAN
    /\ concurrentFreeRace \in BOOLEAN

Init ==
    /\ decPhase = "BeforeReady"
    /\ rawTermDangling = FALSE
    /\ stalledWithoutReady = FALSE
    /\ renderPhase = "Uninitialized"
    /\ capturedScreen = "Primary"
    /\ capturedImgGen = 1
    /\ activeScreen = "Primary"
    /\ activeImgGen = 1
    /\ termDropPhase = "Alive"
    /\ searchState = "Alive"
    /\ uafDoubleReady = FALSE
    /\ renderPreconditionViolated = FALSE
    /\ kittyToctouMismatch = FALSE
    /\ concurrentFreeRace = FALSE

\* Malformed snapshot delivers FINISH record without READY (snapshot.rs:489-495).
FeedFinishBeforeReady ==
    /\ decPhase = "BeforeReady"
    /\ ~stalledWithoutReady
    /\ IF ValidateReadyBeforeFinish
       THEN /\ decPhase' = "Poisoned"
            /\ UNCHANGED stalledWithoutReady
       ELSE \* Current code L492 sets finish_end and returns Ok(NeedMoreData) forever!
            /\ stalledWithoutReady' = TRUE
            /\ UNCHANGED decPhase
    /\ UNCHANGED <<rawTermDangling, renderPhase, capturedScreen, capturedImgGen,
                   activeScreen, activeImgGen, termDropPhase, searchState,
                   uafDoubleReady, renderPreconditionViolated, kittyToctouMismatch,
                   concurrentFreeRace>>

\* Snapshot hits READY, C ready() succeeds, then Terminal::from_raw() fails (snapshot.rs:234-243).
FeedReadyFromRawFail ==
    /\ decPhase = "BeforeReady"
    /\ ~stalledWithoutReady
    /\ IF PoisonOnFromRawFail
       THEN /\ decPhase' = "Poisoned"
            /\ UNCHANGED <<rawTermDangling, uafDoubleReady>>
       ELSE \* Current code L240 `?` leaves phase=BeforeReady while raw_term was freed!
            /\ rawTermDangling' = TRUE
            /\ uafDoubleReady' = TRUE
            /\ UNCHANGED decPhase
    /\ UNCHANGED <<stalledWithoutReady, renderPhase, capturedScreen, capturedImgGen,
                   activeScreen, activeImgGen, termDropPhase, searchState,
                   renderPreconditionViolated, kittyToctouMismatch, concurrentFreeRace>>

\* Normal snapshot reaches READY cleanly.
FeedReadyOk ==
    /\ decPhase = "BeforeReady"
    /\ ~stalledWithoutReady
    /\ ~rawTermDangling
    /\ decPhase' = "BackgroundHistory"
    /\ UNCHANGED <<rawTermDangling, stalledWithoutReady, renderPhase, capturedScreen,
                   capturedImgGen, activeScreen, activeImgGen, termDropPhase, searchState,
                   uafDoubleReady, renderPreconditionViolated, kittyToctouMismatch,
                   concurrentFreeRace>>

\* RenderState::begin_update captures placements on activeScreen/activeImgGen (lib.rs:2168).
RenderBeginUpdate ==
    /\ decPhase = "BackgroundHistory"
    /\ termDropPhase = "Alive"
    /\ renderPhase \in {"Uninitialized", "Ready"}
    /\ renderPhase' = "Updating"
    /\ capturedScreen' = activeScreen
    /\ capturedImgGen' = activeImgGen
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, activeScreen,
                   activeImgGen, termDropPhase, searchState, uafDoubleReady,
                   renderPreconditionViolated, kittyToctouMismatch, concurrentFreeRace>>

\* RenderState::end_update completes lock-free resolution (lib.rs:2245).
RenderEndUpdate ==
    /\ renderPhase = "Updating"
    /\ renderPhase' = "Ready"
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, capturedScreen,
                   capturedImgGen, activeScreen, activeImgGen, termDropPhase, searchState,
                   uafDoubleReady, renderPreconditionViolated, kittyToctouMismatch,
                   concurrentFreeRace>>

\* Caller invokes RenderState::kitty_placements() (lib.rs:2446; unsafe precondition requires Ready!).
RenderQueryKitty ==
    /\ decPhase = "BackgroundHistory"
    /\ IF EnforceRenderTypestate
       THEN /\ renderPhase = "Ready"
            /\ UNCHANGED renderPreconditionViolated
       ELSE \* Current code allows calling kitty_placements() in Uninitialized or Updating!
            /\ renderPhase \in {"Uninitialized", "Updating", "Ready"}
            /\ renderPreconditionViolated' = (renderPreconditionViolated \/ renderPhase # "Ready")
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, activeScreen, activeImgGen,
                   termDropPhase, searchState, uafDoubleReady, kittyToctouMismatch,
                   concurrentFreeRace>>

\* Between begin_update and read_kitty_image, PTY switches screen or overwrites Kitty image.
TerminalSwitchScreenOrImage ==
    /\ decPhase = "BackgroundHistory"
    /\ termDropPhase = "Alive"
    /\ activeScreen = "Primary"
    /\ activeScreen' = "Alt"
    /\ activeImgGen' = 2
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, termDropPhase, searchState,
                   uafDoubleReady, renderPreconditionViolated, kittyToctouMismatch,
                   concurrentFreeRace>>

\* Caller invokes read_kitty_image(&term, id) under a separate terminal lock (images.rs:255).
ReadKittyImagePixels ==
    /\ decPhase = "BackgroundHistory"
    /\ termDropPhase = "Alive"
    /\ renderPhase = "Ready"
    /\ IF AtomicKittyReadOrCheckGen
       THEN \* Fixed code verifies screen + generation match captured placement (returns None on mismatch).
            UNCHANGED kittyToctouMismatch
       ELSE \* Current code queries active screen without checking captured screen/gen!
            kittyToctouMismatch' = (kittyToctouMismatch \/ activeScreen # capturedScreen \/ activeImgGen # capturedImgGen)
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, activeScreen, activeImgGen,
                   termDropPhase, searchState, uafDoubleReady, renderPreconditionViolated,
                   concurrentFreeRace>>

\* Last Arc<Mutex<TerminalInner>> drops: Arc strong count hits 0 (Weak::upgrade now returns None!)
\* while TerminalInner::drop enters ghostty_terminal_free (lib.rs:816).
TermBeginFree ==
    /\ termDropPhase = "Alive"
    /\ (StrongOrSerializedDrop => searchState = "Freed") \* Strong Arc keeps TerminalInner alive until Search drops!
    /\ termDropPhase' = "FreeingC"
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, activeScreen, activeImgGen,
                   searchState, uafDoubleReady, renderPreconditionViolated,
                   kittyToctouMismatch, concurrentFreeRace>>

TermFinishFree ==
    /\ termDropPhase = "FreeingC"
    /\ termDropPhase' = "Freed"
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, activeScreen, activeImgGen,
                   searchState, uafDoubleReady, renderPreconditionViolated,
                   kittyToctouMismatch, concurrentFreeRace>>

\* TerminalSearch::drop executes ghostty_search_free (selection.rs:2404-2414).
SearchDropFree ==
    /\ searchState = "Alive"
    /\ searchState' = "Freed"
    \* When StrongOrSerializedDrop = FALSE, Weak::upgrade() returns None as soon as termDropPhase="FreeingC",
    \* so ghostty_search_free runs concurrently with ghostty_terminal_free!
    /\ concurrentFreeRace' = (concurrentFreeRace \/ (termDropPhase = "FreeingC"))
    /\ UNCHANGED <<decPhase, rawTermDangling, stalledWithoutReady, renderPhase,
                   capturedScreen, capturedImgGen, activeScreen, activeImgGen,
                   termDropPhase, uafDoubleReady, renderPreconditionViolated,
                   kittyToctouMismatch>>

Next ==
    \/ FeedFinishBeforeReady
    \/ FeedReadyFromRawFail
    \/ FeedReadyOk
    \/ RenderBeginUpdate
    \/ RenderEndUpdate
    \/ RenderQueryKitty
    \/ TerminalSwitchScreenOrImage
    \/ ReadKittyImagePixels
    \/ TermBeginFree
    \/ TermFinishFree
    \/ SearchDropFree

Spec == Init /\ [][Next]_vars

\* Safety promises:
NoDecoderStallWithoutReady == ~stalledWithoutReady
NoDanglingTerminalOnFromRawErr == ~uafDoubleReady
NoRenderPhasePreconditionViolation == ~renderPreconditionViolated
NoKittyCrossLockToctou == ~kittyToctouMismatch
NoConcurrentSearchTerminalFreeRace == ~concurrentFreeRace

====
