---------------------------- MODULE RexApcFramer ----------------------------
(*
 * Formal model of RexApcFramer (`ESC _ rex1;<channel_nonce>;<json> ESC \`):
 *   crates/rex-proto/src/data_stream.rs:352-522 (commit 7931a4a)
 *
 * Models byte-by-byte streaming ingestion across arbitrary chunk splits, including:
 * - Normal VT text
 * - Kitty Graphics APC (`ESC _ G ... ESC \`)
 * - Valid nonce-authenticated `rex1;` APC
 * - Spoofed nonce `rex1;` APC
 * - Payload containing `ESC` immediately before `ESC \` (`... 0x1b 0x1b 0x5c`)!
 *
 * Action -> Rust code mapping:
 *   FeedToken   -> RexApcFramer::feed loop (data_stream.rs:396-487)
 *   FinishEof   -> RexApcFramer::finish (data_stream.rs:490-499)
 *
 * Run:
 *   npx -y everystate -config RexApcFramer_Current.cfg RexApcFramer.tla
 *   npx -y everystate -config RexApcFramer_Fixed.cfg   RexApcFramer.tla
 *   npx -y everystate -config RexApcFramer_Mutated.cfg RexApcFramer.tla
 *
 * Bounds: Streams of symbolic tokens up to MaxSteps = 8 (covering all critical
 *         prefix/escape/kitty/spoof interleavings exhaustively).
 *)

EXTENDS Integers, Sequences

CONSTANTS
    MaxSteps,          \* e.g. 8
    FixEscEscStay,     \* TRUE: in InPayloadEsc on 0x1b, push 0x1b and STAY in InPayloadEsc
    MutateSkipNonceCheck \* TRUE: mutation check ("See it fail") that omits nonce check

(*
 * Symbolic token stream alphabet:
 *   "TXT"    = ordinary VT byte (not ESC, not '_', not 'G', not '\\')
 *   "ESC"    = 0x1b
 *   "UND"    = '_' (byte 1 of "\x1b_rex1;")
 *   "REX1"   = remaining prefix "rex1;" (abstracts matched=2..7 -> InPayload)
 *   "G"      = 'G' (Kitty Graphics APC start after "ESC" "UND")
 *   "VALID"  = authenticated nonce + valid JSON payload inside APC
 *   "SPOOF"  = wrong nonce payload inside APC
 *   "BSLASH" = '\\' (0x5c, completes ST = ESC \)
 *)
Tokens == {"TXT", "ESC", "UND", "REX1", "G", "VALID", "SPOOF", "BSLASH"}

VARIABLES
    framerState,       \* "Ground" | "MatchingPrefix" | "InPayload" | "InPayloadEsc" | "Finished"
    prefixLen,         \* 0..2 (1 = matched ESC, 2 = matched ESC _)
    payloadKind,       \* "None" | "Valid" | "Spoof" | "Malformed"
    \* Reference oracle tracking whether we are logically inside a rex1 APC (where ESC \ ALWAYS ends it!)
    oracleInApc,       \* BOOLEAN
    oracleSawEsc,      \* BOOLEAN (immediately previous byte inside APC was ESC)
    oracleJustClosed,  \* BOOLEAN (oracle just closed an APC on ST = ESC \)
    steps,             \* 0..MaxSteps
    \* Violation trackers
    emittedSpoof,      \* BOOLEAN: spoofed APC emitted as FramedChunk::Control
    kittyLost,         \* BOOLEAN: Kitty Graphics 'G' after ESC _ was NOT flushed to VT
    vtSwallowedAfterSt \* BOOLEAN: byte arrived after logical ST (`ESC \`) while framer stayed stuck in InPayload!

vars == <<
    framerState, prefixLen, payloadKind, oracleInApc, oracleSawEsc,
    oracleJustClosed, steps, emittedSpoof, kittyLost, vtSwallowedAfterSt
>>

TypeOK ==
    /\ framerState \in {"Ground", "MatchingPrefix", "InPayload", "InPayloadEsc", "Finished"}
    /\ prefixLen \in 0..2
    /\ payloadKind \in {"None", "Valid", "Spoof", "Malformed"}
    /\ oracleInApc \in BOOLEAN
    /\ oracleSawEsc \in BOOLEAN
    /\ oracleJustClosed \in BOOLEAN
    /\ steps \in 0..MaxSteps
    /\ emittedSpoof \in BOOLEAN
    /\ kittyLost \in BOOLEAN
    /\ vtSwallowedAfterSt \in BOOLEAN

Init ==
    /\ framerState = "Ground"
    /\ prefixLen = 0
    /\ payloadKind = "None"
    /\ oracleInApc = FALSE
    /\ oracleSawEsc = FALSE
    /\ oracleJustClosed = FALSE
    /\ steps = 0
    /\ emittedSpoof = FALSE
    /\ kittyLost = FALSE
    /\ vtSwallowedAfterSt = FALSE

\* Helper: advance the ground-truth ST (`ESC \`) oracle when inside an APC.
OracleNextInApc(tok) ==
    IF oracleInApc THEN
        IF oracleSawEsc /\ tok = "BSLASH" THEN FALSE
        ELSE TRUE
    ELSE IF framerState = "MatchingPrefix" /\ prefixLen = 2 /\ tok = "REX1" THEN
        TRUE
    ELSE
        FALSE

OracleNextSawEsc(tok) ==
    IF oracleInApc THEN
        IF oracleSawEsc /\ tok = "BSLASH" THEN FALSE
        ELSE (tok = "ESC")
    ELSE FALSE

OracleNextJustClosed(tok) ==
    oracleInApc /\ oracleSawEsc /\ tok = "BSLASH"

\* Feed one symbolic token into RexApcFramer::feed (data_stream.rs:401-481).
FeedToken(tok) ==
    /\ framerState # "Finished"
    /\ steps < MaxSteps
    /\ steps' = steps + 1
    /\ oracleInApc' = OracleNextInApc(tok)
    /\ oracleSawEsc' = OracleNextSawEsc(tok)
    /\ oracleJustClosed' = OracleNextJustClosed(tok)
    /\ CASE framerState = "Ground" ->
            IF tok = "ESC" THEN
                /\ framerState' = "MatchingPrefix"
                /\ prefixLen' = 1
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE
                /\ UNCHANGED <<framerState, prefixLen, payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
       [] framerState = "MatchingPrefix" /\ prefixLen = 1 ->
            IF tok = "UND" THEN
                /\ framerState' = "MatchingPrefix"
                /\ prefixLen' = 2
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE IF tok = "ESC" THEN
                \* Flush previous ESC to VT, re-process new ESC -> MatchingPrefix(1)
                /\ framerState' = "MatchingPrefix"
                /\ prefixLen' = 1
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE
                /\ framerState' = "Ground"
                /\ prefixLen' = 0
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
       [] framerState = "MatchingPrefix" /\ prefixLen = 2 ->
            IF tok = "REX1" THEN
                /\ framerState' = "InPayload"
                /\ prefixLen' = 0
                /\ payloadKind' = "Malformed"
                /\ UNCHANGED <<emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE IF tok = "G" THEN
                \* Kitty Graphics `ESC _ G`: flushes `ESC _` and emits `G` as VtBytes (Ground).
                /\ framerState' = "Ground"
                /\ prefixLen' = 0
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE IF tok = "ESC" THEN
                /\ framerState' = "MatchingPrefix"
                /\ prefixLen' = 1
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
            ELSE
                /\ framerState' = "Ground"
                /\ prefixLen' = 0
                /\ UNCHANGED <<payloadKind, emittedSpoof, kittyLost, vtSwallowedAfterSt>>
       [] framerState = "InPayload" ->
            \* If oracle already saw ST (`ESC \`) on a prior step, we are STILL stuck in InPayload
            \* and just swallowed post-APC VT text!
            /\ vtSwallowedAfterSt' = (vtSwallowedAfterSt \/ (~oracleInApc /\ tok = "TXT"))
            /\ IF tok = "ESC" THEN
                   /\ framerState' = "InPayloadEsc"
                   /\ UNCHANGED <<prefixLen, payloadKind, emittedSpoof, kittyLost>>
               ELSE IF tok = "VALID" THEN
                   /\ payloadKind' = IF payloadKind = "Malformed" THEN "Valid" ELSE payloadKind
                   /\ UNCHANGED <<framerState, prefixLen, emittedSpoof, kittyLost>>
               ELSE IF tok = "SPOOF" THEN
                   /\ payloadKind' = "Spoof"
                   /\ UNCHANGED <<framerState, prefixLen, emittedSpoof, kittyLost>>
               ELSE
                   /\ UNCHANGED <<framerState, prefixLen, payloadKind, emittedSpoof, kittyLost>>
       [] framerState = "InPayloadEsc" ->
            /\ vtSwallowedAfterSt' = (vtSwallowedAfterSt \/ (~oracleInApc /\ tok = "TXT"))
            /\ IF tok = "BSLASH" THEN
                   \* Complete ST (`ESC \`) reached -> verify_and_parse (data_stream.rs:463-469)
                   /\ framerState' = "Ground"
                   /\ prefixLen' = 0
                   /\ emittedSpoof' = (emittedSpoof \/ (MutateSkipNonceCheck /\ payloadKind = "Spoof"))
                   /\ payloadKind' = "None"
                   /\ UNCHANGED kittyLost
               ELSE IF tok = "ESC" THEN
                   \* BUG AT data_stream.rs:470-474:
                   \* Current code pushes [0x1b, 0x1b] and returns to InPayload!
                   \* Fixed code pushes [0x1b] and STAYS in InPayloadEsc!
                   /\ framerState' = IF FixEscEscStay THEN "InPayloadEsc" ELSE "InPayload"
                   /\ UNCHANGED <<prefixLen, payloadKind, emittedSpoof, kittyLost>>
               ELSE
                   /\ framerState' = "InPayload"
                   /\ UNCHANGED <<prefixLen, payloadKind, emittedSpoof, kittyLost>>

\* RexApcFramer::finish (data_stream.rs:490-499).
FinishEof ==
    /\ framerState # "Finished"
    /\ framerState' = "Finished"
    /\ prefixLen' = 0
    /\ oracleJustClosed' = FALSE
    /\ UNCHANGED <<payloadKind, oracleInApc, oracleSawEsc, steps,
                   emittedSpoof, kittyLost, vtSwallowedAfterSt>>

Next ==
    \/ \E tok \in Tokens : FeedToken(tok)
    \/ FinishEof

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

PrefixIdxInBounds ==
    (framerState = "MatchingPrefix") => (prefixLen \in 1..2)

SpoofedApcNeverEmitted == ~emittedSpoof

KittyGraphicsPreserved == ~kittyLost

\* An APC containing `... ESC ESC \` terminates at `ESC \` and NEVER swallows subsequent VT bytes!
EscEscBackslashNeverSwallowsVt == ~vtSwallowedAfterSt

\* Whenever the oracle closed an APC with `ESC \`, the framer must have returned to Ground!
FramerSyncedWithStTerminator == oracleJustClosed => (framerState = "Ground")

=============================================================================
