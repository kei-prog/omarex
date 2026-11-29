------------------------- MODULE DataStreamLifecycle -------------------------
(*
 * Formal model of TerminalDataStream lifecycle (`rex.data.terminal.v1`):
 *   crates/rex-proto/src/data_stream.rs (commit 7931a4a)
 *
 * Action -> Rust code mapping:
 *   ServerSendBytes        -> TerminalDataStream::next_chunk Binary arm (data_stream.rs:636-641)
 *   ServerCloseClean       -> Close(1000) -> DataCloseAction::StreamEnded (data_stream.rs:646-654)
 *   ServerCloseBlockClosed -> Close(4000) -> DataCloseAction::BlockClosed (data_stream.rs:143)
 *   ServerCloseOverflow    -> Close(1013) -> DataCloseAction::ReconnectFreshSnapshot (data_stream.rs:153)
 *   ServerCloseTransient   -> Close(1001 keepalive) / Ping send err / EOF -> Resume (data_stream.rs:144,643,656-665)
 *   CallerPollAfterClose   -> TerminalDataStream::next_chunk called again on closed ws (data_stream.rs:633-667)
 *   ClientStartResume      -> TerminalDataStream::resume (data_stream.rs:672-683)
 *   ClientRecoverOrReopen  -> TerminalDataStream::recover_or_reopen (data_stream.rs:688-727)
 *   ServerHandleResume     -> Rex /api/data RESUME handler (checks DuplicateStream, token, offset)
 *   ServerHandleFreshHello -> Rex /api/data HELLO handler (issues new snapshot + new channel_nonce)
 *   ClientCloseClean       -> TerminalDataStream::close_clean (data_stream.rs:730-737)
 *
 * Run:
 *   npx -y everystate -config DataStreamLifecycle_Current.cfg DataStreamLifecycle.tla
 *   npx -y everystate -config DataStreamLifecycle_Fixed.cfg   DataStreamLifecycle.tla
 *   npx -y everystate -config DataStreamLifecycle_Mutated.cfg DataStreamLifecycle.tla
 *
 * Bounds: MaxBytes = 2, MaxReopens = 2.
 *)

EXTENDS Integers

CONSTANTS
    MaxBytes,                  \* e.g. 2
    MaxReopens,                \* e.g. 2
    FixExplicitClosedState,    \* TRUE: TerminalStreamState::Closed forbids post-close poll/resume
    FixDropOldWsBeforeResume,  \* TRUE: drop old ws on Live -> Disconnected before dialing RESUME
    FixRespectCloseAction,     \* TRUE: skip resume() on 1013 ReconnectFreshSnapshot & validate nonce
    FixVerifyResumeNonce       \* TRUE: reject RESUME WELCOME if channel_nonce changed unexpectedly

VARIABLES
    clientPhase,               \* "Live" | "Disconnected" | "Resuming" | "Reopening" | "Closed"
    lastCloseAction,           \* "None" | "Resume" | "ReconnectFreshSnapshot" | "BlockClosed" | "StreamEnded"
    oldWsStillOpenOnServer,    \* BOOLEAN: server still sees prior TCP/WS socket attached
    serverStreamAlive,         \* BOOLEAN: server block/stream still exists
    serverResumeWindowOk,      \* BOOLEAN: server ring buffer still covers clientBytes
    serverNonce,               \* 1..3
    clientNonce,               \* 1..3
    framerNonce,               \* 1..3 (RexApcFramer.expected_nonce)
    serverBytes,               \* 0..MaxBytes
    clientBytes,               \* 0..MaxBytes
    reopens,                   \* 0..MaxReopens
    \* Violation trackers
    resumedAfterTerminal,      \* BOOLEAN: client tried resume/reopen or got Resume after BlockClosed/StreamEnded
    duplicateStreamRejected,   \* BOOLEAN: valid RESUME rejected with 0x02 DuplicateStream due to lingering old WS
    wastedResumeAfter1013,     \* BOOLEAN: client attempted RESUME despite server 1013 ReconnectFreshSnapshot
    nonceDesynced              \* BOOLEAN: stream is Live with framerNonce # serverNonce

vars == <<
    clientPhase, lastCloseAction, oldWsStillOpenOnServer, serverStreamAlive,
    serverResumeWindowOk, serverNonce, clientNonce, framerNonce, serverBytes,
    clientBytes, reopens, resumedAfterTerminal, duplicateStreamRejected,
    wastedResumeAfter1013, nonceDesynced
>>

