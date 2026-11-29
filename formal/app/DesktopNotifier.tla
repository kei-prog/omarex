---- MODULE DesktopNotifier ----
(***************************************************************************
 * Formal model of D-Bus `org.freedesktop.Notifications` async send vs signal
 * listener race (`crates/omarchy-theme/src/notify.rs`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - SendCallDbus        -> notify.rs:313-332 conn.call_method("Notify").await
 *   - SendInsertPending   -> notify.rs:339-341 pending.lock().insert(id, target)
 *   - ListenerAction      -> notify.rs:245-256 ActionInvoked signal removes id & routes click
 *   - ListenerClosed      -> notify.rs:257-263 NotificationClosed signal removes id
 *   - CloseCall           -> notify.rs:347-362 DesktopNotifier::close(id)
 *
 * Run:
 *   npx -y everystate -config DesktopNotifierCurrent.cfg DesktopNotifier.tla
 *   npx -y everystate DesktopNotifier.tla
 ***************************************************************************)

EXTENDS Naturals

CONSTANTS
    MaxNotifs,          \* Bound on notifications issued (e.g. 2)
    BufferEarlySignals  \* FALSE = current code (inserts pending AFTER Notify await, drops early signals)
                        \* TRUE  = fixed code (tracks closed/clicked early IDs or locks/correlates before reply)

VARIABLES
    nextId,             \* 1..(MaxNotifs + 1)
    \* Daemon state per id: "Unused" | "Open" | "Clicked" | "Closed"
    daemonState,        \* [1..MaxNotifs -> {"Unused", "Open", "Clicked", "Closed"}]
    \* Sender task state per id: "Idle" | "AwaitingInsert" | "Inserted"
    senderState,        \* [1..MaxNotifs -> {"Idle", "AwaitingInsert", "Inserted"}]
    \* Pending map in DesktopNotifier: SUBSET (1..MaxNotifs)
    pendingMap,
    \* Early-signal tombstone map (only used when BufferEarlySignals = TRUE):
    \* [1..MaxNotifs -> "None" | "EarlyAction" | "EarlyClosed"]
    earlySignals,
    \* Whether the click-to-focus action was delivered to action_tx
    clickDelivered,     \* SUBSET (1..MaxNotifs)
    \* Fault latches
    clickDropped,       \* BOOLEAN: user clicked open notification, click was silently lost
    zombieLeaked        \* BOOLEAN: closed notification remains stuck in pendingMap after sender settles

vars == <<nextId, daemonState, senderState, pendingMap, earlySignals,
          clickDelivered, clickDropped, zombieLeaked>>

Ids == 1..MaxNotifs

TypeOK ==
    /\ nextId \in 1..(MaxNotifs + 1)
    /\ daemonState \in [Ids -> {"Unused", "Open", "Clicked", "Closed"}]
    /\ senderState \in [Ids -> {"Idle", "AwaitingInsert", "Inserted"}]
    /\ pendingMap \subseteq Ids
    /\ earlySignals \in [Ids -> {"None", "EarlyAction", "EarlyClosed"}]
    /\ clickDelivered \subseteq Ids
    /\ clickDropped \in BOOLEAN
    /\ zombieLeaked \in BOOLEAN

Init ==
    /\ nextId = 1
    /\ daemonState = [i \in Ids |-> "Unused"]
    /\ senderState = [i \in Ids |-> "Idle"]
    /\ pendingMap = {}
    /\ earlySignals = [i \in Ids |-> "None"]
    /\ clickDelivered = {}
    /\ clickDropped = FALSE
    /\ zombieLeaked = FALSE

\* DesktopNotifier::send calls D-Bus Notify; daemon immediately allocates id and displays it
\* (notify.rs:313-337), while the caller awaits resumption before executing L339 pending.insert!
SendCallDbus ==
    /\ nextId <= MaxNotifs
    /\ LET id == nextId
       IN /\ nextId' = nextId + 1
          /\ daemonState' = [daemonState EXCEPT ![id] = "Open"]
          /\ senderState' = [senderState EXCEPT ![id] = "AwaitingInsert"]
    /\ UNCHANGED <<pendingMap, earlySignals, clickDelivered, clickDropped, zombieLeaked>>

\* Sender resumes after `.await` and executes pending.lock().insert(id, target) (notify.rs:339-341).
SendInsertPending(id) ==
    /\ senderState[id] = "AwaitingInsert"
    /\ senderState' = [senderState EXCEPT ![id] = "Inserted"]
    /\ IF BufferEarlySignals
       THEN CASE earlySignals[id] = "EarlyAction" ->
                    /\ clickDelivered' = clickDelivered \cup {id}
                    /\ earlySignals' = [earlySignals EXCEPT ![id] = "None"]
                    /\ UNCHANGED <<pendingMap, clickDropped, zombieLeaked>>
              [] earlySignals[id] = "EarlyClosed" ->
                    /\ earlySignals' = [earlySignals EXCEPT ![id] = "None"]
                    /\ UNCHANGED <<pendingMap, clickDelivered, clickDropped, zombieLeaked>>
              [] OTHER ->
                    /\ pendingMap' = pendingMap \cup {id}
                    /\ UNCHANGED <<earlySignals, clickDelivered, clickDropped, zombieLeaked>>
       ELSE \* Current code unconditionally inserts id into pendingMap even if signal already arrived!
            /\ pendingMap' = pendingMap \cup {id}
            /\ zombieLeaked' = (zombieLeaked \/ daemonState[id] \in {"Clicked", "Closed"})
            /\ UNCHANGED <<earlySignals, clickDelivered, clickDropped>>
    /\ UNCHANGED <<nextId, daemonState>>

\* User clicks notification ("default" / "open"): D-Bus emits ActionInvoked(id) (notify.rs:245-256).
ListenerAction(id) ==
    /\ daemonState[id] = "Open"
    /\ daemonState' = [daemonState EXCEPT ![id] = "Clicked"]
    /\ IF id \in pendingMap
       THEN /\ pendingMap' = pendingMap \ {id}
            /\ clickDelivered' = clickDelivered \cup {id}
            /\ UNCHANGED <<earlySignals, clickDropped>>
       ELSE IF BufferEarlySignals
            THEN /\ earlySignals' = [earlySignals EXCEPT ![id] = "EarlyAction"]
                 /\ UNCHANGED <<pendingMap, clickDelivered, clickDropped>>
            ELSE \* Current code L249: map.remove(&id) returns None -> click silently lost!
                 /\ clickDropped' = TRUE
                 /\ UNCHANGED <<pendingMap, earlySignals, clickDelivered>>
    /\ UNCHANGED <<nextId, senderState, zombieLeaked>>

\* Notification expires or is dismissed: D-Bus emits NotificationClosed(id) (notify.rs:257-263).
ListenerClosed(id) ==
    /\ daemonState[id] = "Open"
    /\ daemonState' = [daemonState EXCEPT ![id] = "Closed"]
    /\ IF id \in pendingMap
       THEN /\ pendingMap' = pendingMap \ {id}
            /\ UNCHANGED earlySignals
       ELSE IF BufferEarlySignals
            THEN /\ earlySignals' = [earlySignals EXCEPT ![id] = "EarlyClosed"]
                 /\ UNCHANGED pendingMap
            ELSE UNCHANGED <<pendingMap, earlySignals>>
    /\ UNCHANGED <<nextId, senderState, clickDelivered, clickDropped, zombieLeaked>>

Next ==
    \/ SendCallDbus
    \/ \E id \in Ids :
        \/ SendInsertPending(id)
        \/ ListenerAction(id)
        \/ ListenerClosed(id)

Fairness ==
    \A id \in Ids : WF_vars(SendInsertPending(id))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety promises:
NoDroppedNotificationClicks == ~clickDropped
NoZombiePendingEntries == ~zombieLeaked

\* Once sender finishes inserting, a closed/clicked notification is never in pendingMap.
NoClosedInPendingAfterInsert ==
    \A id \in Ids :
        (senderState[id] = "Inserted" /\ daemonState[id] \in {"Clicked", "Closed"})
            => id \notin pendingMap

\* Liveness: every clicked notification eventually delivers click-to-focus.
ClickedEventuallyFocused ==
    \A id \in Ids : (daemonState[id] = "Clicked") ~> (id \in clickDelivered)

====
