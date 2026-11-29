---- MODULE ThemeWatcher ----
(***************************************************************************
 * Formal model of omarchy-theme live filesystem theme watcher
 * (`crates/omarchy-theme/src/watcher.rs`) and Hyprland IPC rounding watcher
 * (`crates/omarchy-theme/src/hyprland.rs`).
 *
 * Confirmed against commit: 7931a4a
 *
 * Source mapping:
 *   - StartupLoadFirst / StartupArmAfterLoad -> watcher.rs:74,89 (load BEFORE rearm_watches)
 *   - FsAtomicThemeSwap                      -> external `omarchy-theme-set` symlink swap
 *   - FsSwapToDanglingTarget / FsMaterialize -> symlink points to target dir created asynchronously
 *                                               (watcher.rs:181,186 skips unwatched dangling target!)
 *   - DebounceStart / DebounceExpire         -> watcher.rs:104-120 debounce loop
 *   - ReloadAndEmit / RetryReload            -> watcher.rs:125-140 load_from_omarchy_dir
 *   - HyprDisconnect / HyprConfigReload      -> hyprland.rs:133-178 socket2 reconnect loop
 *   - HyprReconnect                          -> hyprland.rs:133-141 reconnect WITHOUT re-querying!
 *
 * Run:
 *   npx -y everystate -config ThemeWatcherCurrent.cfg ThemeWatcher.tla
 *   npx -y everystate ThemeWatcher.tla
 ***************************************************************************)

EXTENDS Naturals

CONSTANTS
    MaxVersion,          \* Bound on distinct valid theme/rounding versions (e.g. 2)
    ArmBeforeLoad,       \* FALSE = current code (watcher.rs:74 loads BEFORE rearm_watches at L89)
                         \* TRUE  = fixed code (arm inotify watches BEFORE initial load)
    RetryOnTransientErr, \* FALSE = current code (watcher.rs:133 ignores Err; dangling target misses inotify!)
                         \* TRUE  = fixed code (schedule bounded retry + rearm after transient Err)
    RequeryHyprOnConnect \* FALSE = current code (hyprland.rs:133-141 reconnects WITHOUT calling query_rounding!)
                         \* TRUE  = fixed code (query_rounding immediately upon every socket2 connect/reconnect)

VARIABLES
    \* Filesystem theme watcher (`watcher.rs`)
    diskState,           \* "Valid" | "DanglingTarget" (symlink points to not-yet-created dir outside current/)
    diskVer,             \* 1..MaxVersion
    pendingVer,          \* 0..MaxVersion
    watchesArmed,        \* BOOLEAN: watches covering current_dir
    rawNotified,         \* BOOLEAN: pending wakeup in raw_rx
    watcherPhase,        \* "Init" | "LoadedInit" | "ArmedInit" | "Idle" | "Debouncing" | "Reloading" | "RetryWait"
    lastPalette,         \* 0..MaxVersion
    emittedPalette,      \* 0..MaxVersion

    \* Hyprland IPC rounding watcher (`hyprland.rs`)
    hyprRounding,        \* 1..MaxVersion (authoritative Hyprland `decoration:rounding`)
    hyprConnected,       \* BOOLEAN: socket2 connected
    hyprReloadQueued,    \* BOOLEAN: `configreloaded>>` line buffered on socket2
    emittedRounding      \* 1..MaxVersion (latest rounding delivered to UI)

vars == <<diskState, diskVer, pendingVer, watchesArmed, rawNotified,
          watcherPhase, lastPalette, emittedPalette,
          hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

Versions == 1..MaxVersion

TypeOK ==
    /\ diskState \in {"Valid", "DanglingTarget"}
    /\ diskVer \in Versions
    /\ pendingVer \in 0..MaxVersion
    /\ watchesArmed \in BOOLEAN
    /\ rawNotified \in BOOLEAN
    /\ watcherPhase \in {"Init", "LoadedInit", "ArmedInit", "Idle", "Debouncing",
                         "Reloading", "RetryWait"}
    /\ lastPalette \in 0..MaxVersion
    /\ emittedPalette \in 0..MaxVersion
    /\ hyprRounding \in Versions
    /\ hyprConnected \in BOOLEAN
    /\ hyprReloadQueued \in BOOLEAN
    /\ emittedRounding \in Versions

