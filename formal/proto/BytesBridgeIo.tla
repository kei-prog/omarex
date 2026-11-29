---------------------------- MODULE BytesBridgeIo ----------------------------
(*
 * Formal model of BytesDataStream::bridge_io full-duplex relay:
 *   crates/rex-proto/src/data_stream.rs:890-1009 (commit 7931a4a)
 *
 * Action -> Rust code mapping:
 *   LocalReadData        -> io_read.read(&mut buf) Ok(n) -> tx.send(Binary) (data_stream.rs:941-955)
 *   LocalReadEof         -> io_read.read(&mut buf) Ok(0) -> local_eof=true, tx.send(empty) (data_stream.rs:943-948)
 *   WsRecvData           -> ws_stream.next_message() Binary(non-empty) -> io_write.write_all (data_stream.rs:964-971)
 *   WsRecvHalfClose      -> ws_stream.next_message() Binary(empty) -> server_eof=true, io_write.shutdown (data_stream.rs:965-967)
 *   WsRecvPing           -> ws_stream.next_message() Ping -> tx.send(Pong) (data_stream.rs:973-975)
 *   WsRecvCloseClean     -> ws_stream.next_message() Close(Some(1000)) (data_stream.rs:977-990)
 *   WsRecvAbruptClose    -> ws_stream.next_message() Close(None) or None EOF (data_stream.rs:977-990, 997-1000)
 *   WriterDrainMsg       -> writer_task rx.recv() -> ws_sink.send_message (data_stream.rs:904-911)
 *   WriterFail           -> writer_task ws_sink.send_message returns Err (data_stream.rs:906-908)
 *   TriggerCancel        -> watch::Sender::send(true)
 *   HandleCancel         -> cancel.changed() arm (data_stream.rs:930-940)
 *   BothEofExit          -> if local_eof && server_eof -> Close(1000) & break (data_stream.rs:919-927)
 *
 * Run:
 *   npx -y everystate -config BytesBridgeIo_Current.cfg BytesBridgeIo.tla
 *   npx -y everystate -config BytesBridgeIo_Fixed.cfg   BytesBridgeIo.tla
 *   npx -y everystate -config BytesBridgeIo_Mutated.cfg BytesBridgeIo.tla
 *
 * Bounds: TxCap = 2 (models bounded mpsc::channel(64)).
 *)

EXTENDS Integers

CONSTANTS
    TxCap,                     \* Bounded mpsc channel capacity, e.g. 2
    FixCheckPreCancel,         \* TRUE: check *cancel.borrow() before loop entry
    FixPongPriorityChannel,    \* TRUE: Pong never blocks main select! on full data tx channel
    FixGuardWriteAfterEof,     \* TRUE: never call io_write.write_all after server_eof shutdown
    FixStrictCloseOutcome      \* TRUE: abrupt WS EOF/Close(None) or writer error => outcome = "Err"

VARIABLES
    loopState,                 \* "PreLoop" | "Running" | "BlockedSendingPong" | "Exited"
    localEof,                  \* BOOLEAN
    serverEof,                 \* BOOLEAN
    ioWriteShutdown,           \* BOOLEAN
    txLen,                     \* 0..TxCap (data messages queued in bounded mpsc)
    writerState,               \* "Running" | "StalledNeedPong" | "Failed" | "Closed"
    cancelVal,                 \* BOOLEAN (current value of watch channel)
    cancelChangedPending,      \* BOOLEAN (whether cancel.changed() will fire)
    outcome,                   \* "Pending" | "Ok" | "Err"
    exitedCleanByCancel,       \* BOOLEAN
    \* Violation trackers
    wroteAfterShutdown,        \* BOOLEAN: io_write.write_all attempted after io_write.shutdown()
    silentlySwallowedErr       \* BOOLEAN: exited with outcome="Ok" despite abrupt drop or writer err

vars == <<
    loopState, localEof, serverEof, ioWriteShutdown, txLen, writerState,
    cancelVal, cancelChangedPending, outcome, exitedCleanByCancel,
    wroteAfterShutdown, silentlySwallowedErr
>>

