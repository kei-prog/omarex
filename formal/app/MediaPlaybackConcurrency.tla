---- MODULE MediaPlaybackConcurrency ----
(***************************************************************************
 * Formal model of multi-threaded video/audio playback & paused seek races
 * (`crates/omarex/src/media_viewer.rs`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - WorkerCheckMuteAndSpawnAudio -> media_viewer.rs:1445-1451 run_video_playback_loop
 *   - WorkerSpawnFfmpeg            -> media_viewer.rs:1491-1506 ffmpeg spawn + store video_child
 *   - WorkerFinishEof              -> media_viewer.rs:1580-1618 playback loop exits at EOF
 *   - UiSetMuted                   -> media_viewer.rs:1350-1377 ActiveVideoPlayback::set_muted
 *   - UiStop                       -> media_viewer.rs:1380-1409 ActiveVideoPlayback::stop
 *   - UiPausedSeek                 -> media_viewer.rs:3229-3296 video_seek (paused branch)
 *   - SeekWorkerComplete           -> media_viewer.rs:2973-2997 WorkerResult::VideoSeekFrame
 *
 * Run:
 *   npx -y everystate -config MediaPlaybackConcurrencyCurrent.cfg MediaPlaybackConcurrency.tla
 *   npx -y everystate MediaPlaybackConcurrency.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxSeeks,                  \* Bound on paused seeks (e.g. 2)
    RecheckControlUnderLock,   \* FALSE = current code (L1449 stores AudioPlayer & L1505 stores ffmpeg
                               \*         WITHOUT rechecking muted/stop_flag under lock!)
                               \* TRUE  = fixed code (single PlaybackControl mutex checks stopped/muted
                               \*         atomically when installing child, immediately stopping if stale)
    TagSeekSequence            \* FALSE = current code (L3233 uses entry.epoch without seek_seq!)
                               \* TRUE  = fixed code (monotonic seek_seq discards stale seek frames)

VARIABLES
    \* Video playback worker state
    workerPhase,               \* "Idle" | "SpawningAudio" | "SpawningFfmpeg" | "Running" | "Exited"
    stopRequested,             \* BOOLEAN
    muted,                     \* BOOLEAN
    audioRunning,              \* BOOLEAN: OS audio child process alive
    ffmpegRunning,             \* BOOLEAN: OS ffmpeg child process alive
    uiJoinedWorker,            \* BOOLEAN: UiStop completed handle.join()

    \* Paused seek state (media_viewer.rs:3229-3296)
    seekSeq,                   \* 0..MaxSeeks: latest seek request issued by UI
    appliedPos,                \* 0..MaxSeeks: position_secs currently displayed in UI
    inFlightSeeks,             \* SUBSET (1..MaxSeeks): spawned `omarex-video-seek` threads

    \* Fault latches
    audioWhileMutedOrStopped,  \* BOOLEAN: audio child stored/running while muted=TRUE or stopRequested=TRUE
    orphanFfmpegOnStop,        \* BOOLEAN: worker stored ffmpeg child AFTER UiStop already checked video_child!
    seekRewound                \* BOOLEAN: older seek overwrote newer seek's displayed position

vars == <<workerPhase, stopRequested, muted, audioRunning, ffmpegRunning, uiJoinedWorker,
          seekSeq, appliedPos, inFlightSeeks, audioWhileMutedOrStopped,
          orphanFfmpegOnStop, seekRewound>>

Seeks == 1..MaxSeeks

TypeOK ==
    /\ workerPhase \in {"Idle", "SpawningAudio", "SpawningFfmpeg", "Running", "Exited"}
    /\ stopRequested \in BOOLEAN
    /\ muted \in BOOLEAN
    /\ audioRunning \in BOOLEAN
    /\ ffmpegRunning \in BOOLEAN
    /\ uiJoinedWorker \in BOOLEAN
    /\ seekSeq \in 0..MaxSeeks
    /\ appliedPos \in 0..MaxSeeks
    /\ inFlightSeeks \subseteq Seeks
    /\ audioWhileMutedOrStopped \in BOOLEAN
    /\ orphanFfmpegOnStop \in BOOLEAN
    /\ seekRewound \in BOOLEAN

Init ==
    /\ workerPhase = "Idle"
    /\ stopRequested = FALSE
    /\ muted = FALSE
    /\ audioRunning = FALSE
    /\ ffmpegRunning = FALSE
    /\ uiJoinedWorker = FALSE
    /\ seekSeq = 0
    /\ appliedPos = 0
    /\ inFlightSeeks = {}
    /\ audioWhileMutedOrStopped = FALSE
    /\ orphanFfmpegOnStop = FALSE
    /\ seekRewound = FALSE

\* Worker starts playback loop, sees !stop_flag and !muted, begins spawning AudioPlayer outside lock (L1445).
WorkerBeginAudioSpawn ==
    /\ workerPhase = "Idle"
    /\ ~stopRequested
    /\ ~muted
    /\ workerPhase' = "SpawningAudio"
    /\ UNCHANGED <<stopRequested, muted, audioRunning, ffmpegRunning, uiJoinedWorker,
                   seekSeq, appliedPos, inFlightSeeks, audioWhileMutedOrStopped,
                   orphanFfmpegOnStop, seekRewound>>

\* Worker finishes AudioPlayer::spawn and locks `audio_player` to store it (L1448-1450).
WorkerStoreAudio ==
    /\ workerPhase = "SpawningAudio"
    /\ IF RecheckControlUnderLock
       THEN IF stopRequested
            THEN /\ workerPhase' = "Exited"
                 /\ UNCHANGED <<audioRunning, audioWhileMutedOrStopped>>
            ELSE IF muted
                 THEN \* Re-checked under lock: immediately drop/stop newly spawned AudioPlayer!
                      /\ workerPhase' = "SpawningFfmpeg"
                      /\ UNCHANGED <<audioRunning, audioWhileMutedOrStopped>>
                 ELSE /\ audioRunning' = TRUE
                      /\ workerPhase' = "SpawningFfmpeg"
                      /\ UNCHANGED audioWhileMutedOrStopped
       ELSE \* Current code L1448-1450 stores `*guard = player` WITHOUT re-checking muted/stop_flag!
            /\ audioRunning' = TRUE
            /\ audioWhileMutedOrStopped' = (audioWhileMutedOrStopped \/ muted \/ stopRequested)
            /\ workerPhase' = "SpawningFfmpeg"
    /\ UNCHANGED <<stopRequested, muted, ffmpegRunning, uiJoinedWorker, seekSeq, appliedPos,
                   inFlightSeeks, orphanFfmpegOnStop, seekRewound>>

\* Worker spawns ffmpeg outside lock (L1491) and locks `video_child` to store it (L1504-1506).
WorkerStoreFfmpeg ==
    /\ workerPhase = "SpawningFfmpeg"
    /\ IF RecheckControlUnderLock
       THEN IF stopRequested
            THEN \* Re-checked under lock: immediately kill newly spawned ffmpeg and exit!
                 /\ workerPhase' = "Exited"
                 /\ audioRunning' = FALSE
                 /\ UNCHANGED <<ffmpegRunning, orphanFfmpegOnStop>>
            ELSE /\ ffmpegRunning' = TRUE
                 /\ workerPhase' = "Running"
                 /\ UNCHANGED <<audioRunning, orphanFfmpegOnStop>>
       ELSE \* Current code L1504-1506 stores `*guard = Some(child)` AFTER stop() already missed it!
            /\ ffmpegRunning' = TRUE
            /\ orphanFfmpegOnStop' = (orphanFfmpegOnStop \/ stopRequested)
            /\ workerPhase' = "Running"
            /\ UNCHANGED audioRunning
    /\ UNCHANGED <<stopRequested, muted, uiJoinedWorker, seekSeq, appliedPos, inFlightSeeks,
                   audioWhileMutedOrStopped, seekRewound>>

\* Worker exits at EOF or after kill.
WorkerExit ==
    /\ workerPhase = "Running"
    /\ workerPhase' = "Exited"
    /\ ffmpegRunning' = FALSE
    /\ audioRunning' = FALSE
    /\ UNCHANGED <<stopRequested, muted, uiJoinedWorker, seekSeq, appliedPos, inFlightSeeks,
                   audioWhileMutedOrStopped, orphanFfmpegOnStop, seekRewound>>

\* UI calls set_muted(TRUE) (L1350-1364).
UiMute ==
    /\ ~stopRequested
    /\ ~muted
    /\ workerPhase \in {"SpawningAudio", "SpawningFfmpeg", "Running"}
    /\ muted' = TRUE
    /\ audioRunning' = FALSE
    /\ UNCHANGED <<workerPhase, stopRequested, ffmpegRunning, uiJoinedWorker, seekSeq,
                   appliedPos, inFlightSeeks, audioWhileMutedOrStopped,
                   orphanFfmpegOnStop, seekRewound>>

\* UI calls set_muted(FALSE) (L1365-1376): can race with WorkerExit!
UiUnmute ==
    /\ ~stopRequested
    /\ muted
    /\ workerPhase \in {"SpawningAudio", "SpawningFfmpeg", "Running", "Exited"}
    /\ muted' = FALSE
    /\ IF RecheckControlUnderLock
       THEN IF workerPhase = "Exited"
            THEN UNCHANGED <<audioRunning, audioWhileMutedOrStopped>>
            ELSE /\ audioRunning' = TRUE
                 /\ UNCHANGED audioWhileMutedOrStopped
       ELSE \* Current code L1367 spawns AudioPlayer even if worker already exited at EOF!
            /\ audioRunning' = TRUE
            /\ audioWhileMutedOrStopped' = (audioWhileMutedOrStopped \/ workerPhase = "Exited")
    /\ UNCHANGED <<workerPhase, stopRequested, ffmpegRunning, uiJoinedWorker, seekSeq,
                   appliedPos, inFlightSeeks, orphanFfmpegOnStop, seekRewound>>

\* UI calls ActiveVideoPlayback::stop() (L1380-1409).
UiStop ==
    /\ ~stopRequested
    /\ workerPhase \in {"SpawningAudio", "SpawningFfmpeg", "Running"}
    /\ stopRequested' = TRUE
    /\ audioRunning' = FALSE
    /\ ffmpegRunning' = FALSE
    /\ UNCHANGED <<workerPhase, muted, uiJoinedWorker, seekSeq, appliedPos, inFlightSeeks,
                   audioWhileMutedOrStopped, orphanFfmpegOnStop, seekRewound>>

\* UI issues paused video_seek (L3229-3296).
UiPausedSeek ==
    /\ seekSeq < MaxSeeks
    /\ LET next == seekSeq + 1
       IN /\ seekSeq' = next
          /\ appliedPos' = next
          /\ inFlightSeeks' = inFlightSeeks \cup {next}
    /\ UNCHANGED <<workerPhase, stopRequested, muted, audioRunning, ffmpegRunning,
                   uiJoinedWorker, audioWhileMutedOrStopped, orphanFfmpegOnStop, seekRewound>>

\* `omarex-video-seek` thread completes and poll_events processes VideoSeekFrame (L2973-2997).
SeekWorkerComplete(s) ==
    /\ s \in inFlightSeeks
    /\ inFlightSeeks' = inFlightSeeks \ {s}
    /\ IF TagSeekSequence /\ s < seekSeq
       THEN \* Fixed code drops stale out-of-order seek result!
            UNCHANGED <<appliedPos, seekRewound>>
       ELSE \* Current code L2983 accepts any seek with matching tab epoch -> rewinds position!
            /\ seekRewound' = (seekRewound \/ s < appliedPos)
            /\ appliedPos' = s
    /\ UNCHANGED <<workerPhase, stopRequested, muted, audioRunning, ffmpegRunning,
                   uiJoinedWorker, seekSeq, audioWhileMutedOrStopped, orphanFfmpegOnStop>>

Next ==
    \/ WorkerBeginAudioSpawn
    \/ WorkerStoreAudio
    \/ WorkerStoreFfmpeg
    \/ WorkerExit
    \/ UiMute
    \/ UiUnmute
    \/ UiStop
    \/ UiPausedSeek
    \/ \E s \in inFlightSeeks : SeekWorkerComplete(s)

Spec == Init /\ [][Next]_vars

\* Safety promises:
NoAudioWhenMutedOrStopped == ~audioWhileMutedOrStopped
NoOrphanFfmpegAfterStop == ~orphanFfmpegOnStop
MonotonicSeekPosition == ~seekRewound

====
