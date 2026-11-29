# Explicit State Machines & Formal Verification Report

**Baseline:** commit `7931a4a` → **Target:** all 7 crates across `omarex`  
**Model Checker:** [`everystate`](https://github.com/mattzcarey/everystate) `0.4.1` (TLA+ model checking + `everystate conform` trace verification)  
**Property Testing:** `proptest` covering all 12 historical bug classes mined from `git log`

---

## Executive Summary

Every implicit state machine across all 7 crates of `omarex` (`boolean` flag clusters, coupled `Option` fields, sentinel caches, and ad-hoc phase variables) has been refactored into **99 explicit, compile-time-checked Rust enum state machines** making illegal state combinations unrepresentable.

Every concurrent, protocol, async-I/O, GPU-epoch, and multi-window subsystem is now backed by **22 formal TLA+ specifications** (`formal/{gpu,proto,app}/`) exhaustively model-checked with `everystate` (**22,323 distinct reachable states / 90,937 generated transitions**), verified against **39 pre-refactor & negative-mutation failure configs** ("see it fail"), and wired directly into `cargo test --workspace` via live **`everystate conform`** trace verification.

### Before vs. After Proof-Bar Scorecard

| Gate / Metric | Baseline (`7931a4a`) | After Refactor | Delta |
|---|---:|---:|---:|
| `./bin/test` (`fmt` + `clippy -D warnings` + `cargo test`) | **FAIL** (6 `rustfmt` diffs) | **EXIT 0** (0 diffs, 0 warnings) | Fixed |
| Cargo Workspace Tests | 284 passed | **423 passed** (0 failed, 0 ignored) | **+139 (+48.9%)** |
| Opaque-Box E2E Suite (`./tests/e2e/run_e2e.sh`) | 263 tests | **263 / 263 passed** (`T1: 120, T2: 110, T3: 22, T4: 11`) | 0 regressions |
| Formal TLA+ Specs (`formal/**/*.tla`) | 0 | **22 / 22 Fixed EXIT 0** (+ **39 / 39** bug/mutant EXIT 11–13) | +22 specs / 61 cfgs |
| Live `everystate conform` Suites in `cargo test` | 0 | **22 / 22 specs** (+ paired negative EXIT 20/12 checks) | 100% wired |
| Historical Bug Classes Locked in `proptest` | 0 / 12 | **12 / 12 classes** (28 `proptest` functions) | 100% covered |
| Implicit State Machines Converted to Explicit Enums | 0 | **99 explicit FSMs** across 7 / 7 crates | 100% coverage |
| Prod Panic Surface (`unwrap`/`expect`/`panic!`/`unreachable!`) | 32 sites | **0 sites** across all 7 crates | **−100%** |
| Temporary `#[deprecated]` Migration Shims Remaining | — | **0** | Clean |
| Non-FFI Production `unsafe` (outside `vt-engine` C FFI) | 1 | **1** (`wayland_dnd.rs` foreign `wl_display`, UAF fixed) | Audited |
| Release Binary (`./bin/build`) | 22 MiB | **23 MiB** (`EXIT 0`) | Clean |

---

## Critical Bugs Proven by `everystate` & Eliminated

Every one of the 22 TLA+ specs reproduced concrete counterexamples on the pre-refactor codebase (`7931a4a`). Highlights:

### Memory Safety & FFI Soundness (3)
1. **Wayland DnD `wl_display` Use-After-Free (`crates/omarex/src/wayland_dnd.rs`)** — `Drop` spawned a detached `omarex-dnd-read` thread holding `WlDataOffer`/`Connection` (`Backend::from_foreign_display`) without joining it in `WaylandDndHandle::drop`. Fixed with `ReaderThreadRegistry` + `CancellablePipeReader` joining all reader threads before `wl_display` drops, plus strict drop order (`wayland_dnd → surface → context → window`) in `app.rs`.
2. **`vt-engine` `SnapshotDecoder` UAF & Infinite Stall (`crates/vt-engine/src/snapshot.rs`)** — `from_raw` returning `Err` left `BeforeReady` holding a freed `raw_term`, and `FINISH` arriving before `READY` stalled forever. Fixed with explicit `DecoderState::{BeforeReady, BackgroundHistory, Finished, Poisoned}` and deterministic drop ordering (`dec` before `terminal`).
3. **`vt-engine` Search/Selection Concurrent-Free UAF & Aliasing UB (`crates/vt-engine/src/{selection,lib,images}.rs`)** — `TerminalSearch`/`SelectionGesture` held `Weak` handles allowing `ghostty_search_free` to race `ghostty_terminal_free`; `Terminal::write` risked Stacked/Tree Borrows aliasing; `read_kitty_image` had a cross-lock TOCTOU. Fixed with strong `Arc<Mutex<TerminalInner>>`, raw `*mut TerminalCallbackState`, RAII `EventRefClearGuard`/`KeyEventUtf8ClearGuard`, and `(screen, generation)`-verified `read_kitty_image_for_placement`.

### Data Integrity & Security (4)
4. **Download Cache Poisoning (`crates/rex-proto/src/{data_stream,transfer}.rs`)** — `recv_chunk()` treated `Close(None)` and abrupt TCP EOF as clean `Ok(None)`, causing `download_file` to atomically rename a truncated 0-byte `.part` file into the version-keyed cache and return `Ok(Downloaded)`. Fixed with strict `Close(Some(1000))` / explicit 0-byte EOF enforcement, exact `downloaded == expected_size` validation, `close_abort(1011)` on errors, and RAII `TempFileGuard` cleanup.
5. **Wayland Move Source-File Deletion (`crates/omarex/src/wayland_dnd.rs`)** — `offer.finish()` was called unconditionally even on failed/empty drops, risking source deletion on `DndAction::Move`. Fixed via `reader_finish_decision`: `offer.finish()` is now called only on `Some(payload)` of an accepted offer.
6. **Fail-Open Peer UID Authorization (`crates/tr3x-bridge/src/perform.rs`)** — `authorize_principal` returned `Ok(())` when `principal.kind == "peer"`, `local_uid == Some(uid)`, and `principal.uid == None`. Fixed to fail closed (`AuthorizedPrincipal`) and fail-closed `RexApcAuth` in `vt-engine`.
7. **`RexApcFramer` `ESC ESC \` Parser Bug (`crates/rex-proto/src/data_stream.rs`)** — A second `0x1b` inside `InPayloadEsc` dropped back to `InPayload`, missing the `ESC \` ST terminator and swallowing subsequent VT output. Fixed to stay in `InPayloadEsc`, bound `PrefixMatchLen(NonZeroU8)`, and discard oversized APC payloads through ST cleanly.

### Deadlocks, Hangs & Guaranteed Panics (6)
8. **`GpuShared` Lock-Order Deadlock (`crates/gpu-renderer/src/lib.rs`)** — Public `atlas()` and `images()` mutex guards permitted AB-BA circular wait against `render_into_view_shared`. Replaced with structurally ordered scoped accessors `with_atlas`, `with_images`, and `with_atlas_and_images`.
9. **`BytesDataStream::bridge_io` Ping Backpressure Deadlock & Pre-Cancel Hang (`crates/rex-proto/src/data_stream.rs`)** — Saturated `data_tx` blocked `Pong` replies and `cancel.changed()` never fired when pre-cancelled. Fixed with pre-loop `*cancel.borrow()` check, `reserve_owned()` permit acquisition inside `tokio::select!`, priority `WriterCtrl` lane, and bounded cancel drain.
10. **Mid-Frame Atlas UV Corruption & `OffscreenTarget` Unmap Leak (`crates/gpu-renderer/src/{atlas,context,lib}.rs`)** — Mid-frame mono/color atlas resets corrupted already-emitted glyph UVs; oversized glyphs wiped the atlas every frame; `device.poll`/`get_mapped_range` errors skipped `staging_buffer.unmap()`. Fixed with `PlaneAlloc`, split `AtlasEpoch`, `RawGlyphEpochState::{None, Valid, Stale}`, `AtlasResetRetry`, and RAII `MappedBufferGuard` armed pre-`map_async`.
11. **Guaranteed Panics Eliminated (`crates/ui-chrome/src/viewer.rs`, `crates/omarex/src/bridge/events.rs`, `crates/tr3x-bridge/src/prompts.rs`, `crates/ui-chrome/src/layout.rs`)** — Fixed empty-`cached_row_map` panic in `selection_viewport_rects`, `Instant` subtraction underflow in `events.rs`, `Instant + u64::MAX` overflow in `PromptSession`, and removed all 14 `taffy` `.expect()` calls and both production `unreachable!()` sites.
12. **Stalled Sync & Watchers (`crates/omarex/src/workspace.rs`, `crates/omarchy-theme/src/{watcher,hyprland}.rs`)** — Fixed `SessionViewSync` permanent retry wedge on fetch failure, `ThemeWatcher` startup-swap race & dangling-symlink stall (watch-before-load + diff rearm + bounded retry), and `HyprlandWatcher` missing `configreloaded` during reconnect.
13. **Multi-Window, Host, Media & UI Concurrency Races** — Fixed removed-host resurrection & stale `StreamEnded` clobbering gen-2 streams (`host_manager.rs`), zombie pane resurrection & `LiveVtChunk` out-of-order ahead of `trailing_bytes` (`pane_store.rs`), stale `CloseRequested` killing surviving windows (`app.rs`), `DesktopNotifier` fast-click drop (`notify.rs`), unmuted audio played while muted & paused seek rewind (`media_viewer.rs`), remote-owner resize hijack (`workspace.rs`), overlay focus theft & cross-tab search corruption (`ui-chrome`), and stale remote viewer / `FilePicker` `list_dir` clobbers (`bridge/`).

---

## Formal TLA+ Specification Coverage (22 Specs · 61 Configs)

| Suite | Spec | Distinct States | Generated | Fixed | Current / Mutant Checks | Rust `conform` Test |
|---|---|---:|---:|---|---|---|
| `formal/gpu` | `AtlasFrameEpoch.tla` | 163 | 260 | EXIT 0 | 4/4 fail (EXIT 12) | `gpu-renderer/src/formal_and_prop_tests.rs` |
| `formal/gpu` | `OffscreenReadback.tla` | 14 | 21 | EXIT 0 | 3/3 fail (EXIT 12) | `gpu-renderer/src/formal_and_prop_tests.rs` |
| `formal/gpu` | `GpuSharedLocks.tla` | 107 | 192 | EXIT 0 | 2/2 fail (EXIT 12, 11) | `gpu-renderer/src/formal_and_prop_tests.rs` |
| `formal/gpu` | `SurfaceLifecycle.tla` | 33 | 52 | EXIT 0 | 2/2 fail (EXIT 12) | `gpu-renderer/src/formal_and_prop_tests.rs` |
| `formal/proto` | `ControlReconnect.tla` | 1,778 | 6,758 | EXIT 0 | 2/2 fail (EXIT 12) | `rex-proto/src/formal_tests.rs` |
| `formal/proto` | `DataStreamLifecycle.tla` | 117 | 157 | EXIT 0 | 2/2 fail (EXIT 12) | `rex-proto/src/formal_tests.rs` |
| `formal/proto` | `RexApcFramer.tla` | 78 | 344 | EXIT 0 | 2/2 fail (EXIT 12) | `rex-proto/src/formal_tests.rs` |
| `formal/proto` | `FileTransfer.tla` | 37 | 38 | EXIT 0 | 3/3 fail (EXIT 12) | `rex-proto/src/formal_tests.rs` |
| `formal/proto` | `BytesBridgeIo.tla` | 163 | 439 | EXIT 0 | 3/3 fail (EXIT 12, 13) | `rex-proto/src/formal_tests.rs` |
| `formal/proto` | `PromptAndProxyLifecycle.tla` | 292 | 916 | EXIT 0 | 3/3 fail (EXIT 12) | `tr3x-bridge/src/formal_tests.rs` |
| `formal/proto` | `KeymapEngine.tla` | 18 | 116 | EXIT 0 | 2/2 fail (EXIT 12) | `tr3x-bridge/src/formal_tests.rs` |
| `formal/app` | `HostManagerLifecycle.tla` | 2,227 | 8,528 | EXIT 0 | Current + 4/4 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `PaneLifecycleAndBridge.tla` | 15,029 | 59,087 | EXIT 0 | Current + 4/4 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `MultiWindowApp.tla` | 496 | 4,721 | EXIT 0 | Current + 5/5 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `ThemeWatcher.tla` | 150 | 454 | EXIT 0 | Current (EXIT 13) + 3/3 fail | `omarchy-theme/src/watcher.rs` |
| `formal/app` | `DesktopNotifier.tla` | 43 | 99 | EXIT 0 | Current + 1/1 mutation fail | `omarchy-theme/src/notify.rs` |
| `formal/app` | `WaylandDnd.tla` | 26 | 69 | EXIT 0 | Current + 4/4 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `SessionViewSync.tla` | 86 | 209 | EXIT 0 | Current + 2/2 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `MediaPlaybackConcurrency.tla` | 126 | 348 | EXIT 0 | Current + 2/2 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `MultiClientResizeOwnership.tla` | 20 | 39 | EXIT 0 | Current + 2/2 mutations fail | `omarex/src/formal_conform.rs` |
| `formal/app` | `VtSnapshotRenderLifecycle.tla` | 40 | 89 | EXIT 0 | Current + 5/5 mutations fail | `vt-engine/src/snapshot.rs` |
| `formal/app` | `UiOverlayFocusAndViewer.tla` | 1,280 | 8,001 | EXIT 0 | Current + 4/4 mutations fail | `ui-chrome/tests/conform_ui_overlay.rs` |
| **Total** | **22 specs (5,594 TLA+ LOC)** | **22,323** | **90,937** | **22/22** | **39/39 `.cfg` checks fail** | **22/22 live + negative checks** |

---

## Per-Crate Refactor Summary (99 Explicit FSMs · 423 Tests)

| Crate | Explicit FSMs | Tests (Before → After) | Key New Explicit Types |
|---|---:|---:|---|
| `crates/omarex` | 38 | 131 → **180** (168 unit + 12 visual) | `AppLifecycle`, `HostSlot`, `SessionAttachSlot`, `PaneLifecycle`, `DndOfferState`, `ViewSyncState`, `BlockResizeState`, `PlaybackControl`, `VideoTransport`, `TabMedia`, `WindowContextGuard`, `PointerGesture`, `ModalCompanion`, `NavHistory`, `CopyModeMode`, `TunnelPhase`, `AsyncActionState` |
| `crates/ui-chrome` | 26 | 75 → **102** (75 + 18 conform + 9 prop) | `FocusGuard`, `OverlayFocusStack`, `ActiveBorderAnim`/`SidebarAnim`/`ViewerAnim`/`ModalAnim`/`AnimClock`, `SidebarFilter`, `ViewerPaneState`, `NonEmptyTabs`, `ViewerSearchPhase`, `FilePickerPhase`, `FindBarPhase`, `BoundedScroll`, `QrMatrix`, `LexLineState` |
| `crates/vt-engine` | 10 | 17 → **34** | `DecoderState`, `PendingRenderUpdate<'a>`, `DecstbmParseState`, `RexApcAuth`, `RenderHold`, `GesturePhase`, `SearchPhase`, `MouseEncoderState`, `KittyImageRef` |
| `crates/rex-proto` | 7 | 17 → **32** | `ControlActorState`, `ConnectionStatus`, `TerminalStreamState`, `BytesStreamState`, `DuplexPhase`, `WriterCtrl`, `TempFileGuard`, `PrefixMatchLen`, `ApiPath`, validated wire domain enums |
| `crates/gpu-renderer` | 7 | 15 → **24** | `PlaneAlloc`, `AtlasEpoch`, `RawGlyphEpochState`, `SurfacePresentOutcome`, `StagingBufferState`, `MappedBufferGuard`, `TerminalCacheKey`, `TextRunAccumulator`, `VisibleCursor`, `CursorOverride` |
| `crates/omarchy-theme` | 6 | 13 → **25** | `ThemeWatcherHandle`, `WatcherPhase`, `HyprlandLoopState`, `PendingSlot`, `PendingNotificationRegistry`, `ThemeOrigin` |
| `crates/tr3x-bridge` | 5 | 16 → **26** | `PromptManagerState`, `PromptBody`, `AuthorizedPrincipal`, `ProxyCallTracker`, `KeymapInputState`, `KeymapSyncState`, `WhichKeyTarget`, `ProgramActivity`, `ProgressPct` |
| **Total** | **99** | **284 → 423** | **0 prod panics / unwraps / expects / unreachables** |

---

## Historical Bug-Class Property Tests (12 / 12 Covered)

All 12 bug classes mined from `git log` and regression tests are permanently locked in `proptest` suites running on every `cargo test --workspace`:

1. **Multibyte UTF-8 slicing panics** — `omarchy-theme`, `ui-chrome/tests/proptest_ui_chrome.rs`, `vt-engine`
2. **Short-viewport / high-scale scrollbar `clamp` & `UiDrawList` invariants** — `ui-chrome/tests/proptest_ui_chrome.rs` (`[0..4096]×[0..4096]×[0.5..4.0]`)
3. **ANSI WCAG contrast & SGR-7 single-swap** — `omarchy-theme`, `gpu-renderer/src/formal_and_prop_tests.rs`
4. **VT selection span clamping & dirty-row preservation** — `vt-engine`
5. **Bare modifier keys never snap scrolled viewport** — `omarex/src/property_invariants.rs`
6. **Deep-link URI translation & IPv6 `%25` zone escaping** — `omarex/src/property_invariants.rs`
7. **Secret redaction (tokens, headers, URL fragments, logs)** — `rex-proto/src/formal_tests.rs`, `omarex/src/property_invariants.rs`
8. **Async pending-action & stale-response races** — `omarex/src/property_invariants.rs` + `formal_conform.rs`
9. **Multi-window settings/theme generation sync** — `omarex/src/property_invariants.rs`
10. **Copy-mode shrink clamp, floating/minimize guards & workspace LRU/pinning** — `omarex/src/property_invariants.rs`
11. **Protocol framing (`RexApcFramer` splits, `ESC ESC \`, spoof rejection), filename sanitization & Go `null` arrays** — `rex-proto/src/formal_tests.rs`
12. **TUI box-gutter wrapped file-path stitching, SGR mouse encoder & Kitty `f=100` decode** — `ui-chrome/tests/proptest_ui_chrome.rs`, `vt-engine`

---

## Performance Benchmarks (RTX 4060 Ti · Vulkan · `dev opt-level=1`)

| Benchmark | Workload | Baseline (`7931a4a`) | After Refactor | Change |
|---|---|---:|---:|---:|
| `bench_vt` | Dense `tr3x` ANSI + Unicode box | 455.5 MiB/s | **553.6 MiB/s** | **+21.5%** |
| `bench_vt` | Dense ASCII + SGR | 626.7 MiB/s | **779.8 MiB/s** | **+24.4%** |
| `bench_vt` | Clean skip / full 180×50 / `GHOSTSNP` READY | 0.32 µs / 49.83 µs / 0.180 ms | **0.32 µs / 49.24 µs / 0.181 ms** | Parity |
| `bench_proto` | `RexApcFramer` 256 B / 64 KiB | 697.3 / 1076.9 MiB/s | **708.3 / 1116.1 MiB/s** | **+1.6% / +3.6%** |
| `bench_proto` | `SessionView` 23-win deser / envelope | 21.68 µs / 1.15 µs | **21.71 µs / 1.12 µs** | Parity |
| `bench_frame` | 1920×1080 clean CPU / GPU e2e | 158 µs / 167 µs | **151 µs / 167 µs** | **−4.4% CPU** |
| `bench_frame` | 1920×1080 1-row partial / 50-row full CPU | 162 µs / 349 µs | **154 µs / 349 µs** | **−4.9% / Parity** |
| `bench_frame` | 4-pane + drawer + palette CPU / GPU e2e | 566 µs / 353 µs | **572 µs / 351 µs** | Parity |

---

## Reproducing Everything Locally

```sh
./bin/test                 # cargo fmt --check + clippy -D warnings + 423 tests (incl. 22 everystate conform + 28 proptests)
./bin/build                # optimized release binary (target/release/omarex)
./tests/e2e/run_e2e.sh     # 263/263 opaque-box E2E tests across Tiers 1-4
./bin/install              # build Arch package (pkgbuild/PKGBUILD) and install /usr/bin/omarex
```

See [formal/gpu/README.md](../formal/gpu/README.md), [formal/proto/README.md](../formal/proto/README.md), and [formal/app/README.md](../formal/app/README.md) for direct `npx -y everystate` model-checking commands.
