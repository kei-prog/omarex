---------------------------- MODULE KeymapEngine ----------------------------
(*
 * Formal model of KeymapEngine mode stack, pending sequence, and server hot-reload:
 *   crates/tr3x-bridge/src/keymap.rs:495-866 (commit 7931a4a)
 *   crates/tr3x-bridge/src/proto_bridge.rs:151-174
 *
 * Action -> Rust code mapping:
 *   EnterMode               -> KeymapEngine::enter_mode (keymap.rs:642-647)
 *   ExitMode                -> KeymapEngine::exit_mode / Escape (keymap.rs:650-653, 669-671)
 *   ExitAllModes            -> KeymapEngine::exit_all_modes (keymap.rs:656-659)
 *   StartPendingSeq         -> KeymapEngine::match_in_scope has_longer_prefix (keymap.rs:767-774)
 *   CancelOrFinishSeq       -> KeymapEngine::resolve_key Escape / complete (keymap.rs:664-765)
 *   ApplyServerKeymapReload -> KeymapEngine::apply_server_keymap (keymap.rs:583-610)
 *
 * Run:
 *   npx -y everystate -config KeymapEngine_Current.cfg KeymapEngine.tla
 *   npx -y everystate -config KeymapEngine_Fixed.cfg   KeymapEngine.tla
 *   npx -y everystate -config KeymapEngine_Mutated.cfg KeymapEngine.tla
 *
 * Bounds: Modes = {"resize", "triage"}, MaxStackLen = 3, MaxGen = 2.
 *)

EXTENDS Integers, Sequences

CONSTANTS
    FixPruneModesOnReload,   \* TRUE: prune deleted modes & clear pending_sequence on apply_server_keymap
    FixDedupeModePush,       \* TRUE: enter_mode does not stack duplicate copies of an already-active mode
    FixSyncHashWithGen       \* TRUE: KeymapSyncState updates hash & generation atomically (clears stale hash on empty)

AllModes == {"resize", "triage"}

VARIABLES
    registeredModes,         \* subset of AllModes currently defined by server keymap
    modeStack,               \* sequence of mode names (Len <= 3)
    pendingSeq,              \* "None" | "GlobalPrefix" | "ModePrefix"
    hasGlobalSeq,            \* BOOLEAN: current keymap defines a global multi-key sequence
    hasModeSeq,              \* BOOLEAN: current keymap defines a mode multi-key sequence
    syncGen,                 \* 0..2
    syncHash,                \* "None" | "h1" | "h2"
    hashStaleMismatch        \* BOOLEAN: syncGen advanced with empty hash while retaining old server's hash

vars == <<
    registeredModes, modeStack, pendingSeq, hasGlobalSeq, hasModeSeq,
    syncGen, syncHash, hashStaleMismatch
>>

\* Helper: filter sequence keeping elements in set S
RECURSIVE FilterSeq(_, _)
FilterSeq(seq, S) ==
    IF seq = <<>> THEN <<>>
    ELSE IF Head(seq) \in S
         THEN <<Head(seq)>> \o FilterSeq(Tail(seq), S)
         ELSE FilterSeq(Tail(seq), S)

\* Helper: check if value x occurs in sequence seq
InSeq(seq, x) == \E i \in 1..Len(seq) : seq[i] = x

TypeOK ==
    /\ registeredModes \subseteq AllModes
    /\ Len(modeStack) \in 0..3
    /\ \A i \in 1..Len(modeStack) : modeStack[i] \in AllModes
    /\ pendingSeq \in {"None", "GlobalPrefix", "ModePrefix"}
    /\ hasGlobalSeq \in BOOLEAN
    /\ hasModeSeq \in BOOLEAN
    /\ syncGen \in 0..2
    /\ syncHash \in {"None", "h1", "h2"}
    /\ hashStaleMismatch \in BOOLEAN

Init ==
    /\ registeredModes = {"resize", "triage"}
    /\ modeStack = <<>>
    /\ pendingSeq = "None"
    /\ hasGlobalSeq = TRUE
    /\ hasModeSeq = TRUE
    /\ syncGen = 1
    /\ syncHash = "h1"
    /\ hashStaleMismatch = FALSE

