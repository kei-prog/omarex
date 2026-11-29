---- MODULE SessionViewSync ----
(***************************************************************************
 * Formal model of `SessionEntry` view revision gating, single-flight fetch,
 * error recovery, unsolicited FetchView, and server-restart epoch handling
 * (`crates/omarex/src/workspace.rs:205-304, 417-434` & `bridge/events.rs:775-836`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - ServerAdvanceRev       -> Rex server increments SessionView.revision
 *   - RecvViewChanged        -> workspace.rs:240 SessionEntry::note_view_changed
 *   - UnsolicitedFetchView   -> bridge/actions.rs:133 / events.rs:648 direct FetchView
 *   - RpcReturnOk            -> workspace.rs:260 SessionEntry::apply_view
 *   - RpcReturnFail          -> bridge/events.rs:826 SessionViewFetchFailed
 *                               -> workspace.rs:293 clear_view_fetch_in_flight
 *   - RetryNeedsRetry        -> FIXED ONLY: NeedsRetry state re-issues FetchView
 *
 * Run:
 *   npx -y everystate -config SessionViewSyncCurrent.cfg SessionViewSync.tla
 *   npx -y everystate SessionViewSync.tla
 ***************************************************************************)

EXTENDS Naturals, FiniteSets

CONSTANTS
    MaxRev,                 \* Bound on server view revisions (e.g. 3)
    MaxTransientFails,      \* Bound on transient RPC failures (e.g. 2) so liveness holds
    RetryOnFetchFail,       \* FALSE = current code (clear_view_fetch_in_flight L293 leaves
                            \*         pending_revision > applied_revision with NO retry -> livelock!)
                            \* TRUE  = fixed code (ViewSyncState::NeedsRetry reschedules fetch)
    GateUnsolicitedFetches  \* FALSE = current code (direct HostCommand::FetchView bypasses single-flight!)
                            \* TRUE  = fixed code (all FetchView requests go through ViewSyncState)

VARIABLES
    serverRev,              \* 1..MaxRev: authoritative revision on Rex server
    appliedRev,             \* 0..MaxRev: SessionEntry.applied_revision
    pendingRev,             \* 0..MaxRev: SessionEntry.pending_revision
    syncState,              \* "Idle" | "Fetching" | "NeedsRetry"
    inFlightRpcs,           \* SUBSET ((1..2) \X (1..MaxRev)) — bounded slot pool of size 2
    failCount,              \* 0..MaxTransientFails
    duplicateFetchSeen      \* BOOLEAN: >=2 FetchView RPCs in flight simultaneously

vars == <<serverRev, appliedRev, pendingRev, syncState, inFlightRpcs,
          failCount, duplicateFetchSeen>>

Revs == 1..MaxRev
Slots == 1..2

FreeSlots == Slots \ {r[1] : r \in inFlightRpcs}

TypeOK ==
    /\ serverRev \in Revs
    /\ appliedRev \in 0..MaxRev
    /\ pendingRev \in 0..MaxRev
    /\ syncState \in {"Idle", "Fetching", "NeedsRetry"}
    /\ inFlightRpcs \subseteq (Slots \X Revs)
    /\ failCount \in 0..MaxTransientFails
    /\ duplicateFetchSeen \in BOOLEAN

Init ==
    /\ serverRev = 1
    /\ appliedRev = 1
    /\ pendingRev = 1
    /\ syncState = "Idle"
    /\ inFlightRpcs = {}
    /\ failCount = 0
    /\ duplicateFetchSeen = FALSE

\* Server mutates layout/tabs and bumps revision.
ServerAdvanceRev ==
    /\ serverRev < MaxRev
    /\ serverRev' = serverRev + 1
    /\ UNCHANGED <<appliedRev, pendingRev, syncState, inFlightRpcs, failCount, duplicateFetchSeen>>

\* Control WS delivers `session_view_changed(rev)` (workspace.rs:240-251).
RecvViewChanged(r) ==
    /\ r \in Revs
    /\ r <= serverRev
    /\ r > appliedRev
    /\ r > pendingRev
    /\ pendingRev' = r
    /\ IF syncState = "Idle"
       THEN /\ FreeSlots # {}
            /\ LET slot == CHOOSE s \in FreeSlots : TRUE
               IN /\ syncState' = "Fetching"
                  /\ inFlightRpcs' = inFlightRpcs \cup {<<slot, serverRev>>}
                  /\ duplicateFetchSeen' = (duplicateFetchSeen \/ (Cardinality(inFlightRpcs) >= 1))
       ELSE UNCHANGED <<syncState, inFlightRpcs, duplicateFetchSeen>>
    /\ UNCHANGED <<serverRev, appliedRev, failCount>>

\* Unsolicited direct `HostCommand::FetchView` (actions.rs:133, events.rs:648).
UnsolicitedFetchView ==
    /\ FreeSlots # {}
    /\ LET slot == CHOOSE s \in FreeSlots : TRUE
       IN IF GateUnsolicitedFetches
          THEN /\ syncState = "Idle"
               /\ syncState' = "Fetching"
               /\ inFlightRpcs' = inFlightRpcs \cup {<<slot, serverRev>>}
               /\ duplicateFetchSeen' = (duplicateFetchSeen \/ (Cardinality(inFlightRpcs) >= 1))
          ELSE \* Current code emits FetchView WITHOUT checking/setting view_fetch_in_flight!
               /\ inFlightRpcs' = inFlightRpcs \cup {<<slot, serverRev>>}
               /\ duplicateFetchSeen' = (duplicateFetchSeen \/ (Cardinality(inFlightRpcs) >= 1))
               /\ UNCHANGED syncState
    /\ UNCHANGED <<serverRev, appliedRev, pendingRev, failCount>>

\* `session.view` RPC succeeds (workspace.rs:260-289).
RpcReturnOk(rpc) ==
    /\ rpc \in inFlightRpcs
    /\ LET rev == rpc[2]
           rem == inFlightRpcs \ {rpc}
           newApplied == IF rev >= appliedRev THEN rev ELSE appliedRev
           newPending == IF newApplied > pendingRev THEN newApplied ELSE pendingRev
       IN /\ appliedRev' = newApplied
          /\ pendingRev' = newPending
          /\ IF newPending > newApplied
             THEN \* Catch-up fetch (maybe_schedule_catchup_fetch L297-304)
                  LET slot == CHOOSE s \in (Slots \ {x[1] : x \in rem}) : TRUE
                  IN /\ syncState' = "Fetching"
                     /\ inFlightRpcs' = rem \cup {<<slot, serverRev>>}
                     /\ duplicateFetchSeen' = (duplicateFetchSeen \/ (Cardinality(rem) >= 1))
             ELSE /\ syncState' = "Idle"
                  /\ inFlightRpcs' = rem
                  /\ UNCHANGED duplicateFetchSeen
    /\ UNCHANGED <<serverRev, failCount>>

\* Transient `session.view` RPC failure (`SessionViewFetchFailed { session_not_found: false }`, events.rs:826).
RpcReturnFail(rpc) ==
    /\ rpc \in inFlightRpcs
    /\ failCount < MaxTransientFails
    /\ failCount' = failCount + 1
    /\ inFlightRpcs' = inFlightRpcs \ {rpc}
    /\ IF RetryOnFetchFail /\ pendingRev > appliedRev
       THEN syncState' = "NeedsRetry"
       ELSE \* Current code L293: clear_view_fetch_in_flight() sets Idle with pendingRev > appliedRev!
            syncState' = "Idle"
    /\ UNCHANGED <<serverRev, appliedRev, pendingRev, duplicateFetchSeen>>

\* Fixed code: NeedsRetry state re-issues single-flight FetchView.
RetryNeedsRetry ==
    /\ RetryOnFetchFail
    /\ syncState = "NeedsRetry"
    /\ FreeSlots # {}
    /\ LET slot == CHOOSE s \in FreeSlots : TRUE
       IN /\ syncState' = "Fetching"
          /\ inFlightRpcs' = inFlightRpcs \cup {<<slot, serverRev>>}
          /\ duplicateFetchSeen' = (duplicateFetchSeen \/ (Cardinality(inFlightRpcs) >= 1))
    /\ UNCHANGED <<serverRev, appliedRev, pendingRev, failCount>>

Next ==
    \/ ServerAdvanceRev
    \/ \E r \in Revs : RecvViewChanged(r)
    \/ UnsolicitedFetchView
    \/ \E rpc \in inFlightRpcs : RpcReturnOk(rpc) \/ RpcReturnFail(rpc)
    \/ RetryNeedsRetry

\* Fairness: in-flight RPCs eventually complete and retries fire.
Fairness ==
    /\ \A s \in Slots, r \in Revs : WF_vars(RpcReturnOk(<<s, r>>))
    /\ WF_vars(RetryNeedsRetry)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety promises:
AtMostOneFetchInFlight == ~duplicateFetchSeen
AppliedNeverExceedsServer == appliedRev <= serverRev

\* No wedged state: if Idle with no in-flight RPCs, appliedRev must have caught up to pendingRev!
NoWedgedPendingRevision ==
    (syncState = "Idle" /\ inFlightRpcs = {}) => (appliedRev >= pendingRev)

\* Liveness: any observed pending revision eventually converges to appliedRev >= pendingRev!
EventualViewConvergence ==
    (pendingRev > appliedRev) ~> (appliedRev >= pendingRev)

====