Init ==
    /\ diskState = "Valid"
    /\ diskVer = 1
    /\ pendingVer = 0
    /\ watchesArmed = FALSE
    /\ rawNotified = FALSE
    /\ watcherPhase = "Init"
    /\ lastPalette = 0
    /\ emittedPalette = 0
    /\ hyprRounding = 1
    /\ hyprConnected = FALSE
    /\ hyprReloadQueued = FALSE
    /\ emittedRounding = 1

\* --- Theme watcher startup (watcher.rs:74-93) ---

StartupLoadFirst ==
    /\ ~ArmBeforeLoad
    /\ watcherPhase = "Init"
    /\ LET loaded == IF diskState = "Valid" THEN diskVer ELSE 1
       IN /\ lastPalette' = loaded
          /\ emittedPalette' = loaded
          /\ watcherPhase' = "LoadedInit"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

StartupArmAfterLoad ==
    /\ ~ArmBeforeLoad
    /\ watcherPhase = "LoadedInit"
    /\ watchesArmed' = TRUE
    /\ watcherPhase' = "Idle"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, rawNotified, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

StartupArmFirst ==
    /\ ArmBeforeLoad
    /\ watcherPhase = "Init"
    /\ watchesArmed' = TRUE
    /\ watcherPhase' = "ArmedInit"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, rawNotified, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

StartupLoadAfterArm ==
    /\ ArmBeforeLoad
    /\ watcherPhase = "ArmedInit"
    /\ IF diskState = "Valid"
       THEN /\ lastPalette' = diskVer
            /\ emittedPalette' = diskVer
            /\ watcherPhase' = "Idle"
       ELSE /\ lastPalette' = 1
            /\ emittedPalette' = 1
            /\ watcherPhase' = IF RetryOnTransientErr THEN "RetryWait" ELSE "Idle"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

\* --- Filesystem theme mutations ---

FsAtomicThemeSwap ==
    /\ diskState = "Valid"
    /\ diskVer < MaxVersion
    /\ diskVer' = diskVer + 1
    /\ rawNotified' = IF watchesArmed THEN TRUE ELSE rawNotified
    /\ UNCHANGED <<diskState, pendingVer, watchesArmed, watcherPhase, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

\* Symlink `current/theme` swapped to target dir outside `current/` whose `colors.toml`
\* is not created yet: fires inotify on `current/` now, but `candidate_watch_paths` (L181,186)
\* cannot watch the non-existent target dir!
FsSwapToDanglingTarget ==
    /\ diskState = "Valid"
    /\ diskVer < MaxVersion
    /\ diskState' = "DanglingTarget"
    /\ pendingVer' = diskVer + 1
    /\ rawNotified' = IF watchesArmed THEN TRUE ELSE rawNotified
    /\ UNCHANGED <<diskVer, watchesArmed, watcherPhase, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

\* Target dir + `colors.toml` materialize outside `current/` (so NO inotify event fires on `current/`!).
FsMaterializeTarget ==
    /\ diskState = "DanglingTarget"
    /\ diskState' = "Valid"
    /\ diskVer' = pendingVer
    /\ pendingVer' = 0
    /\ UNCHANGED <<watchesArmed, rawNotified, watcherPhase, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

\* --- Theme watcher loop (watcher.rs:101-143) ---

DebounceStart ==
    /\ watcherPhase = "Idle"
    /\ rawNotified = TRUE
    /\ rawNotified' = FALSE
    /\ watcherPhase' = "Debouncing"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, lastPalette, emittedPalette,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

