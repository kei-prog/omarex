# Formal Verification Specs for `crates/gpu-renderer`

Model-checked with `everystate` (TLA+) at commit `7931a4a` (before Phase 2 refactoring).

## Quick Verification

```sh
cd formal/gpu

# Fixed explicit-FSM designs (ALL must exit 0):
npx -y everystate AtlasFrameEpoch.tla
npx -y everystate OffscreenReadback.tla
npx -y everystate GpuSharedLocks.tla
npx -y everystate SurfaceLifecycle.tla

# Current-code bug reproductions (ALL must fail with exit 12 or 11):
npx -y everystate -config AtlasFrameEpochCurrent.cfg AtlasFrameEpoch.tla       # exit 12: SubmittedFrameCoherent
npx -y everystate -config AtlasFrameEpochMidFrameBug.cfg AtlasFrameEpoch.tla   # exit 12: SubmittedFrameCoherent
npx -y everystate -config AtlasFrameEpochOversizedBug.cfg AtlasFrameEpoch.tla  # exit 12: NoOversizedResetThrash
npx -y everystate -config OffscreenReadbackCurrent.cfg OffscreenReadback.tla   # exit 12: NoLeakedMappingAtRest (poll err)
npx -y everystate -config OffscreenReadbackRangeErrBug.cfg OffscreenReadback.tla # exit 12: NoLeakedMappingAtRest (range err)
npx -y everystate -config GpuSharedLocksCurrent.cfg GpuSharedLocks.tla         # exit 12: NoCircularWait
npx -y everystate -config SurfaceLifecycleCurrent.cfg SurfaceLifecycle.tla     # exit 12: PresentedImpliesStatsReported

# Mutation checks ("See it fail", ALL must fail):
npx -y everystate -config AtlasFrameEpochMutant.cfg AtlasFrameEpoch.tla        # exit 12: stale cachedRows on retry
npx -y everystate -config OffscreenReadbackMutant.cfg OffscreenReadback.tla    # exit 12: guard created after poll
npx -y everystate -config GpuSharedLocksMutant.cfg GpuSharedLocks.tla          # exit 11: deadlock
npx -y everystate -config SurfaceLifecycleMutant.cfg SurfaceLifecycle.tla      # exit 12: NeverPresentStaleSize
```

## Phase 2 `everystate conform` JSONL Trace Format

Wire Rust test harnesses (behind a `#[cfg(test)]` or trace-recorder hook) to emit one JSON object per transition line and validate with:

```sh
npx -y everystate conform -trace <trace.jsonl> formal/gpu/<Spec>.tla
```

### 1. `AtlasFrameEpoch.tla`
Emit on each frame/atlas transition:
- Initial line (no `action`): `{"state":{"monoGen":0,"colorGen":0,"priorTiles":2,"monoResident":[],"cacheGen":0,"cachedRows":[],"frameNum":0,"framePhase":"Idle"}}`
- `BeginFrame`: `{"action":"BeginFrame","state":{"framePhase":"TermRows","frameNum":1,"frameStartMonoGen":0,"emittedEpochs":[]}}`
- `EmitCachedRow` / `BuildDirtyRowFit` / `BuildDirtyRowOverflow`: `{"action":"BuildDirtyRowFit","params":[1],"state":{"monoGen":0,"framePhase":"TermRows","emittedEpochs":[0]}}`
- `EmitUiTextFit` / `EmitUiTextOverflow` / `EmitOversizedGlyph` / `ColorPlaneOverflow`: `{"action":"EmitUiTextOverflow","state":{"monoGen":1,"framePhase":"RetryNeeded"}}`
- `RetryFrameAfterAtlasReset`: `{"action":"RetryFrameAfterAtlasReset","state":{"framePhase":"TermRows","cacheGen":1,"cachedRows":[],"frameStartMonoGen":1,"emittedEpochs":[]}}`
- `CompleteFrame`: `{"action":"CompleteFrame","state":{"framePhase":"Idle","emittedEpochs":[]}}` (or `"Done"` on final frame)

### 2. `OffscreenReadback.tla`
- Initial line: `{"state":{"opCount":0,"bufferState":"Unmapped","opPhase":"Idle","callbackState":"None","validationError":false}}`
- `EncodeCopyToStaging`: `{"action":"EncodeCopyToStaging","state":{"opCount":1,"opPhase":"CopiedToStaging","bufferState":"Unmapped"}}`
- `StartMapAsync`: `{"action":"StartMapAsync","state":{"opPhase":"Mapping","bufferState":"PendingMap","callbackState":"Pending"}}`
- `PollWaitOkCallbackOk` / `PollWaitOkCallbackErr` / `PollWaitErrOrIncomplete`
- `GetMappedRangeOk` / `GetMappedRangeErr`
- `CopyRowsAndUnmap`: `{"action":"CopyRowsAndUnmap","state":{"opPhase":"Idle","bufferState":"Unmapped","callbackState":"None"}}`

### 3. `GpuSharedLocks.tla`
- Initial line: `{"state":{"atlasOwner":"None","imagesOwner":"None","renderPc":"Idle","callerPc":"Idle","renderOps":0,"callerOps":0}}`
- Log ordered lock transitions via a shared atomic trace vector: `RenderStart`, `RenderAcquireAtlas`, `RenderAcquireImages`, `RenderRelease`, `CallerStartAtlasOnly`, `CallerStartImagesOnly`, `CallerAcquireAtlasForSingleOrBoth`, `CallerAcquireImages`, `CallerRelease`.

### 4. `SurfaceLifecycle.tla`
- Initial line: `{"state":{"frameNum":0,"phase":"Idle","presentedThisFrame":false,"outcome":"None"}}`
- `BeginPresent`, `AcquireReady` (`"params":[subopt, sizeOk]`), `AcquireReconfiguredFirst`, `AcquireSkippedOrSecondReconfig`, `DropStaleSizeAndRetry`, `RenderAndPresent`, `FinishFrame`.