\* KeymapEngine::enter_mode(m) (keymap.rs:642-647).
\* BUG IN CURRENT CODE: blindly pushes `m` onto `mode_stack`, allowing ["resize", "resize"]!
EnterMode(m) ==
    /\ m \in registeredModes
    /\ Len(modeStack) < 3
    /\ pendingSeq' = "None"
    /\ IF FixDedupeModePush /\ InSeq(modeStack, m)
       THEN \* Promote/no-op: keep single instance of m on stack
            /\ modeStack' = FilterSeq(modeStack, AllModes \ {m}) \o <<m>>
       ELSE /\ modeStack' = Append(modeStack, m)
    /\ UNCHANGED <<registeredModes, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

\* KeymapEngine::exit_mode() (keymap.rs:650-653).
ExitMode ==
    /\ Len(modeStack) > 0
    /\ modeStack' = SubSeq(modeStack, 1, Len(modeStack) - 1)
    /\ pendingSeq' = "None"
    /\ UNCHANGED <<registeredModes, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

\* KeymapEngine::exit_all_modes() (keymap.rs:656-659).
ExitAllModes ==
    /\ (Len(modeStack) > 0 \/ pendingSeq # "None")
    /\ modeStack' = <<>>
    /\ pendingSeq' = "None"
    /\ UNCHANGED <<registeredModes, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

\* KeymapEngine::resolve_key starts a multi-key sequence (keymap.rs:767-774).
StartGlobalSeq ==
    /\ pendingSeq = "None"
    /\ hasGlobalSeq
    /\ pendingSeq' = "GlobalPrefix"
    /\ UNCHANGED <<registeredModes, modeStack, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

StartModeSeq ==
    /\ pendingSeq = "None"
    /\ Len(modeStack) > 0
    /\ hasModeSeq
    /\ pendingSeq' = "ModePrefix"
    /\ UNCHANGED <<registeredModes, modeStack, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

\* Sequence completes or Escape cancels it (keymap.rs:665-668, 731).
CompleteOrCancelSeq ==
    /\ pendingSeq # "None"
    /\ pendingSeq' = "None"
    /\ UNCHANGED <<registeredModes, modeStack, hasGlobalSeq, hasModeSeq, syncGen, syncHash, hashStaleMismatch>>

\* Server sends keymap_changed -> client calls apply_server_keymap (keymap.rs:583-610).
\* Reload removes `"resize"` mode and removes sequence bindings; may have empty hash `""` with gen 2!
ApplyServerKeymapReload(emptyHash) ==
    /\ syncGen = 1
    /\ syncGen' = 2
    /\ registeredModes' = {"triage"}     \* "resize" removed from init.lua!
    /\ hasGlobalSeq' = FALSE             \* global sequence removed!
    /\ hasModeSeq' = FALSE               \* mode sequence removed!
    /\ IF FixPruneModesOnReload
       THEN /\ modeStack' = FilterSeq(modeStack, {"triage"})
            /\ pendingSeq' = "None"
       ELSE /\ UNCHANGED <<modeStack, pendingSeq>>
    /\ IF emptyHash
       THEN IF FixSyncHashWithGen
            THEN /\ syncHash' = "None"
                 /\ UNCHANGED hashStaleMismatch
            ELSE \* BUG at keymap.rs:605-608: empty hash does NOT overwrite old last_config_hash!
                 /\ UNCHANGED syncHash
                 /\ hashStaleMismatch' = (syncHash # "None")
       ELSE /\ syncHash' = "h2"
            /\ UNCHANGED hashStaleMismatch

Next ==
    \/ \E m \in AllModes : EnterMode(m)
    \/ ExitMode
    \/ ExitAllModes
    \/ StartGlobalSeq
    \/ StartModeSeq
    \/ CompleteOrCancelSeq
    \/ \E emptyHash \in {FALSE, TRUE} : ApplyServerKeymapReload(emptyHash)

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

\* Promise 1: Every active mode on mode_stack exists in the current server mode registry.
ActiveModesExistInRegistry ==
    \A i \in 1..Len(modeStack) : modeStack[i] \in registeredModes

\* Promise 2: Entering an active mode never creates duplicate stack entries (1 Esc exits a mode).
NoDuplicateModeInStack ==
    \A i, j \in 1..Len(modeStack) : (i # j) => (modeStack[i] # modeStack[j])

\* Promise 3: Pending sequence buffer always corresponds to an active binding in the current keymap.
PendingSeqMatchesCurrentBindings ==
    /\ (pendingSeq = "GlobalPrefix") => hasGlobalSeq
    /\ (pendingSeq = "ModePrefix") => (hasModeSeq /\ Len(modeStack) > 0)

\* Promise 4: last_config_hash and last_generation are never desynced across reloads.
HashAndGenerationConsistent == ~hashStaleMismatch

=============================================================================