DebounceExpire ==
    /\ watcherPhase = "Debouncing"
    /\ watcherPhase' = "Reloading"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, lastPalette,
                   emittedPalette, hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

ReloadAndEmit ==
    /\ watcherPhase = "Reloading"
    /\ IF diskState = "Valid"
       THEN /\ lastPalette' = diskVer
            /\ emittedPalette' = diskVer
            /\ watcherPhase' = "Idle"
       ELSE /\ UNCHANGED <<lastPalette, emittedPalette>>
            /\ watcherPhase' = IF RetryOnTransientErr THEN "RetryWait" ELSE "Idle"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified,
                   hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

RetryReload ==
    /\ RetryOnTransientErr
    /\ watcherPhase = "RetryWait"
    /\ watcherPhase' = "Reloading"
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, lastPalette,
                   emittedPalette, hyprRounding, hyprConnected, hyprReloadQueued, emittedRounding>>

\* --- Hyprland `.socket2.sock` rounding watcher (hyprland.rs:110-182) ---

HyprConnect ==
    /\ ~hyprConnected
    /\ hyprConnected' = TRUE
    /\ IF RequeryHyprOnConnect
       THEN emittedRounding' = hyprRounding
       ELSE UNCHANGED emittedRounding \* Current code L133-141 never re-queries rounding on (re)connect!
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, watcherPhase,
                   lastPalette, emittedPalette, hyprRounding, hyprReloadQueued>>

HyprDisconnect ==
    /\ hyprConnected
    /\ hyprConnected' = FALSE
    /\ hyprReloadQueued' = FALSE
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, watcherPhase,
                   lastPalette, emittedPalette, hyprRounding, emittedRounding>>

HyprConfigReload ==
    /\ hyprRounding < MaxVersion
    /\ hyprRounding' = hyprRounding + 1
    /\ hyprReloadQueued' = IF hyprConnected THEN TRUE ELSE FALSE
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, watcherPhase,
                   lastPalette, emittedPalette, hyprConnected, emittedRounding>>

HyprHandleReloadEvent ==
    /\ hyprConnected
    /\ hyprReloadQueued
    /\ hyprReloadQueued' = FALSE
    /\ emittedRounding' = hyprRounding
    /\ UNCHANGED <<diskState, diskVer, pendingVer, watchesArmed, rawNotified, watcherPhase,
                   lastPalette, emittedPalette, hyprRounding, hyprConnected>>

Next ==
    \/ StartupLoadFirst
    \/ StartupArmAfterLoad
    \/ StartupArmFirst
    \/ StartupLoadAfterArm
    \/ FsAtomicThemeSwap
    \/ FsSwapToDanglingTarget
    \/ FsMaterializeTarget
    \/ DebounceStart
    \/ DebounceExpire
    \/ ReloadAndEmit
    \/ RetryReload
    \/ HyprConnect
    \/ HyprDisconnect
    \/ HyprConfigReload
    \/ HyprHandleReloadEvent

Fairness ==
    /\ WF_vars(StartupLoadFirst)
    /\ WF_vars(StartupArmAfterLoad)
    /\ WF_vars(StartupArmFirst)
    /\ WF_vars(StartupLoadAfterArm)
    /\ WF_vars(FsMaterializeTarget)
    /\ WF_vars(DebounceStart)
    /\ WF_vars(DebounceExpire)
    /\ WF_vars(ReloadAndEmit)
    /\ WF_vars(RetryReload)
    /\ WF_vars(HyprConnect)
    /\ WF_vars(HyprHandleReloadEvent)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety promises:
NeverEmitFutureVersion ==
    /\ emittedPalette <= diskVer
    /\ emittedRounding <= hyprRounding

EmittedMatchesLast ==
    emittedPalette = lastPalette

\* Liveness promises:
EventuallyThemeSynced ==
    []<> (diskState = "Valid" /\ emittedPalette = diskVer)

EventuallyRoundingSynced ==
    []<> (hyprConnected /\ emittedRounding = hyprRounding)

====
