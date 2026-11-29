----------------------------- MODULE FileTransfer -----------------------------
(*
 * Formal model of chunked file uploads & downloads over `rex.data.bytes.v1`:
 *   crates/rex-proto/src/transfer.rs (upload_file:83-151, download_file:156-251)
 *   crates/rex-proto/src/data_stream.rs (BytesDataStream:753-886)
 *   (commit 7931a4a)
 *
 * Models BOTH:
 *   1. Download lifecycle (download_begin -> .part temp file -> BytesDataStream::recv_chunk
 *      -> flush -> atomic rename to version-keyed cache), including:
 *      - Abrupt TCP EOF (None) or Close(None) mid-transfer
 *      - Clean 0-byte half-close / Close(1000)
 *      - Rename I/O failure
 *      - Async task cancellation mid-stream
 *   2. Upload lifecycle (metadata -> upload_begin -> connect -> open -> send_chunk
 *      -> half_close -> wait_for_server_close), including:
 *      - Concurrent local file growth/shrink between metadata() and open() (TOCTOU!)
 *      - Server crash / abrupt EOF (None) or Close(None) after half_close()
 *
 * Run:
 *   npx -y everystate -config FileTransfer_Current.cfg FileTransfer.tla
 *   npx -y everystate -config FileTransfer_Fixed.cfg   FileTransfer.tla
 *   npx -y everystate -config FileTransfer_Mutated.cfg FileTransfer.tla
 *
 * Bounds: ExpectedBytes = 2, MaxDiskSize = 3.
 *)

EXTENDS Integers

CONSTANTS
    ExpectedBytes,               \* e.g. 2 chunks
    FixStrictBytesEof,           \* TRUE: Close(None) & unexpected None are Err(Closed), NOT Ok(None)/Ok(())
    FixDownloadVerifySize,       \* TRUE: require downloaded == begin.size before atomic cache rename
    FixTempFileRaiiGuard,        \* TRUE: RAII TempFileGuard unlinks .part on rename err & async cancel
    FixUploadOpenFirstAndBound   \* TRUE: open file before metadata() & fail/bound on size mismatch

VARIABLES
    mode,                        \* "Download" | "Upload"
    \* --- Download variables ---
    dlState,                     \* "Init" | "NotModified" | "Streaming" | "Flushed" | "Committed" | "Aborted" | "Cancelled"
    dlServerSent,                \* 0..ExpectedBytes
    dlServerCleanEof,            \* BOOLEAN: server sent explicit 0-byte EOF or Close(1000)
    dlServerAbruptDrop,          \* BOOLEAN: network dropped with None or Close(None)
    dlClientRecv,                \* 0..ExpectedBytes
    dlTempExists,                \* BOOLEAN: .part file exists on disk
    dlCachedBytes,               \* -1..ExpectedBytes (-1 = not in cache)
    \* --- Upload variables ---
    ulState,                     \* "Init" | "MetaRead" | "StreamOpen" | "HalfClosed" | "Completed" | "Aborted"
    ulDiskSize,                  \* 1..3 (local file size; may mutate before open!)
    ulAnnouncedSize,             \* 0..3 (size sent to terminal_upload_begin)
    ulSentBytes,                 \* 0..3
    ulServerRecvBytes,           \* 0..3
    ulServerAckClose1000,        \* BOOLEAN: server sent explicit Close(1000)
    ulServerAbruptDrop           \* BOOLEAN: server crashed / socket EOF (None) or Close(None)

vars == <<
    mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
    dlTempExists, dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
    ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop
>>

TypeOK ==
    /\ mode \in {"Download", "Upload"}
    /\ dlState \in {"Init", "NotModified", "Streaming", "Flushed", "Committed", "Aborted", "Cancelled"}
    /\ dlServerSent \in 0..ExpectedBytes
    /\ dlServerCleanEof \in BOOLEAN
    /\ dlServerAbruptDrop \in BOOLEAN
    /\ dlClientRecv \in 0..ExpectedBytes
    /\ dlTempExists \in BOOLEAN
    /\ dlCachedBytes \in (-1)..ExpectedBytes
    /\ ulState \in {"Init", "MetaRead", "StreamOpen", "HalfClosed", "Completed", "Aborted"}
    /\ ulDiskSize \in 1..3
    /\ ulAnnouncedSize \in 0..3
    /\ ulSentBytes \in 0..3
    /\ ulServerRecvBytes \in 0..3
    /\ ulServerAckClose1000 \in BOOLEAN
    /\ ulServerAbruptDrop \in BOOLEAN

