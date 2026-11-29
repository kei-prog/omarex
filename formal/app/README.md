# App / UI / Theme / VT Formal Verification Suite (`everystate`)

Formally model-checked TLA+ specifications covering `crates/omarex/`, `crates/ui-chrome/`, `crates/omarchy-theme/`, and `crates/vt-engine/`.

- **Last confirmed against commit**: `7931a4a`
- **Model checker**: `everystate 0.4.1` (`npx -y everystate`)

## Running All Checks

```sh
cd formal/app

# Verify every proposed explicit-FSM spec (all 11 must exit 0):
for spec in \
  HostManagerLifecycle \
  PaneLifecycleAndBridge \
  MultiWindowApp \
  ThemeWatcher \
  DesktopNotifier \
  WaylandDnd \
  SessionViewSync \
  MediaPlaybackConcurrency \
  MultiClientResizeOwnership \
  VtSnapshotRenderLifecycle \
  UiOverlayFocusAndViewer; do
  npx -y everystate -workers auto "${spec}.tla" || exit 1
done

# Reproduce real current-code counterexamples (all 11 must exit 12 or 13):
for spec in \
  HostManagerLifecycle \
  PaneLifecycleAndBridge \
  MultiWindowApp \
  ThemeWatcher \
  DesktopNotifier \
  WaylandDnd \
  SessionViewSync \
  MediaPlaybackConcurrency \
  MultiClientResizeOwnership \
  VtSnapshotRenderLifecycle \
  UiOverlayFocusAndViewer; do
  npx -y everystate -workers auto -config "${spec}Current.cfg" "${spec}.tla"
  echo "${spec}Current exit=$?"
done
```

## Spec Summary & Verified Bounds (Commit `7931a4a`)

| Spec | Crates / Files | Bounds | Fixed States (Distinct / Gen / Depth) | Current-Code Failure (Exit / Violated) | Individual Guard Mutations Verified |
|---|---|---|---:|---|---:|
| `HostManagerLifecycle.tla` | `omarex/src/host_manager.rs` | `MaxEpoch=2` | 2,227 / 8,528 / 17 (EXIT 0) | EXIT 12 `NoZombieHostAfterRemove` (5 steps) | 4/4 fail |
| `PaneLifecycleAndBridge.tla` | `omarex/src/{pane_store,bridge/events}.rs` | queue≤2, reopen≤2 | 15,029 / 59,087 / 31 (EXIT 0) | EXIT 12 `NoDeadDecoderState` (3 steps) | 4/4 fail |
| `MultiWindowApp.tla` | `omarex/src/{app,bridge/mod,bridge/events}.rs` | `Windows={w1,w2}` | 496 / 4,721 / 10 (EXIT 0) | EXIT 12 `NoOrphanedPromptOnWindowClose` (3 steps) | 5/5 fail |
| `ThemeWatcher.tla` | `omarchy-theme/src/{watcher,hyprland}.rs` | `MaxVersion=2` | 150 / 454 / 9 (EXIT 0, +2 liveness) | EXIT 13 `EventuallyThemeSynced` / `EventuallyRoundingSynced` | 3/3 fail |
| `DesktopNotifier.tla` | `omarchy-theme/src/notify.rs` | `MaxNotifs=2` | 43 / 99 / 7 (EXIT 0, +liveness) | EXIT 12 `NoDroppedNotificationClicks` (3 steps) | 1/1 fail |
| `WaylandDnd.tla` | `omarex/src/wayland_dnd.rs` | `MaxDrags=2` | 26 / 69 / 6 (EXIT 0, +liveness) | EXIT 12 `NoStuckHoverOnReenter` (3 steps) | 4/4 fail |
| `SessionViewSync.tla` | `omarex/src/{workspace,bridge/events,bridge/actions}.rs` | `MaxRev=3, MaxTransientFails=2` | 86 / 209 / 11 (EXIT 0, +liveness) | EXIT 12 `AtMostOneFetchInFlight` (3 steps) | 2/2 fail |
| `MediaPlaybackConcurrency.tla` | `omarex/src/media_viewer.rs` | `MaxSeeks=2` | 126 / 348 / 10 (EXIT 0) | EXIT 12 `NoAudioWhenMutedOrStopped` (4 steps) | 2/2 fail |
| `MultiClientResizeOwnership.tla` | `omarex/src/{workspace,bridge/mod}.rs` | 2 local wins + 1 remote | 20 / 39 / 8 (EXIT 0) | EXIT 12 `NeverFightUnfocusedLocalWindow` (2 steps) | 2/2 fail |
| `VtSnapshotRenderLifecycle.tla` | `vt-engine/src/{snapshot,lib,images,selection}.rs` | 1 dec + 1 term + 1 search | 40 / 89 / 8 (EXIT 0) | EXIT 12 `NoDecoderStallWithoutReady` (2 steps) | 5/5 fail |
| `UiOverlayFocusAndViewer.tla` | `ui-chrome/src/{lib,viewer,modal}.rs` | `MaxGen=2`, 2 tabs | 1,280 / 8,001 / 13 (EXIT 0) | EXIT 12 `NoCrossTabSearchDesync` (3 steps) | 4/4 fail |

