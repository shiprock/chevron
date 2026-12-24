---- MODULE ForegroundPrompt ----
EXTENDS Naturals

CONSTANTS Budget, ShareHelloBudget, CheckHelloDeadline, KeepFragmentDeadline, KeepLegacyDeadline
VARIABLES clock, cutoff, phase, fragments, outcome
vars == <<clock, cutoff, phase, fragments, outcome>>

Reading == {"hello", "prompt-wait", "prompt-status", "legacy-status"}
Init ==
    /\ clock = 0 /\ cutoff = Budget /\ phase = "socket"
    /\ fragments = 0 /\ outcome = "pending"

\* An absent socket triggers startup once, then the client waits for a listener.
StartDaemon ==
    /\ phase = "socket" /\ clock < cutoff
    /\ phase' = "startup"
    /\ UNCHANGED <<clock, cutoff, fragments, outcome>>

Connect ==
    /\ phase \in {"socket", "startup"} /\ clock < cutoff
    /\ phase' = "hello"
    /\ UNCHANGED <<clock, cutoff, fragments, outcome>>

\* A fragment arrives before the current read would time out, without a
\* newline. The original client only set the read timeout once per line.
ReadFragment ==
    /\ phase \in Reading /\ clock < cutoff /\ fragments < 2
    /\ fragments' = fragments + 1
    /\ cutoff' = IF KeepFragmentDeadline THEN cutoff ELSE clock + Budget
    /\ UNCHANGED <<clock, phase, outcome>>

\* The server may have written the greeting while the client was
\* descheduled. Only a greeting processed in time permits a request.
BufferHello ==
    /\ phase = "hello" /\ clock < cutoff
    /\ phase' = "buffered"
    /\ UNCHANGED <<clock, cutoff, fragments, outcome>>

FinishHello ==
    /\ phase = "buffered" /\ (~CheckHelloDeadline \/ clock < cutoff)
    /\ phase' = "prompt-wait" /\ fragments' = 0
    /\ UNCHANGED <<clock, cutoff, outcome>>

RejectHello ==
    /\ phase = "hello" /\ clock < cutoff
    /\ phase' = "done" /\ outcome' = "local-branch"
    /\ UNCHANGED <<clock, cutoff, fragments>>

\* A daemon without PROMPT_STATUS_WAIT rejects it; the client retries the
\* older prompt request on the same connection.
UsePromptStatus ==
    /\ phase = "prompt-wait" /\ clock < cutoff
    /\ phase' = "prompt-status" /\ fragments' = 0
    /\ cutoff' = IF KeepLegacyDeadline THEN cutoff ELSE clock + Budget
    /\ UNCHANGED <<clock, outcome>>

UseLegacyStatus ==
    /\ phase \in {"prompt-wait", "prompt-status"} /\ clock < cutoff
    /\ phase' = "legacy-status" /\ fragments' = 0
    /\ cutoff' = IF KeepLegacyDeadline THEN cutoff ELSE clock + Budget
    /\ UNCHANGED <<clock, outcome>>

FinishStatus ==
    /\ phase \in {"prompt-wait", "prompt-status", "legacy-status"} /\ clock < cutoff
    /\ phase' = "done"
    /\ outcome' \in IF phase = "legacy-status" THEN {"full", "local-branch"}
                      ELSE {"full", "stale", "remote-branch", "local-branch"}
    /\ UNCHANGED <<clock, cutoff, fragments>>

Tick ==
    /\ phase # "done" /\ clock < cutoff
    /\ clock' = clock + 1
    /\ UNCHANGED <<cutoff, phase, fragments, outcome>>

Expire ==
    /\ phase # "done"
    /\ clock = cutoff \/ (~ShareHelloBudget /\ phase = "hello" /\ clock = 1)
    /\ phase' = "done" /\ outcome' = "local-branch"
    /\ UNCHANGED <<clock, cutoff, fragments>>

Next ==
    \/ StartDaemon \/ Connect \/ ReadFragment \/ BufferHello \/ FinishHello \/ RejectHello
    \/ UsePromptStatus \/ UseLegacyStatus \/ FinishStatus \/ Tick \/ Expire
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Expire)

\* A rejected greeting may fall back immediately. Silence may not.
NoLateHello == clock >= Budget => ~ENABLED FinishHello
NoEarlyHelloExpiry == phase = "hello" /\ clock < Budget => ~ENABLED Expire
Completes == <> (phase = "done")
ReplyFitsBudget == outcome \in {"full", "stale", "remote-branch"} => clock < Budget
FallbackKeepsBranch == phase = "done" /\ clock >= Budget => outcome = "local-branch"
====