Init ==
    /\ mode \in {"Download", "Upload"}
    /\ dlState = "Init"
    /\ dlServerSent = 0
    /\ dlServerCleanEof = FALSE
    /\ dlServerAbruptDrop = FALSE
    /\ dlClientRecv = 0
    /\ dlTempExists = FALSE
    /\ dlCachedBytes = -1
    /\ ulState = "Init"
    /\ ulDiskSize = 2
    /\ ulAnnouncedSize = 0
    /\ ulSentBytes = 0
    /\ ulServerRecvBytes = 0
    /\ ulServerAckClose1000 = FALSE
    /\ ulServerAbruptDrop = FALSE

\* ==================== DOWNLOAD ACTIONS (`transfer.rs:156-251`) ====================

\* download_begin returns not_modified = true (transfer.rs:182-187).
DlBeginNotModified ==
    /\ mode = "Download"
    /\ dlState = "Init"
    /\ dlState' = "NotModified"
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlTempExists, dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* download_begin returns Ready(ticket, size=ExpectedBytes) -> create .part file (transfer.rs:200-212).
DlBeginStreaming ==
    /\ mode = "Download"
    /\ dlState = "Init"
    /\ dlState' = "Streaming"
    /\ dlTempExists' = TRUE
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Server sends a chunk and client writes it to .part (transfer.rs:215-228).
DlStreamChunk ==
    /\ mode = "Download"
    /\ dlState = "Streaming"
    /\ ~dlServerCleanEof
    /\ ~dlServerAbruptDrop
    /\ dlServerSent < ExpectedBytes
    /\ dlServerSent' = dlServerSent + 1
    /\ dlClientRecv' = dlClientRecv + 1
    /\ UNCHANGED <<mode, dlState, dlServerCleanEof, dlServerAbruptDrop, dlTempExists,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Server finishes sending all bytes and sends explicit 0-byte half-close / Close(1000).
DlServerSendCleanEof ==
    /\ mode = "Download"
    /\ dlState = "Streaming"
    /\ ~dlServerCleanEof
    /\ ~dlServerAbruptDrop
    /\ dlServerSent = ExpectedBytes
    /\ dlServerCleanEof' = TRUE
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerAbruptDrop, dlClientRecv,
                   dlTempExists, dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Network/server abruptly drops connection mid-download (WS None or Close(None))!
DlServerAbruptDisconnect ==
    /\ mode = "Download"
    /\ dlState = "Streaming"
    /\ ~dlServerCleanEof
    /\ ~dlServerAbruptDrop
    /\ dlServerAbruptDrop' = TRUE
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlClientRecv,
                   dlTempExists, dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Client recv_chunk() observes clean EOF (0-byte binary or Close(1000)) -> flush (transfer.rs:229).