**Total**: 11 specs, 36/36 individual guard mutations verified to catch real bugs, 19,523 distinct fixed states checked with 0 errors.

## Phase 2 `everystate conform` Trace Instrumentation Plan

Emit JSONL observations (`{"action": "...", "params": [...], "state": {...}}`) behind a test-only trace hook (`#[cfg(test)]` or `OMAREX_FSM_TRACE`) and validate in `cargo test` via:

```sh
npx -y everystate conform -trace <run.jsonl> formal/app/<Spec>.tla
```

| Spec | Explicit Rust Transitions to Log | Key Logged State Variables |
|---|---|---|
| `HostManagerLifecycle.tla` | `CmdAddHost`, `DialComplete(e)`, `RecvHostEstablished(e)`, `CmdRemoveHost`, `CmdOpenStream`, `CmdCloseStream`, `StreamFinish(s)`, `RecvStreamEnded(g)`, `AttachBegin`, `AttachReconnectClear`, `AttachCompleteOk(ae)` | `hostState`, `hostEpoch`, `establishedEpoch`, `trackedStreamGen`, `attachEpoch`, `attached` |
| `PaneLifecycleAndBridge.tla` | `UiProcessReady`, `UiProcessLive`, `UiProcessReopen`, `UiProcessClosed`, `UiStepBackgroundFinish`, `UiStartTabTransfer`, `UiBlockClosed`, `UiFinishTabTransfer`, `UiFailTabTransfer` | `wsBlockLive`, `transferState`, `openedStreamTracked`, `paneExists`, `hasDecoder`, `hasTerminal`, `paneUid`, `vtOrderSeq` |
| `MultiWindowApp.tla` | `WindowGainFocus(w)`, `OpenRexPrompt(w)`, `StartViewerDownload(w)`, `InternalCloseWindow(w)`, `DeliverCloseRequested(w)`, `RecvViewerDownloadFinished`, `AboutToWaitSpawn` | `openWindows`, `primaryWin`, `focusedWin`, `shuttingDown`, `promptActive`, `promptOwnerWin`, `viewerDlInFlight` |
| `ThemeWatcher.tla` | `StartupArmFirst`, `StartupLoadAfterArm`, `DebounceStart`, `DebounceExpire`, `ReloadAndEmit`, `RetryReload`, `HyprConnect`, `HyprDisconnect`, `HyprHandleReloadEvent` | `watcherPhase`, `watchesArmed`, `lastPalette`, `emittedPalette`, `hyprConnected`, `emittedRounding` |
| `DesktopNotifier.tla` | `SendCallDbus`, `SendInsertPending(id)`, `ListenerAction(id)`, `ListenerClosed(id)` | `daemonState`, `senderState`, `pendingMap`, `clickDelivered` |
| `WaylandDnd.tla` | `CompositorEnterWithMime`, `CompositorEnterWithoutMime`, `OfferMimeLate`, `CompositorLeave`, `CompositorDrop`, `ReaderFinishOk(r)`, `ReaderFinishFail(r)`, `HandleBeginDrop`, `HandleFinishDrop`, `DisplayDestroy` | `handleState`, `activeDragId`, `activeAccepted`, `uiHoverDrag`, `displayAlive` |
| `SessionViewSync.tla` | `RecvViewChanged(r)`, `UnsolicitedFetchView`, `RpcReturnOk(rpc)`, `RpcReturnFail(rpc)`, `RetryNeedsRetry` | `syncState`, `appliedRev`, `pendingRev`, `inFlightRpcs` |
| `MediaPlaybackConcurrency.tla` | `WorkerBeginAudioSpawn`, `WorkerStoreAudio`, `WorkerStoreFfmpeg`, `WorkerExit`, `UiMute`, `UiUnmute`, `UiStop`, `UiPausedSeek`, `SeekWorkerComplete(s)` | `workerPhase`, `stopRequested`, `muted`, `audioRunning`, `ffmpegRunning`, `seekSeq`, `appliedPos` |
| `MultiClientResizeOwnership.tla` | `RemoteDeviceTakesAndResizes`, `LocalRecvSizeChanged`, `LocalWindowRenderResize(w)`, `SwitchLocalFocus` | `localKnownOwner`, `lastServerSize`, `lastSentResize`, `focusedLocalWin` |
| `VtSnapshotRenderLifecycle.tla` | `FeedFinishBeforeReady`, `FeedReadyFromRawFail`, `FeedReadyOk`, `RenderBeginUpdate`, `RenderEndUpdate`, `RenderQueryKitty`, `ReadKittyImagePixels`, `TermBeginFree`, `SearchDropFree` | `decPhase`, `renderPhase`, `termDropPhase`, `searchState` |
| `UiOverlayFocusAndViewer.tla` | `OpenModal`, `CloseModal`, `OpenContextMenu`, `CloseContextMenu`, `ViewerStartLoadTab1`, `ViewerCompleteLoadTab1(g)`, `ViewerOpenSearch`, `ViewerSwitchTab`, `FilePickerStartNavigate`, `FilePickerPressEnter`, `FilePickerRecvDirList(r)` | `modalOpen`, `contextMenuOpen`, `focusOwner`, `viewerActiveTab`, `tab1LoadGen`, `tab1DisplayedGen`, `searchOpen`, `fpPhase`, `fpReqId` |
