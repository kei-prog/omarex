# Protocol & Bridge Formal Verification Suite (`everystate`)

Formally model-checked TLA+ specifications covering `crates/rex-proto/` and `crates/tr3x-bridge/`.

- **Baseline audited**: commit `7931a4a`
- **Model checker**: `everystate 0.4.1` (`npx -y everystate`)

## Running All Checks

```sh
cd formal/proto

# Verify every fixed explicit-FSM spec (all 7 must exit 0):
for spec in \
  ControlReconnect \
  DataStreamLifecycle \
  RexApcFramer \
  FileTransfer \
  BytesBridgeIo \
  PromptAndProxyLifecycle \
  KeymapEngine; do
  npx -y everystate -workers auto -config "${spec}_Fixed.cfg" "${spec}.tla" || exit 1
done

# Reproduce pre-refactor bugs & verify negative mutations (all 17 must exit 12 or 13):
for cfg in *_Current.cfg *_Mutated.cfg FileTransfer_CachePoison.cfg BytesBridgeIo_PingDeadlock.cfg PromptAndProxyLifecycle_DoubleReply.cfg; do
  spec="${cfg%%_*}.tla"
  npx -y everystate -workers auto -config "$cfg" "$spec"
  echo "$cfg exit=$?"
done
```

## Spec Summary

| Spec | Crates / Files | Fixed States (Distinct / Gen / Depth) | Pre-Refactor Counterexample(s) | Mutation / Bug Configs |
|---|---|---:|---|---|
| `ControlReconnect.tla` | `rex-proto/src/control.rs` | 1,778 / 6,758 / 17 (EXIT 0, +2 liveness) | `NoStaleOrCancelledRpcSent` (EXIT 12, 4 steps) | `Current`, `Mutated` (`FreshSessionViewsNotDropped`) |
| `DataStreamLifecycle.tla` | `rex-proto/src/data_stream.rs` | 117 / 157 / 10 (EXIT 0, +liveness) | `TerminalCloseIsPermanent` (EXIT 12, 3 steps) | `Current`, `Mutated` (`NoDuplicateStreamOnResume`) |
| `RexApcFramer.tla` | `rex-proto/src/data_stream.rs` | 78 / 344 / 9 (EXIT 0) | `FramerSyncedWithStTerminator` (`ESC ESC \`, EXIT 12, 7 steps) | `Current`, `Mutated` (`SpoofedApcNeverEmitted`) |
| `FileTransfer.tla` | `rex-proto/src/{data_stream,transfer}.rs` | 37 / 38 / 8 (EXIT 0) | `NoOrphanTempFileOnTerminal` & `CacheNeverCorrupted` (EXIT 12) | `Current`, `CachePoison`, `Mutated` |
| `BytesBridgeIo.tla` | `rex-proto/src/data_stream.rs` | 163 / 439 / 8 (EXIT 0, +liveness) | `NoSilentErrorSwallow` & `NoPingBackpressureDeadlock` (EXIT 12) | `Current`, `PingDeadlock`, `Mutated` (EXIT 13 pre-cancel hang) |
| `PromptAndProxyLifecycle.tla` | `tr3x-bridge/src/{prompts,perform}.rs` | 292 / 916 / 9 (EXIT 0, +liveness) | `ExpiredPromptNeverBlocksNewPrompt` & `AtMostOneReplyPerPrompt` (EXIT 12) | `Current`, `DoubleReply`, `Mutated` (`ProxyReplyAtMostOnce`) |
| `KeymapEngine.tla` | `tr3x-bridge/src/keymap.rs` | 18 / 116 / 4 (EXIT 0) | `HashAndGenerationConsistent` (EXIT 12, 2 steps) | `Current`, `Mutated` (`ActiveModesExistInRegistry`) |

## Rust Conformance Tests (`everystate conform`)

All 7 specs are mechanically checked against live Rust execution traces (with paired negative exit-20 rejection checks) inside `cargo test`:
- `crates/rex-proto/src/formal_tests.rs` (5 specs)
- `crates/tr3x-bridge/src/formal_tests.rs` (2 specs)