TypeOK ==
    /\ loopState \in {"PreLoop", "Running", "BlockedSendingPong", "Exited"}
    /\ localEof \in BOOLEAN
    /\ serverEof \in BOOLEAN
    /\ ioWriteShutdown \in BOOLEAN
    /\ txLen \in 0..TxCap
    /\ writerState \in {"Running", "StalledNeedPong", "Failed", "Closed"}
    /\ cancelVal \in BOOLEAN
    /\ cancelChangedPending \in BOOLEAN
    /\ outcome \in {"Pending", "Ok", "Err"}
    /\ exitedCleanByCancel \in BOOLEAN
    /\ wroteAfterShutdown \in BOOLEAN
    /\ silentlySwallowedErr \in BOOLEAN

\* Allows starting with cancel already true (pre-cancelled watch receiver!) OR false.
Init ==
    /\ loopState = "PreLoop"
    /\ localEof = FALSE
    /\ serverEof = FALSE
    /\ ioWriteShutdown = FALSE
    /\ txLen = 0
    /\ writerState = "Running"
    /\ cancelVal \in {FALSE, TRUE}
    /\ cancelChangedPending = FALSE   \* Existing value before loop was already marked seen!
    /\ outcome = "Pending"
    /\ exitedCleanByCancel = FALSE
    /\ wroteAfterShutdown = FALSE
    /\ silentlySwallowedErr = FALSE

\* Entering the loop in bridge_io (data_stream.rs:918).
\* BUG IN CURRENT CODE: never checks *cancel.borrow() before loop!
EnterLoop ==
    /\ loopState = "PreLoop"
    /\ IF FixCheckPreCancel /\ cancelVal
       THEN /\ loopState' = "Exited"
            /\ outcome' = "Ok"
            /\ exitedCleanByCancel' = TRUE
            /\ writerState' = "Closed"
       ELSE /\ loopState' = "Running"
            /\ UNCHANGED <<outcome, exitedCleanByCancel, writerState>>
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, txLen, cancelVal,
                   cancelChangedPending, wroteAfterShutdown, silentlySwallowedErr>>

\* External caller signals cancellation via watch::Sender::send(true).
TriggerCancel ==
    /\ ~cancelVal
    /\ loopState # "Exited"
    /\ cancelVal' = TRUE
    /\ cancelChangedPending' = TRUE
    /\ UNCHANGED <<loopState, localEof, serverEof, ioWriteShutdown, txLen, writerState,
                   outcome, exitedCleanByCancel, wroteAfterShutdown, silentlySwallowedErr>>

\* select! arm: changed = cancel.changed() (data_stream.rs:930-940).
HandleCancel ==
    /\ loopState = "Running"
    /\ cancelChangedPending
    /\ cancelVal
    /\ loopState' = "Exited"
    /\ cancelChangedPending' = FALSE
    /\ outcome' = "Ok"
    /\ exitedCleanByCancel' = TRUE
    /\ writerState' = "Closed"
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, txLen, cancelVal,
                   wroteAfterShutdown, silentlySwallowedErr>>

\* Both local_eof && server_eof -> send Close(1000) & exit (data_stream.rs:919-927).
BothEofExit ==
    /\ loopState = "Running"
    /\ localEof
    /\ serverEof
    /\ loopState' = "Exited"
    /\ IF FixStrictCloseOutcome /\ writerState = "Failed"
       THEN /\ outcome' = "Err"
            /\ UNCHANGED silentlySwallowedErr
       ELSE /\ outcome' = "Ok"
            /\ silentlySwallowedErr' = (silentlySwallowedErr \/ writerState = "Failed")
    /\ writerState' = "Closed"
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, txLen, cancelVal,
                   cancelChangedPending, exitedCleanByCancel, wroteAfterShutdown>>

\* Local stream yields data chunk -> enqueue to tx (data_stream.rs:949-955).
LocalReadData ==
    /\ loopState = "Running"
    /\ ~localEof
    /\ ~(localEof /\ serverEof)
    /\ IF writerState = "Failed"
       THEN /\ loopState' = "Exited"
            /\ outcome' = "Err"
            /\ UNCHANGED txLen
       ELSE /\ txLen < TxCap
            /\ txLen' = txLen + 1
            /\ UNCHANGED <<loopState, outcome>>
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, writerState, cancelVal,
                   cancelChangedPending, exitedCleanByCancel, wroteAfterShutdown,
                   silentlySwallowedErr>>

