---------------------- MODULE PromptAndProxyLifecycle ----------------------
(*
 * Formal model of `rex.ui` PromptManager & multi-server ProxyCallPlan lifecycle:
 *   crates/tr3x-bridge/src/prompts.rs (PromptManager:544-623, PromptSession:246-468)
 *   crates/tr3x-bridge/src/perform.rs (ProxyCallPlan:499-547, authorize_principal:255-278)
 *   crates/tr3x-bridge/src/proto_bridge.rs (on_proto_prompt_*:385-405, plan_proto_remote_call:521-543)
 *   (commit 7931a4a)
 *
 * Action -> Rust code mapping:
 *   ServerRequestPrompt      -> client_prompt_requested -> PromptManager::on_prompt_requested (prompts.rs:566-577)
 *   ServerEndPrompt          -> client_prompt_ended -> PromptManager::on_prompt_ended (prompts.rs:581-592)
 *   TickClock                -> Instant::now() advancing past prompt deadline
 *   ClientCheckTimeout       -> PromptManager::check_timeout (prompts.rs:595-602)
 *   UserSubmitOrCancel       -> PromptManager::submit_enter / submit_confirm / cancel (prompts.rs:605-622)
 *   UserSubmitOtherDirect    -> PromptSession::submit_other_text called on active() (prompts.rs:453-462)
 *   ServerRequestProxyCall   -> client_call_requested -> plan_remote_call (perform.rs:520-547)
 *   ProxyRemoteReplyOk       -> ProxyCallPlan::reply_ok (perform.rs:509-511)
 *   ProxyTimeoutReplyErr     -> CLIENT_CALL_PROXY_TIMEOUT -> ProxyCallPlan::reply_error (perform.rs:514-516)
 *
 * Run:
 *   npx -y everystate -config PromptAndProxyLifecycle_Current.cfg PromptAndProxyLifecycle.tla
 *   npx -y everystate -config PromptAndProxyLifecycle_Fixed.cfg   PromptAndProxyLifecycle.tla
 *   npx -y everystate -config PromptAndProxyLifecycle_Mutated.cfg PromptAndProxyLifecycle.tla
 *
 * Bounds: Prompts = {p1, p2}, MaxClock = 2.
 *)

EXTENDS Integers

CONSTANTS
    Prompts,                   \* e.g. {p1, p2}
    MaxClock,                  \* e.g. 2
    FixAutoExpireOnRequest,    \* TRUE: on_prompt_requested expires stale active prompt before busy check
    FixCheckExpiryOnSubmit,    \* TRUE: submit_*/cancel check expiry & refuse post-deadline replies
    FixConsumeOnOtherSubmit,   \* TRUE: submit_other_text lives on PromptManager and consumes Open state
    FixProxyLinearReply        \* TRUE: ProxyCallPlan consumes self / tracks single reply atomically