TypeOK ==
    /\ clientPhase \in {"Live", "Disconnected", "Resuming", "Reopening", "Closed"}
    /\ lastCloseAction \in {"None", "Resume", "ReconnectFreshSnapshot", "BlockClosed", "StreamEnded"}
    /\ oldWsStillOpenOnServer \in BOOLEAN
    /\ serverStreamAlive \in BOOLEAN
    /\ serverResumeWindowOk \in BOOLEAN
    /\ serverNonce \in 1..3
    /\ clientNonce \in 1..3
    /\ framerNonce \in 1..3
    /\ serverBytes \in 0..MaxBytes
    /\ clientBytes \in 0..MaxBytes
    /\ reopens \in 0..MaxReopens
    /\ resumedAfterTerminal \in BOOLEAN
    /\ duplicateStreamRejected \in BOOLEAN
    /\ wastedResumeAfter1013 \in BOOLEAN
    /\ nonceDesynced \in BOOLEAN

Init ==
    /\ clientPhase = "Live"
    /\ lastCloseAction = "None"
    /\ oldWsStillOpenOnServer = TRUE
    /\ serverStreamAlive = TRUE
    /\ serverResumeWindowOk = TRUE
    /\ serverNonce = 1
    /\ clientNonce = 1
    /\ framerNonce = 1
    /\ serverBytes = 0
    /\ clientBytes = 0
    /\ reopens = 0
    /\ resumedAfterTerminal = FALSE
    /\ duplicateStreamRejected = FALSE
    /\ wastedResumeAfter1013 = FALSE
    /\ nonceDesynced = FALSE

\* Normal data delivery in Live state (data_stream.rs:636-641).
ServerSendBytes ==
    /\ clientPhase = "Live"
    /\ serverStreamAlive
    /\ serverBytes < MaxBytes
    /\ serverBytes' = serverBytes + 1
    /\ clientBytes' = clientBytes + 1
    /\ UNCHANGED <<clientPhase, lastCloseAction, oldWsStillOpenOnServer, serverStreamAlive,
                   serverResumeWindowOk, serverNonce, clientNonce, framerNonce, reopens,
                   resumedAfterTerminal, duplicateStreamRejected, wastedResumeAfter1013,
                   nonceDesynced>>

\* Server closes block permanently (WS 4000 -> DataCloseAction::BlockClosed, data_stream.rs:143).
ServerCloseBlockClosed ==
    /\ clientPhase = "Live"
    /\ serverStreamAlive' = FALSE
    /\ oldWsStillOpenOnServer' = FALSE
    /\ lastCloseAction' = "BlockClosed"
    /\ clientPhase' = IF FixExplicitClosedState THEN "Closed" ELSE "Disconnected"
    /\ UNCHANGED <<serverResumeWindowOk, serverNonce, clientNonce, framerNonce,
                   serverBytes, clientBytes, reopens, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Server ends stream cleanly (WS 1000 -> DataCloseAction::StreamEnded, data_stream.rs:142).
ServerCloseStreamEnded ==
    /\ clientPhase = "Live"
    /\ oldWsStillOpenOnServer' = FALSE
    /\ lastCloseAction' = "StreamEnded"
    /\ clientPhase' = IF FixExplicitClosedState THEN "Closed" ELSE "Disconnected"
    /\ UNCHANGED <<serverStreamAlive, serverResumeWindowOk, serverNonce, clientNonce,
                   framerNonce, serverBytes, clientBytes, reopens, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Server overflows resume ring buffer (WS 1013 -> DataCloseAction::ReconnectFreshSnapshot, data_stream.rs:153).
ServerCloseOverflow ==
    /\ clientPhase = "Live"
    /\ serverStreamAlive
    /\ oldWsStillOpenOnServer' = FALSE
    /\ serverResumeWindowOk' = FALSE
    /\ lastCloseAction' = "ReconnectFreshSnapshot"
    /\ clientPhase' = "Disconnected"
    /\ UNCHANGED <<serverStreamAlive, serverNonce, clientNonce, framerNonce,
                   serverBytes, clientBytes, reopens, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Transient drop (e.g., Ping send error or half-open TCP drop where server may still hold old WS).
\* In Fixed mode, transitioning Live -> Disconnected drops self.ws immediately, closing old socket!
ServerDropTransientHalfOpen ==
    /\ clientPhase = "Live"
    /\ serverStreamAlive
    /\ lastCloseAction' = "Resume"
    /\ clientPhase' = "Disconnected"
    /\ oldWsStillOpenOnServer' = IF FixDropOldWsBeforeResume THEN FALSE ELSE TRUE
    /\ UNCHANGED <<serverStreamAlive, serverResumeWindowOk, serverNonce, clientNonce,
                   framerNonce, serverBytes, clientBytes, reopens, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Server eventually notices old half-open WS timed out (non-deterministic background expiry).