\* Local stream yields Ok(0) EOF -> local_eof = true, send empty binary frame (data_stream.rs:943-948).
\* BUG IN CURRENT CODE: if tx.send fails (writerState = Failed), breaks with outcome = Ok!
LocalReadEof ==
    /\ loopState = "Running"
    /\ ~localEof
    /\ localEof' = TRUE
    /\ IF writerState = "Failed"
       THEN /\ loopState' = "Exited"
            /\ IF FixStrictCloseOutcome
               THEN /\ outcome' = "Err"
                    /\ UNCHANGED silentlySwallowedErr
               ELSE /\ outcome' = "Ok"
                    /\ silentlySwallowedErr' = TRUE
            /\ UNCHANGED txLen
       ELSE /\ txLen < TxCap
            /\ txLen' = txLen + 1
            /\ UNCHANGED <<loopState, outcome, silentlySwallowedErr>>
    /\ UNCHANGED <<serverEof, ioWriteShutdown, writerState, cancelVal,
                   cancelChangedPending, exitedCleanByCancel, wroteAfterShutdown>>

\* Server sends WS Binary(empty) half-close -> server_eof = true, io_write.shutdown() (data_stream.rs:965-967).
WsRecvHalfClose ==
    /\ loopState = "Running"
    /\ ~serverEof
    /\ serverEof' = TRUE
    /\ ioWriteShutdown' = TRUE
    /\ UNCHANGED <<loopState, localEof, txLen, writerState, cancelVal,
                   cancelChangedPending, outcome, exitedCleanByCancel,
                   wroteAfterShutdown, silentlySwallowedErr>>

\* Server sends WS Binary(non-empty) (data_stream.rs:968-971).
\* BUG IN CURRENT CODE: if server_eof already shut down io_write, calls io_write.write_all anyway!
WsRecvData ==
    /\ loopState = "Running"
    /\ IF ioWriteShutdown
       THEN IF FixGuardWriteAfterEof
            THEN \* Fixed: reject/ignore protocol-violating post-EOF data without writing to closed sink
                 /\ loopState' = "Exited"
                 /\ outcome' = "Err"
                 /\ UNCHANGED wroteAfterShutdown
            ELSE /\ wroteAfterShutdown' = TRUE
                 /\ loopState' = "Exited"
                 /\ outcome' = "Err"
       ELSE /\ UNCHANGED <<loopState, outcome, wroteAfterShutdown>>
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, txLen, writerState, cancelVal,
                   cancelChangedPending, exitedCleanByCancel, silentlySwallowedErr>>

\* Server pauses reading WS until keepalive Pong arrives while tx channel is full!
ServerStallForPong ==
    /\ loopState = "Running"
    /\ writerState = "Running"
    /\ txLen = TxCap
    /\ writerState' = "StalledNeedPong"
    /\ UNCHANGED <<loopState, localEof, serverEof, ioWriteShutdown, txLen, cancelVal,
                   cancelChangedPending, outcome, exitedCleanByCancel,
                   wroteAfterShutdown, silentlySwallowedErr>>

\* WS receives Ping (data_stream.rs:973-975).
\* BUG IN CURRENT CODE: `tx.send(Pong).await` inside select! blocks loop when txLen = TxCap!
WsRecvPing ==
    /\ loopState = "Running"
    /\ IF FixPongPriorityChannel
       THEN \* Priority/unbounded control lane delivers Pong immediately, unblocking server!
            /\ writerState' = IF writerState = "StalledNeedPong" THEN "Running" ELSE writerState
            /\ UNCHANGED <<loopState, txLen>>
       ELSE IF txLen = TxCap /\ writerState \in {"Running", "StalledNeedPong"}
            THEN \* Blocked inside select! arm awaiting space in full tx channel -> DEADLOCK if StalledNeedPong!
                 /\ loopState' = "BlockedSendingPong"
                 /\ UNCHANGED <<txLen, writerState>>
            ELSE IF writerState = "Running" /\ txLen < TxCap
                 THEN /\ txLen' = txLen + 1
                      /\ UNCHANGED <<loopState, writerState>>
                 ELSE UNCHANGED <<loopState, txLen, writerState>>
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, cancelVal, cancelChangedPending,
                   outcome, exitedCleanByCancel, wroteAfterShutdown, silentlySwallowedErr>>