VARIABLES
    clock,                     \* 0..MaxClock
    \* --- PromptManager state ---
    activePrompt,              \* "None" | p \in Prompts
    activeDeadline,            \* 0..MaxClock (valid when activePrompt # "None")
    promptState,               \* [Prompts -> "Unused" | "Open" | "Closed"]
    promptReplies,             \* [Prompts -> 0..2] (number of client.reply frames produced for prompt p)
    spuriousBusyOnExpired,     \* BOOLEAN: valid prompt rejected with `busy` when active was already expired!
    repliedAfterExpiry,        \* BOOLEAN: user submit/cancel produced a reply after deadline!
    \* --- ProxyCallPlan state (`client_call_requested`) ---
    proxyState,                \* "Idle" | "InFlight" | "Done"
    proxyRemoteReady,          \* BOOLEAN: remote server answered
    proxyTimedOut,             \* BOOLEAN: 10s CLIENT_CALL_PROXY_TIMEOUT fired
    proxyReplies               \* 0..2: number of client.reply frames sent for the proxy call_id

vars == <<
    clock, activePrompt, activeDeadline, promptState, promptReplies,
    spuriousBusyOnExpired, repliedAfterExpiry, proxyState, proxyRemoteReady,
    proxyTimedOut, proxyReplies
>>

TypeOK ==
    /\ clock \in 0..MaxClock
    /\ activePrompt \in Prompts \cup {"None"}
    /\ activeDeadline \in 0..MaxClock
    /\ promptState \in [Prompts -> {"Unused", "Open", "Closed"}]
    /\ promptReplies \in [Prompts -> 0..2]
    /\ spuriousBusyOnExpired \in BOOLEAN
    /\ repliedAfterExpiry \in BOOLEAN
    /\ proxyState \in {"Idle", "InFlight", "Done"}
    /\ proxyRemoteReady \in BOOLEAN
    /\ proxyTimedOut \in BOOLEAN
    /\ proxyReplies \in 0..2

Init ==
    /\ clock = 0
    /\ activePrompt = "None"
    /\ activeDeadline = 0
    /\ promptState = [p \in Prompts |-> "Unused"]
    /\ promptReplies = [p \in Prompts |-> 0]
    /\ spuriousBusyOnExpired = FALSE
    /\ repliedAfterExpiry = FALSE
    /\ proxyState = "Idle"
    /\ proxyRemoteReady = FALSE
    /\ proxyTimedOut = FALSE
    /\ proxyReplies = 0

\* Monotonic clock tick (Instant::now() advancing).
TickClock ==
    /\ clock < MaxClock
    /\ clock' = clock + 1
    /\ UNCHANGED <<activePrompt, activeDeadline, promptState, promptReplies,
                   spuriousBusyOnExpired, repliedAfterExpiry, proxyState,
                   proxyRemoteReady, proxyTimedOut, proxyReplies>>

\* Server pushes client_prompt_requested(call_id=p, timeout_ms=1 tick) -> on_prompt_requested (prompts.rs:566-577).
ServerRequestPrompt(p) ==
    /\ promptState[p] = "Unused"
    /\ clock < MaxClock
    /\ IF activePrompt # "None" THEN
           IF FixAutoExpireOnRequest /\ clock >= activeDeadline THEN
               \* Fixed: expire stale active prompt first, then open new prompt cleanly!
               /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed", ![p] = "Open"]
               /\ activePrompt' = p
               /\ activeDeadline' = clock + 1
               /\ UNCHANGED <<promptReplies, spuriousBusyOnExpired>>
           ELSE
               \* Busy: send immediate `busy` reply for p.
               \* BUG IN CURRENT CODE: if clock >= activeDeadline, activePrompt was ALREADY expired!
               /\ promptState' = [promptState EXCEPT ![p] = "Closed"]
               /\ promptReplies' = [promptReplies EXCEPT ![p] = @ + 1]
               /\ spuriousBusyOnExpired' = (spuriousBusyOnExpired \/ (clock >= activeDeadline))
               /\ UNCHANGED <<activePrompt, activeDeadline>>
       ELSE
           /\ activePrompt' = p
           /\ activeDeadline' = clock + 1
           /\ promptState' = [promptState EXCEPT ![p] = "Open"]
           /\ UNCHANGED <<promptReplies, spuriousBusyOnExpired>>
    /\ UNCHANGED <<clock, repliedAfterExpiry, proxyState, proxyRemoteReady,
                   proxyTimedOut, proxyReplies>>

\* Server pushes client_prompt_ended (answered by another client / timed out) -> on_prompt_ended (prompts.rs:581-592).
ServerEndPrompt(p) ==
    /\ activePrompt = p
    /\ activePrompt' = "None"
    /\ promptState' = [promptState EXCEPT ![p] = "Closed"]
    /\ UNCHANGED <<clock, activeDeadline, promptReplies, spuriousBusyOnExpired,
                   repliedAfterExpiry, proxyState, proxyRemoteReady, proxyTimedOut, proxyReplies>>

\* Periodic poll: PromptManager::check_timeout(now) (prompts.rs:595-602).
ClientCheckTimeout ==
    /\ activePrompt # "None"
    /\ clock >= activeDeadline
    /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed"]
    /\ activePrompt' = "None"
    /\ UNCHANGED <<clock, activeDeadline, promptReplies, spuriousBusyOnExpired,
                   repliedAfterExpiry, proxyState, proxyRemoteReady, proxyTimedOut, proxyReplies>>

\* User presses Enter / Ctrl+Enter / Esc -> submit_enter / submit_confirm / cancel (prompts.rs:605-622).
\* BUG IN CURRENT CODE: never checks is_expired(now) before producing a client.reply!
UserSubmitOrCancel ==
    /\ activePrompt # "None"
    /\ promptReplies[activePrompt] < 2
    /\ IF FixCheckExpiryOnSubmit /\ clock >= activeDeadline THEN
           \* Fixed: auto-dismiss expired prompt WITHOUT sending a stale client.reply!
           /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed"]
           /\ activePrompt' = "None"
           /\ UNCHANGED <<promptReplies, repliedAfterExpiry>>
       ELSE
           /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed"]
           /\ promptReplies' = [promptReplies EXCEPT ![activePrompt] = @ + 1]
           /\ repliedAfterExpiry' = (repliedAfterExpiry \/ (clock >= activeDeadline))
           /\ activePrompt' = "None"
    /\ UNCHANGED <<clock, activeDeadline, spuriousBusyOnExpired, proxyState,
                   proxyRemoteReady, proxyTimedOut, proxyReplies>>

\* Caller invokes PromptSession::submit_other_text(&self) directly on mgr.active() (prompts.rs:453-462)!
\* BUG IN CURRENT CODE: PromptSession::submit_other_text takes &self and NEVER closes PromptManager.active,
\* allowing a subsequent submit/cancel to send a SECOND client.reply for the same call_id!
UserSubmitOtherDirect ==
    /\ activePrompt # "None"
    /\ promptReplies[activePrompt] < 2
    /\ IF FixConsumeOnOtherSubmit THEN
           IF FixCheckExpiryOnSubmit /\ clock >= activeDeadline THEN
               /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed"]
               /\ activePrompt' = "None"
               /\ UNCHANGED <<promptReplies, repliedAfterExpiry>>
           ELSE
               /\ promptState' = [promptState EXCEPT ![activePrompt] = "Closed"]
               /\ promptReplies' = [promptReplies EXCEPT ![activePrompt] = @ + 1]
               /\ repliedAfterExpiry' = (repliedAfterExpiry \/ (clock >= activeDeadline))
               /\ activePrompt' = "None"
       ELSE
           \* Current code: activePrompt stays Open after producing a reply!
           /\ promptReplies' = [promptReplies EXCEPT ![activePrompt] = @ + 1]
           /\ repliedAfterExpiry' = (repliedAfterExpiry \/ (clock >= activeDeadline))
           /\ UNCHANGED <<activePrompt, promptState>>
    /\ UNCHANGED <<clock, activeDeadline, spuriousBusyOnExpired, proxyState,
                   proxyRemoteReady, proxyTimedOut, proxyReplies>>

\* ==================== MULTI-SERVER PROXY CALL ACTIONS (`perform.rs:499-547`) ====================

\* Server pushes client_call_requested -> plan_remote_call creates ProxyCallPlan.
ServerRequestProxyCall ==
    /\ proxyState = "Idle"
    /\ proxyState' = "InFlight"
    /\ UNCHANGED <<clock, activePrompt, activeDeadline, promptState, promptReplies,
                   spuriousBusyOnExpired, repliedAfterExpiry, proxyRemoteReady,
                   proxyTimedOut, proxyReplies>>

\* Remote server returns response while proxy call is in flight (or racing timeout).
ProxyRemoteReplyOk ==
    /\ proxyState = "InFlight"
    /\ ~proxyRemoteReady
    /\ proxyReplies < 2
    /\ proxyRemoteReady' = TRUE
    /\ proxyReplies' = proxyReplies + 1
    /\ proxyState' = IF FixProxyLinearReply THEN "Done" ELSE "InFlight"
    /\ UNCHANGED <<clock, activePrompt, activeDeadline, promptState, promptReplies,
                   spuriousBusyOnExpired, repliedAfterExpiry, proxyTimedOut>>

\* 10s CLIENT_CALL_PROXY_TIMEOUT fires (can race with ProxyRemoteReplyOk if plan takes &self!).
ProxyTimeoutReplyErr ==
    /\ proxyState = "InFlight"
    /\ ~proxyTimedOut
    /\ proxyReplies < 2
    /\ proxyTimedOut' = TRUE
    /\ proxyReplies' = proxyReplies + 1
    /\ proxyState' = IF FixProxyLinearReply THEN "Done" ELSE "InFlight"
    /\ UNCHANGED <<clock, activePrompt, activeDeadline, promptState, promptReplies,
                   spuriousBusyOnExpired, repliedAfterExpiry, proxyRemoteReady>>

Next ==
    \/ TickClock
    \/ \E p \in Prompts : ServerRequestPrompt(p)
    \/ \E p \in Prompts : ServerEndPrompt(p)
    \/ ClientCheckTimeout
    \/ UserSubmitOrCancel
    \/ UserSubmitOtherDirect
    \/ ServerRequestProxyCall
    \/ ProxyRemoteReplyOk
    \/ ProxyTimeoutReplyErr

\* ==================== SAFETY INVARIANTS ====================

\* Promise 1: At most one client.reply is ever produced per prompt call_id.
AtMostOneReplyPerPrompt ==
    \A p \in Prompts : promptReplies[p] <= 1

\* Promise 2: An already-expired prompt never rejects a brand-new incoming prompt with `busy`.
ExpiredPromptNeverBlocksNewPrompt == ~spuriousBusyOnExpired

\* Promise 3: Client never emits a stale reply for a prompt past its server deadline.
NoReplyAfterExpiry == ~repliedAfterExpiry

\* Promise 4: A multi-server client_call_requested proxy sends at most one client.reply.
ProxyReplyAtMostOnce == proxyReplies <= 1

\* ==================== LIVENESS ====================

Fairness ==
    /\ WF_vars(ClientCheckTimeout)
    /\ WF_vars(ProxyTimeoutReplyErr)

Spec == Init /\ [][Next]_vars /\ Fairness

EventuallyProxyResolves == (proxyState = "InFlight") ~> (proxyState = "Done")

=============================================================================
