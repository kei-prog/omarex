---- MODULE HostManagerLifecycle ----
(***************************************************************************
 * Formal model of multi-host connection, dial, teardown, session attach,
 * and per-block data stream lifecycle (`crates/omarex/src/host_manager.rs`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - CmdAddHost             -> host_manager.rs:1307 HostCommand::AddHost -> spawn_host_dial
 *   - CmdRemoveHost          -> host_manager.rs:1324 HostCommand::RemoveHost
 *   - DialComplete           -> host_manager.rs:2870-2940 ControlClient::connect Ok
 *                               (current code spawns event_task at L2879 BEFORE HostEstablished L2935!)
 *   - RecvHostEstablished    -> host_manager.rs:1230 InternalMsg::HostEstablished
 *   - CmdOpenStream          -> host_manager.rs:2204 HostCommand::OpenBlockStream
 *   - CmdCloseStream         -> host_manager.rs:2252 HostCommand::CloseBlockStream
 *   - StreamFinish           -> host_manager.rs:2231 run_block_stream_task exits -> StreamEnded
 *   - RecvStreamEnded        -> host_manager.rs:1282 InternalMsg::StreamEnded
 *   - AttachBegin            -> host_manager.rs:977  HostAttachState::ensure_attached (pre-await)
 *   - AttachReconnectClear   -> host_manager.rs:940  HostAttachState::clear_all (on non-resumed reconnect)
 *   - AttachCompleteOk       -> host_manager.rs:1011-1025 ensure_attached post-await lock update
 *   - CmdShutdown            -> host_manager.rs:1290 HostCommand::Shutdown
 *
 * Run:
 *   npx -y everystate -config HostManagerLifecycleCurrent.cfg HostManagerLifecycle.tla
 *   npx -y everystate HostManagerLifecycle.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxEpoch,                \* Bound on host/stream generation numbers (e.g. 2)
    TrackHostDialEpoch,      \* FALSE = current code (untracked spawn_host_dial -> zombie host on RemoveHost)
                             \* TRUE  = fixed code (HostSlot FSM tracks Dialing(epoch), rejects stale)
    TagStreamGeneration,     \* FALSE = current code (StreamEnded { key } has no gen -> removes newer stream!)
                             \* TRUE  = fixed code (StreamEnded { key, gen } only removes matching gen)
    TeardownStreamsOnReplace,\* FALSE = current code (HostEstablished L1231 replaces host without closing streams!)
                             \* TRUE  = fixed code (replacing host cancels old host's streams)
    EpochGuardAttachState    \* FALSE = current code (ensure_attached L1014 inserts attached & removes in_flight unconditionally!)
                             \* TRUE  = fixed code (attach epoch guards post-await writes & Drop guard)

VARIABLES
    \* Host actor state (`hosts: HashMap<String, ManagedHost>`)
    hostState,               \* "Removed" | "Dialing" | "Connected" | "Shutdown"
    hostEpoch,               \* 0..MaxEpoch (current active host epoch desired by manager)
    establishedEpoch,        \* 0..MaxEpoch (epoch currently stored in `hosts` map; 0 = absent)
    inFlightDials,           \* SUBSET (1..MaxEpoch): spawned `spawn_host_dial` tasks not yet finished
    pendingEstablished,      \* SUBSET (1..MaxEpoch): `InternalMsg::HostEstablished` queued in internal_rx

    \* Per-block data stream state (`streams: HashMap<BlockKey, ActiveStream>`)
    nextStreamGen,           \* 1..(MaxEpoch + 1)
    trackedStreamGen,        \* 0..MaxEpoch (gen currently in `streams[k]`, 0 = none)
    \* Set of <<streamGen, hostEpoch, "Active" | "Cancelling">> running stream tasks
    runningStreams,
    pendingStreamEnded,      \* SUBSET (1..MaxEpoch): `InternalMsg::StreamEnded` queued in internal_rx

    \* Per-host `HostAttachState` (`attached`, `in_flight`) for one session
    attachEpoch,             \* 1..MaxEpoch (incremented on reconnect clear_all)
    attached,                \* BOOLEAN
    inFlightAttachEpoch,     \* 0..MaxEpoch (epoch of currently registered `in_flight` notifier; 0 = none)
    attachingTasks,          \* SUBSET (1..MaxEpoch): tasks awaiting `client.session_attach().await`

    \* Fault latches recording exact violations
    zombieHostEstablished,   \* BOOLEAN: removed/shutdown host was inserted into `hosts` by stale dial
    newerStreamClobbered,    \* BOOLEAN: old stream's StreamEnded removed a NEWER stream from `streams`
    duplicateLiveStreams,    \* BOOLEAN: >=2 uncancelled stream tasks running concurrently for same block
    staleStreamOnNewHost,    \* BOOLEAN: new host established while old host's stream stayed tracked
    staleAttachCorrupted     \* BOOLEAN: pre-reconnect attach marked new epoch attached or deleted new in_flight

vars == <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
          nextStreamGen, trackedStreamGen, runningStreams, pendingStreamEnded,
          attachEpoch, attached, inFlightAttachEpoch, attachingTasks,
          zombieHostEstablished, newerStreamClobbered, duplicateLiveStreams,
          staleStreamOnNewHost, staleAttachCorrupted>>

Epochs == 1..MaxEpoch

TypeOK ==
    /\ hostState \in {"Removed", "Dialing", "Connected", "Shutdown"}
    /\ hostEpoch \in 0..MaxEpoch
    /\ establishedEpoch \in 0..MaxEpoch
    /\ inFlightDials \subseteq Epochs
    /\ pendingEstablished \subseteq Epochs
    /\ nextStreamGen \in 1..(MaxEpoch + 1)
    /\ trackedStreamGen \in 0..MaxEpoch
    /\ runningStreams \subseteq (Epochs \X Epochs \X {"Active", "Cancelling"})
    /\ pendingStreamEnded \subseteq Epochs
    /\ attachEpoch \in Epochs
    /\ attached \in BOOLEAN
    /\ inFlightAttachEpoch \in 0..MaxEpoch
    /\ attachingTasks \subseteq Epochs
    /\ zombieHostEstablished \in BOOLEAN
    /\ newerStreamClobbered \in BOOLEAN
    /\ duplicateLiveStreams \in BOOLEAN
    /\ staleStreamOnNewHost \in BOOLEAN
    /\ staleAttachCorrupted \in BOOLEAN

Init ==
    /\ hostState = "Removed"
    /\ hostEpoch = 0
    /\ establishedEpoch = 0
    /\ inFlightDials = {}
    /\ pendingEstablished = {}
    /\ nextStreamGen = 1
    /\ trackedStreamGen = 0
    /\ runningStreams = {}
    /\ pendingStreamEnded = {}
    /\ attachEpoch = 1
    /\ attached = FALSE
    /\ inFlightAttachEpoch = 0
    /\ attachingTasks = {}
    /\ zombieHostEstablished = FALSE
    /\ newerStreamClobbered = FALSE
    /\ duplicateLiveStreams = FALSE
    /\ staleStreamOnNewHost = FALSE
    /\ staleAttachCorrupted = FALSE

\* --- Host dial / connect / remove lifecycle (host_manager.rs:1230-1350, 2856-2951) ---

CmdAddHost ==
    /\ hostState # "Shutdown"
    /\ hostEpoch < MaxEpoch
    /\ LET e == hostEpoch + 1
       IN /\ hostEpoch' = e
          /\ hostState' = "Dialing"
          /\ inFlightDials' = inFlightDials \cup {e}
    /\ UNCHANGED <<establishedEpoch, pendingEstablished, nextStreamGen, trackedStreamGen,
                   runningStreams, pendingStreamEnded, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   newerStreamClobbered, duplicateLiveStreams, staleStreamOnNewHost,
                   staleAttachCorrupted>>

DialComplete(e) ==
    /\ e \in inFlightDials
    /\ inFlightDials' = inFlightDials \ {e}
    /\ IF TrackHostDialEpoch /\ (hostState = "Shutdown" \/ hostState = "Removed" \/ e # hostEpoch)
       THEN UNCHANGED pendingEstablished
       ELSE pendingEstablished' = pendingEstablished \cup {e}
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, nextStreamGen, trackedStreamGen,
                   runningStreams, pendingStreamEnded, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   newerStreamClobbered, duplicateLiveStreams, staleStreamOnNewHost,
                   staleAttachCorrupted>>

\* Helper: mark stream with given gen (or all streams of host) as Cancelling when cancel_tx fires.
CancelStreamGen(ss, g) ==
    { IF s[1] = g THEN <<s[1], s[2], "Cancelling">> ELSE s : s \in ss }

CancelHostStreams(ss, he) ==
    { IF s[2] = he THEN <<s[1], s[2], "Cancelling">> ELSE s : s \in ss }

RecvHostEstablished(e) ==
    /\ e \in pendingEstablished
    /\ pendingEstablished' = pendingEstablished \ {e}
    /\ IF TrackHostDialEpoch /\ (hostState \in {"Removed", "Shutdown"} \/ e # hostEpoch)
       THEN \* Fixed code ignores stale HostEstablished and immediately shuts down its client.
            UNCHANGED <<hostState, establishedEpoch, trackedStreamGen, runningStreams,
                        zombieHostEstablished, staleStreamOnNewHost>>
       ELSE /\ zombieHostEstablished' = (zombieHostEstablished \/ hostState \in {"Removed", "Shutdown"})
            /\ establishedEpoch' = e
            /\ hostState' = IF hostState = "Shutdown" THEN "Shutdown" ELSE "Connected"
            /\ IF TeardownStreamsOnReplace
               THEN /\ trackedStreamGen' = 0
                    /\ runningStreams' = { IF s[2] # e THEN <<s[1], s[2], "Cancelling">> ELSE s : s \in runningStreams }
                    /\ UNCHANGED staleStreamOnNewHost
               ELSE /\ staleStreamOnNewHost' =
                        (staleStreamOnNewHost \/ (trackedStreamGen # 0 /\ \E s \in runningStreams : s[1] = trackedStreamGen /\ s[2] # e))
                    /\ UNCHANGED <<trackedStreamGen, runningStreams>>
    /\ UNCHANGED <<hostEpoch, inFlightDials, nextStreamGen, pendingStreamEnded,
                   attachEpoch, attached, inFlightAttachEpoch, attachingTasks,
                   newerStreamClobbered, duplicateLiveStreams, staleAttachCorrupted>>

CmdRemoveHost ==
    /\ hostState \in {"Dialing", "Connected"}
    /\ hostState' = "Removed"
    /\ establishedEpoch' = 0
    /\ runningStreams' = CancelStreamGen(runningStreams, trackedStreamGen)
    /\ trackedStreamGen' = 0
    /\ UNCHANGED <<hostEpoch, inFlightDials, pendingEstablished, nextStreamGen,
                   pendingStreamEnded, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   newerStreamClobbered, duplicateLiveStreams, staleStreamOnNewHost,
                   staleAttachCorrupted>>

\* --- Per-block DataStream lifecycle (host_manager.rs:1282, 2204-2263) ---

CmdOpenStream ==
    /\ hostState = "Connected"
    /\ establishedEpoch # 0
    /\ trackedStreamGen = 0            \* L2211: if streams.contains_key(&key) { continue; }
    /\ nextStreamGen <= MaxEpoch
    /\ LET g == nextStreamGen
           activeUncancelled == {s \in runningStreams : s[3] = "Active"}
       IN /\ nextStreamGen' = g + 1
          /\ trackedStreamGen' = g
          /\ runningStreams' = runningStreams \cup {<<g, establishedEpoch, "Active">>}
          \* If an earlier uncancelled ("Active") stream is still running (because stale
          \* StreamEnded clobbered trackedStreamGen), we now have >= 2 active streams fighting!
          /\ duplicateLiveStreams' = (duplicateLiveStreams \/ (activeUncancelled # {}))
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   pendingStreamEnded, attachEpoch, attached, inFlightAttachEpoch,
                   attachingTasks, zombieHostEstablished, newerStreamClobbered,
                   staleStreamOnNewHost, staleAttachCorrupted>>

\* CloseBlockStream removes key from `streams` and signals cancel_tx (L2258-2262).
\* Note: the stream task transitions to "Cancelling" until StreamFinish runs!
CmdCloseStream ==
    /\ trackedStreamGen # 0
    /\ runningStreams' = CancelStreamGen(runningStreams, trackedStreamGen)
    /\ trackedStreamGen' = 0
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, pendingStreamEnded, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   newerStreamClobbered, duplicateLiveStreams, staleStreamOnNewHost,
                   staleAttachCorrupted>>

\* A running stream task exits (either naturally or after cancel_rx) and queues StreamEnded (L2231).
StreamFinish(s) ==
    /\ s \in runningStreams
    /\ runningStreams' = runningStreams \ {s}
    /\ pendingStreamEnded' = pendingStreamEnded \cup {s[1]}
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, trackedStreamGen, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   newerStreamClobbered, duplicateLiveStreams, staleStreamOnNewHost,
                   staleAttachCorrupted>>

\* run_host_manager handles InternalMsg::StreamEnded (L1282-1284).
RecvStreamEnded(g) ==
    /\ g \in pendingStreamEnded
    /\ pendingStreamEnded' = pendingStreamEnded \ {g}
    /\ IF TagStreamGeneration
       THEN \* Fixed code: only remove from `streams` if the stored generation matches `g`!
            /\ IF trackedStreamGen = g THEN trackedStreamGen' = 0 ELSE UNCHANGED trackedStreamGen
            /\ UNCHANGED newerStreamClobbered
       ELSE \* Current code L1283: unconditional `streams.remove(&key)` clobbers newer stream!
            /\ newerStreamClobbered' =
                 (newerStreamClobbered \/ (trackedStreamGen # 0 /\ trackedStreamGen # g))
            /\ trackedStreamGen' = 0
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, runningStreams, attachEpoch, attached,
                   inFlightAttachEpoch, attachingTasks, zombieHostEstablished,
                   duplicateLiveStreams, staleStreamOnNewHost, staleAttachCorrupted>>

\* --- HostAttachState concurrent attach vs reconnect clear_all (host_manager.rs:896-1028) ---

AttachBegin ==
    /\ hostState = "Connected"
    /\ ~attached
    /\ inFlightAttachEpoch = 0
    /\ inFlightAttachEpoch' = attachEpoch
    /\ attachingTasks' = attachingTasks \cup {attachEpoch}
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, trackedStreamGen, runningStreams, pendingStreamEnded,
                   attachEpoch, attached, zombieHostEstablished, newerStreamClobbered,
                   duplicateLiveStreams, staleStreamOnNewHost, staleAttachCorrupted>>

\* Non-resumed control reconnect calls `ev_attach_state.clear_all()` (L2897 -> L940).
AttachReconnectClear ==
    /\ hostState = "Connected"
    /\ attachEpoch < MaxEpoch
    /\ attachEpoch' = attachEpoch + 1
    /\ attached' = FALSE
    /\ inFlightAttachEpoch' = 0
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, trackedStreamGen, runningStreams, pendingStreamEnded,
                   attachingTasks, zombieHostEstablished, newerStreamClobbered,
                   duplicateLiveStreams, staleStreamOnNewHost, staleAttachCorrupted>>

\* `client.session_attach(session_id).await` returns Ok (L1011-1025).
AttachCompleteOk(ae) ==
    /\ ae \in attachingTasks
    /\ attachingTasks' = attachingTasks \ {ae}
    /\ IF EpochGuardAttachState
       THEN \* Fixed code: ignore stale attach result from an earlier connection epoch!
            /\ IF ae = attachEpoch
               THEN /\ attached' = TRUE
                    /\ inFlightAttachEpoch' = IF inFlightAttachEpoch = ae THEN 0 ELSE inFlightAttachEpoch
               ELSE UNCHANGED <<attached, inFlightAttachEpoch>>
            /\ UNCHANGED staleAttachCorrupted
       ELSE \* Current code L1014-1019: unconditionally inserts into `attached` AND removes `in_flight`!
            /\ staleAttachCorrupted' = (staleAttachCorrupted \/ (ae # attachEpoch))
            /\ attached' = TRUE
            /\ inFlightAttachEpoch' = 0
    /\ UNCHANGED <<hostState, hostEpoch, establishedEpoch, inFlightDials, pendingEstablished,
                   nextStreamGen, trackedStreamGen, runningStreams, pendingStreamEnded,
                   attachEpoch, zombieHostEstablished, newerStreamClobbered,
                   duplicateLiveStreams, staleStreamOnNewHost>>

Next ==
    \/ CmdAddHost
    \/ \E e \in inFlightDials : DialComplete(e)
    \/ \E e \in pendingEstablished : RecvHostEstablished(e)
    \/ CmdRemoveHost
    \/ CmdOpenStream
    \/ CmdCloseStream
    \/ \E s \in runningStreams : StreamFinish(s)
    \/ \E g \in pendingStreamEnded : RecvStreamEnded(g)
    \/ AttachBegin
    \/ AttachReconnectClear
    \/ \E ae \in attachingTasks : AttachCompleteOk(ae)

Spec == Init /\ [][Next]_vars

\* Safety promises:
NoZombieHostAfterRemove == ~zombieHostEstablished
NoNewerStreamClobbered == ~newerStreamClobbered
NoDuplicateLiveStreams == ~duplicateLiveStreams
NoStaleStreamOnNewHost == ~staleStreamOnNewHost
NoStaleAttachCorruption == ~staleAttachCorrupted

====