ServerReapOldWs ==
    /\ clientPhase = "Disconnected"
    /\ oldWsStillOpenOnServer
    /\ oldWsStillOpenOnServer' = FALSE
    /\ UNCHANGED <<clientPhase, lastCloseAction, serverStreamAlive, serverResumeWindowOk,
                   serverNonce, clientNonce, framerNonce, serverBytes, clientBytes, reopens,
                   resumedAfterTerminal, duplicateStreamRejected, wastedResumeAfter1013,
                   nonceDesynced>>

\* Calling next_chunk() again after a terminal close (data_stream.rs:633-666).
\* In current code, self.ws is still held; next_message() returns None -> DataCloseAction::Resume!
CallerPollAfterTerminalClose ==
    /\ ~FixExplicitClosedState
    /\ clientPhase = "Disconnected"
    /\ lastCloseAction \in {"BlockClosed", "StreamEnded"}
    /\ lastCloseAction' = "Resume"
    /\ resumedAfterTerminal' = TRUE
    /\ UNCHANGED <<clientPhase, oldWsStillOpenOnServer, serverStreamAlive, serverResumeWindowOk,
                   serverNonce, clientNonce, framerNonce, serverBytes, clientBytes, reopens,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Client initiates recover_or_reopen() (data_stream.rs:688-727).
ClientStartRecovery ==
    /\ clientPhase = "Disconnected"
    /\ reopens < MaxReopens
    /\ IF FixExplicitClosedState /\ lastCloseAction \in {"BlockClosed", "StreamEnded"}
       THEN FALSE
       ELSE IF FixRespectCloseAction /\ lastCloseAction = "ReconnectFreshSnapshot"
            THEN \* Fixed: go straight to fresh ticket + HELLO, skip pointless RESUME!
                 /\ clientPhase' = "Reopening"
                 /\ UNCHANGED <<resumedAfterTerminal, wastedResumeAfter1013>>
            ELSE \* Current code always tries resume() first regardless of close action!
                 /\ clientPhase' = "Resuming"
                 /\ resumedAfterTerminal' =
                        (resumedAfterTerminal \/ lastCloseAction \in {"BlockClosed", "StreamEnded"})
                 /\ wastedResumeAfter1013' =
                        (wastedResumeAfter1013 \/ lastCloseAction = "ReconnectFreshSnapshot")
    /\ UNCHANGED <<lastCloseAction, oldWsStillOpenOnServer, serverStreamAlive, serverResumeWindowOk,
                   serverNonce, clientNonce, framerNonce, serverBytes, clientBytes, reopens,
                   duplicateStreamRejected, nonceDesynced>>

\* Server handles RESUME frame:
\*  - If oldWsStillOpenOnServer = TRUE -> REJECT(0x02 DuplicateStream)!
\*  - If ~serverStreamAlive \/ ~serverResumeWindowOk -> REJECT(0x03 StreamUnavailable)!
\*  - Otherwise -> WELCOME (either preserving serverNonce or buggy server rotating nonce).
ServerHandleResumeDuplicate ==
    /\ clientPhase = "Resuming"
    /\ oldWsStillOpenOnServer
    /\ duplicateStreamRejected' = TRUE
    /\ clientPhase' = "Reopening" \* recover_or_reopen falls back to fresh ticket on ANY Err
    /\ UNCHANGED <<lastCloseAction, oldWsStillOpenOnServer, serverStreamAlive, serverResumeWindowOk,
                   serverNonce, clientNonce, framerNonce, serverBytes, clientBytes, reopens,
                   resumedAfterTerminal, wastedResumeAfter1013, nonceDesynced>>

ServerHandleResumeRejectedUnavailable ==
    /\ clientPhase = "Resuming"
    /\ ~oldWsStillOpenOnServer
    /\ (~serverStreamAlive \/ ~serverResumeWindowOk)
    /\ clientPhase' = IF serverStreamAlive THEN "Reopening" ELSE "Closed"
    /\ UNCHANGED <<lastCloseAction, oldWsStillOpenOnServer, serverStreamAlive, serverResumeWindowOk,
                   serverNonce, clientNonce, framerNonce, serverBytes, clientBytes, reopens,
                   resumedAfterTerminal, duplicateStreamRejected, wastedResumeAfter1013,
                   nonceDesynced>>

ServerHandleResumeOkSameNonce ==
    /\ clientPhase = "Resuming"
    /\ ~oldWsStillOpenOnServer
    /\ serverStreamAlive
    /\ serverResumeWindowOk
    /\ clientPhase' = "Live"
    /\ oldWsStillOpenOnServer' = TRUE
    /\ lastCloseAction' = "None"
    /\ reopens' = reopens + 1
    /\ UNCHANGED <<serverStreamAlive, serverResumeWindowOk, serverNonce, clientNonce,
                   framerNonce, serverBytes, clientBytes, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