\* If loop blocked sending Pong AND writer_task was NOT stalled, writer_task draining 1 slot unblocks it.
WriterDrainMsg ==
    /\ writerState = "Running"
    /\ txLen > 0
    /\ txLen' = txLen - 1
    /\ loopState' = IF loopState = "BlockedSendingPong" THEN "Running" ELSE loopState
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, writerState, cancelVal,
                   cancelChangedPending, outcome, exitedCleanByCancel,
                   wroteAfterShutdown, silentlySwallowedErr>>

\* Writer task hits WS transport error and exits (data_stream.rs:906-908).
WriterFail ==
    /\ writerState \in {"Running", "StalledNeedPong"}
    /\ loopState # "Exited"
    /\ writerState' = "Failed"
    /\ loopState' = IF loopState = "BlockedSendingPong" THEN "Running" ELSE loopState
    /\ UNCHANGED <<localEof, serverEof, ioWriteShutdown, txLen, cancelVal,
                   cancelChangedPending, outcome, exitedCleanByCancel,
                   wroteAfterShutdown, silentlySwallowedErr>>

\* Server sends explicit Close(Some(1000)) (data_stream.rs:977-990).
WsRecvCloseClean ==
    /\ loopState = "Running"
    /\ ioWriteShutdown' = TRUE
    /\ loopState' = "Exited"
    /\ IF FixStrictCloseOutcome /\ writerState = "Failed"
       THEN /\ outcome' = "Err"
            /\ UNCHANGED silentlySwallowedErr
       ELSE /\ outcome' = "Ok"
            /\ silentlySwallowedErr' = (silentlySwallowedErr \/ writerState = "Failed")
    /\ writerState' = "Closed"
    /\ UNCHANGED <<localEof, serverEof, txLen, cancelVal, cancelChangedPending,
                   exitedCleanByCancel, wroteAfterShutdown>>

\* Server abruptly drops WS: Close(None) or EOF (None) (data_stream.rs:978, 997-1000).
\* BUG IN CURRENT CODE: Close(None) defaults to 1000 and None breaks with outcome = Ok!
WsRecvAbruptClose ==
    /\ loopState = "Running"
    /\ (~localEof \/ ~serverEof)
    /\ ioWriteShutdown' = TRUE
    /\ loopState' = "Exited"
    /\ writerState' = "Closed"
    /\ IF FixStrictCloseOutcome
       THEN /\ outcome' = "Err"
            /\ UNCHANGED silentlySwallowedErr
       ELSE /\ outcome' = "Ok"
            /\ silentlySwallowedErr' = TRUE
    /\ UNCHANGED <<localEof, serverEof, txLen, cancelVal, cancelChangedPending,
                   exitedCleanByCancel, wroteAfterShutdown>>

Next ==
    \/ EnterLoop
    \/ TriggerCancel
    \/ HandleCancel
    \/ BothEofExit
    \/ LocalReadData
    \/ LocalReadEof
    \/ WsRecvHalfClose
    \/ WsRecvData
    \/ ServerStallForPong
    \/ WsRecvPing
    \/ WriterDrainMsg
    \/ WriterFail
    \/ WsRecvCloseClean
    \/ WsRecvAbruptClose

\* ==================== SAFETY INVARIANTS ====================

NoWriteAfterIoShutdown == ~wroteAfterShutdown
NoSilentErrorSwallow == ~silentlySwallowedErr
NoPingBackpressureDeadlock == ~(loopState = "BlockedSendingPong" /\ writerState = "StalledNeedPong")

\* ==================== LIVENESS ====================

Fairness ==
    /\ WF_vars(EnterLoop)
    /\ WF_vars(HandleCancel)
    /\ WF_vars(WriterDrainMsg)
    /\ WF_vars(BothEofExit)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Promise: Whenever cancel is true (even pre-cancelled before loop!), bridge_io eventually exits!
CancelEventuallyExits == cancelVal ~> (loopState = "Exited")

=============================================================================