DlClientObserveCleanEof ==
    /\ mode = "Download"
    /\ dlState = "Streaming"
    /\ dlServerCleanEof
    /\ IF FixDownloadVerifySize /\ dlClientRecv # ExpectedBytes
       THEN /\ dlState' = "Aborted"
            /\ dlTempExists' = FALSE
       ELSE /\ dlState' = "Flushed"
            /\ UNCHANGED dlTempExists
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Client recv_chunk() observes abrupt EOF (None / Close(None)) (data_stream.rs:849, 863)!
\* BUG IN CURRENT CODE: recv_chunk returns Ok(None), so transfer.rs proceeds to Flushed -> rename!
DlClientObserveAbruptDrop ==
    /\ mode = "Download"
    /\ dlState = "Streaming"
    /\ dlServerAbruptDrop
    /\ IF FixStrictBytesEof \/ (FixDownloadVerifySize /\ dlClientRecv # ExpectedBytes)
       THEN /\ dlState' = "Aborted"
            /\ dlTempExists' = FALSE
       ELSE /\ dlState' = "Flushed"
            /\ UNCHANGED dlTempExists
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Async task running download_file is cancelled/dropped mid-stream!
\* BUG IN CURRENT CODE: no RAII Drop guard on tmp_path -> .part file leaks!
DlCancelMidStream ==
    /\ mode = "Download"
    /\ dlState \in {"Streaming", "Flushed"}
    /\ dlState' = "Cancelled"
    /\ dlTempExists' = IF FixTempFileRaiiGuard THEN FALSE ELSE dlTempExists
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Atomic rename(&tmp_path, &final_path) succeeds (transfer.rs:241).
DlRenameOk ==
    /\ mode = "Download"
    /\ dlState = "Flushed"
    /\ dlState' = "Committed"
    /\ dlTempExists' = FALSE
    /\ dlCachedBytes' = dlClientRecv
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes, ulServerRecvBytes,
                   ulServerAckClose1000, ulServerAbruptDrop>>

\* Atomic rename(&tmp_path, &final_path) fails with I/O error (transfer.rs:241)!
\* BUG IN CURRENT CODE: `?` returns immediately without removing tmp_path!
DlRenameErr ==
    /\ mode = "Download"
    /\ dlState = "Flushed"
    /\ dlState' = "Aborted"
    /\ dlTempExists' = IF FixTempFileRaiiGuard THEN FALSE ELSE dlTempExists
    /\ UNCHANGED <<mode, dlServerSent, dlServerCleanEof, dlServerAbruptDrop, dlClientRecv,
                   dlCachedBytes, ulState, ulDiskSize, ulAnnouncedSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* ==================== UPLOAD ACTIONS (`transfer.rs:83-151`) ====================

\* Step 1: read metadata (and in Fixed mode, open the file descriptor first!).
UlReadMetadataAndBegin ==
    /\ mode = "Upload"
    /\ ulState = "Init"
    /\ ulState' = "MetaRead"
    /\ ulAnnouncedSize' = ulDiskSize
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulSentBytes,
                   ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Concurrent local file mutation (file grows from 2 -> 3) BEFORE File::open (transfer.rs:95..127)!
\* In Fixed mode, file was already opened & fstat'd or read is bounded/checked against announcedSize.
UlLocalFileMutates ==
    /\ mode = "Upload"
    /\ ulState = "MetaRead"
    /\ ulDiskSize = 2
    /\ ulDiskSize' = 3
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulState, ulAnnouncedSize,
                   ulSentBytes, ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Connect BytesDataStream + open file (transfer.rs:125-127).
UlOpenStream ==
    /\ mode = "Upload"
    /\ ulState = "MetaRead"
    /\ ulState' = "StreamOpen"
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulAnnouncedSize,
                   ulSentBytes, ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Send next chunk from local file (transfer.rs:131-142).
UlSendChunk ==
    /\ mode = "Upload"
    /\ ulState = "StreamOpen"
    /\ ulSentBytes < ulDiskSize
    /\ IF FixUploadOpenFirstAndBound /\ ulSentBytes = ulAnnouncedSize
       THEN \* Fixed: file grew past announced size -> abort cleanly instead of exceeding total_bytes!
            /\ ulState' = "Aborted"
            /\ UNCHANGED <<ulSentBytes, ulServerRecvBytes>>
       ELSE /\ ulSentBytes' = ulSentBytes + 1
            /\ ulServerRecvBytes' = ulServerRecvBytes + 1
            /\ UNCHANGED ulState
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulAnnouncedSize,
                   ulServerAckClose1000, ulServerAbruptDrop>>

\* EOF reached on local file -> send half_close() (transfer.rs:144).
UlSendHalfClose ==
    /\ mode = "Upload"
    /\ ulState = "StreamOpen"
    /\ ulSentBytes = ulDiskSize
    /\ ulState' = "HalfClosed"
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulAnnouncedSize,
                   ulSentBytes, ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Server validates upload and sends explicit Close(1000).
UlServerAck ==
    /\ mode = "Upload"
    /\ ulState = "HalfClosed"
    /\ ~ulServerAckClose1000
    /\ ~ulServerAbruptDrop
    /\ ulServerRecvBytes = ulAnnouncedSize
    /\ ulServerAckClose1000' = TRUE
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulState, ulDiskSize,
                   ulAnnouncedSize, ulSentBytes, ulServerRecvBytes, ulServerAbruptDrop>>

\* Server crashes / network drops with EOF (None) or Close(None) while awaiting ack!
UlServerCrashDrop ==
    /\ mode = "Upload"
    /\ ulState = "HalfClosed"
    /\ ~ulServerAckClose1000
    /\ ~ulServerAbruptDrop
    /\ ulServerAbruptDrop' = TRUE
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulState, ulDiskSize,
                   ulAnnouncedSize, ulSentBytes, ulServerRecvBytes, ulServerAckClose1000>>

\* Client wait_for_server_close() observes Close(1000) (data_stream.rs:810-814).
UlWaitAckOk ==
    /\ mode = "Upload"
    /\ ulState = "HalfClosed"
    /\ ulServerAckClose1000
    /\ ulState' = "Completed"
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulAnnouncedSize,
                   ulSentBytes, ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

\* Client wait_for_server_close() observes abrupt None / Close(None) (data_stream.rs:811, 825)!
\* BUG IN CURRENT CODE: returns Ok(()) -> upload_file falsely reports UploadResult success!
UlWaitAbruptDrop ==
    /\ mode = "Upload"
    /\ ulState = "HalfClosed"
    /\ ulServerAbruptDrop
    /\ ulState' = IF FixStrictBytesEof THEN "Aborted" ELSE "Completed"
    /\ UNCHANGED <<mode, dlState, dlServerSent, dlServerCleanEof, dlServerAbruptDrop,
                   dlClientRecv, dlTempExists, dlCachedBytes, ulDiskSize, ulAnnouncedSize,
                   ulSentBytes, ulServerRecvBytes, ulServerAckClose1000, ulServerAbruptDrop>>

Next ==
    \/ DlBeginNotModified
    \/ DlBeginStreaming
    \/ DlStreamChunk
    \/ DlServerSendCleanEof
    \/ DlServerAbruptDisconnect
    \/ DlClientObserveCleanEof
    \/ DlClientObserveAbruptDrop
    \/ DlCancelMidStream
    \/ DlRenameOk
    \/ DlRenameErr
    \/ UlReadMetadataAndBegin
    \/ UlLocalFileMutates
    \/ UlOpenStream
    \/ UlSendChunk
    \/ UlSendHalfClose
    \/ UlServerAck
    \/ UlServerCrashDrop
    \/ UlWaitAckOk
    \/ UlWaitAbruptDrop

Spec == Init /\ [][Next]_vars

\* ==================== SAFETY INVARIANTS ====================

\* Promise 1: A truncated/partial file is NEVER committed to the version-keyed cache!
CacheNeverCorrupted ==
    dlCachedBytes \in {-1, ExpectedBytes}

\* Promise 2: Once a download terminates (by any path), no `.part` temp file leaks on disk.
NoOrphanTempFileOnTerminal ==
    (dlState \in {"NotModified", "Committed", "Aborted", "Cancelled"}) => ~dlTempExists

\* Promise 3: upload_file returns Ok ONLY when server actually confirmed with Close(1000) & exact size.
UploadOkImpliesServerAck ==
    (ulState = "Completed") => (ulServerAckClose1000 /\ ulServerRecvBytes = ulAnnouncedSize)

\* Promise 4: Upload progress never exceeds announced total_bytes.
UploadProgressNeverExceedsTotal ==
    (ulState \in {"StreamOpen", "HalfClosed", "Completed"}) => (ulSentBytes <= ulAnnouncedSize)

=============================================================================