\* Edge case: server rotates channel_nonce unexpectedly during RESUME.
\* Current resume() blindly overwrites self.welcome without checking nonce (data_stream.rs:681);
\* Fixed mode detects nonce mismatch and falls back to fresh reopen (which resets RexApcFramer).
ServerHandleResumeOkRotatedNonce ==
    /\ clientPhase = "Resuming"
    /\ ~oldWsStillOpenOnServer
    /\ serverStreamAlive
    /\ serverResumeWindowOk
    /\ serverNonce < 3
    /\ IF FixVerifyResumeNonce
       THEN /\ clientPhase' = "Reopening"
            /\ UNCHANGED <<oldWsStillOpenOnServer, lastCloseAction, serverNonce, clientNonce,
                           reopens, nonceDesynced>>
       ELSE /\ clientPhase' = "Live"
            /\ oldWsStillOpenOnServer' = TRUE
            /\ lastCloseAction' = "None"
            /\ serverNonce' = serverNonce + 1
            /\ clientNonce' = serverNonce + 1
            /\ reopens' = reopens + 1
            /\ nonceDesynced' = (framerNonce # (serverNonce + 1))
    /\ UNCHANGED <<serverStreamAlive, serverResumeWindowOk, framerNonce, serverBytes, clientBytes,
                   resumedAfterTerminal, duplicateStreamRejected, wastedResumeAfter1013>>

\* Server handles fresh data.connect + HELLO (resets snapshot, bytes_received = 0, updates framerNonce).
ServerHandleFreshReopen ==
    /\ clientPhase = "Reopening"
    /\ serverStreamAlive
    /\ serverNonce < 3
    /\ reopens < MaxReopens
    /\ clientPhase' = "Live"
    /\ oldWsStillOpenOnServer' = TRUE
    /\ serverResumeWindowOk' = TRUE
    /\ lastCloseAction' = "None"
    /\ serverNonce' = serverNonce + 1
    /\ clientNonce' = serverNonce + 1
    /\ framerNonce' = serverNonce + 1  \* Caller resets GHOSTSNP + RexApcFramer on ReopenedFreshSnapshot
    /\ serverBytes' = 0
    /\ clientBytes' = 0
    /\ reopens' = reopens + 1
    /\ UNCHANGED <<serverStreamAlive, resumedAfterTerminal, duplicateStreamRejected,
                   wastedResumeAfter1013, nonceDesynced>>

\* Client explicitly calls close_clean() (WS 1000, data_stream.rs:730-737).
ClientCloseClean ==
    /\ clientPhase = "Live"
    /\ oldWsStillOpenOnServer' = FALSE
    /\ lastCloseAction' = "StreamEnded"
    /\ clientPhase' = IF FixExplicitClosedState THEN "Closed" ELSE "Disconnected"
    /\ UNCHANGED <<serverStreamAlive, serverResumeWindowOk, serverNonce, clientNonce,
                   framerNonce, serverBytes, clientBytes, reopens, resumedAfterTerminal,
                   duplicateStreamRejected, wastedResumeAfter1013, nonceDesynced>>

Next ==
    \/ ServerSendBytes
    \/ ServerCloseBlockClosed
    \/ ServerCloseStreamEnded
    \/ ServerCloseOverflow
    \/ ServerDropTransientHalfOpen
    \/ ServerReapOldWs
    \/ CallerPollAfterTerminalClose
    \/ ClientStartRecovery
    \/ ServerHandleResumeDuplicate
    \/ ServerHandleResumeRejectedUnavailable
    \/ ServerHandleResumeOkSameNonce
    \/ ServerHandleResumeOkRotatedNonce
    \/ ServerHandleFreshReopen
    \/ ClientCloseClean

\* ==================== SAFETY INVARIANTS ====================

TerminalCloseIsPermanent == ~resumedAfterTerminal
NoDuplicateStreamOnResume == ~duplicateStreamRejected
NoWastedResumeOnOverflow == ~wastedResumeAfter1013
FramerNonceAlwaysSynced == (clientPhase = "Live") => (framerNonce = serverNonce /\ ~nonceDesynced)
BytesOffsetExactWhenLive == (clientPhase = "Live") => (clientBytes = serverBytes)

\* ==================== LIVENESS ====================

Fairness ==
    /\ WF_vars(ServerHandleResumeOkSameNonce)
    /\ WF_vars(ServerHandleResumeRejectedUnavailable)
    /\ WF_vars(ServerHandleFreshReopen)

Spec == Init /\ [][Next]_vars /\ Fairness

EventuallyLeavesRecovering ==
    (clientPhase \in {"Resuming", "Reopening"} /\ reopens < MaxReopens /\ serverNonce < 3)
        ~> (clientPhase \in {"Live", "Closed"})

=============================================================================
