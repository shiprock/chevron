---- MODULE RefreshRecovery ----
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS HasTimeout, ReapBeforeReuse, DiscardExpired, HonorBudget, SingleStandby
Slots == 1..4
VARIABLES slots, queue, requested, reply, ticks, cached, stale, orphans, standby
vars == <<slots, queue, requested, reply, ticks, cached, stale, orphans, standby>>

Init ==
    /\ slots = [i \in Slots |-> "hung"]
    /\ queue = <<>>
    /\ requested = FALSE /\ reply = "none" /\ ticks = 0
    /\ cached = FALSE /\ stale = FALSE /\ orphans = {} /\ standby = 0

\* Overapproximate refill signals from prior successful scans. An idle
\* process has no repository and owns no refresh slot. Reaping it may
\* interleave with a cold dispatch.
Prepare ==
    /\ standby < (IF SingleStandby THEN 1 ELSE 2)
    /\ standby' = standby + 1
    /\ UNCHANGED <<slots, queue, requested, reply, ticks, cached, stale, orphans>>

Retire ==
    /\ standby > 0
    /\ standby' = standby - 1
    /\ UNCHANGED <<slots, queue, requested, reply, ticks, cached, stale, orphans>>

OfferQuiet ==
    /\ ~requested
    /\ requested' = TRUE /\ reply' = "pending"
    /\ queue' = Append(queue, "quiet")
    /\ UNCHANGED <<slots, ticks, cached, stale, orphans, standby>>

OfferNoisy ==
    /\ \A i \in Slots : slots[i] \notin {"retry", "killingRetry"}
    /\ "retry" \notin {queue[j] : j \in DOMAIN queue}
    /\ queue' = Append(queue, "retry")
    /\ UNCHANGED <<slots, requested, reply, ticks, cached, stale, orphans, standby>>

Dispatch(i) ==
    /\ slots[i] = "idle" /\ Len(queue) > 0
    /\ slots' = [slots EXCEPT ![i] = Head(queue)]
    /\ queue' = Tail(queue)
    /\ standby' = IF standby > 0 THEN standby - 1 ELSE 0
    /\ UNCHANGED <<requested, reply, ticks, cached, stale, orphans>>

Expire(i) ==
    /\ HasTimeout /\ slots[i] \in {"hung", "retry"}
    /\ slots' = [slots EXCEPT ![i] =
        IF ReapBeforeReuse
        THEN IF slots[i] = "hung" THEN "killing" ELSE "killingRetry"
        ELSE "idle"]
    /\ orphans' = IF ReapBeforeReuse THEN orphans ELSE orphans \cup {i}
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale, standby>>

Reap(i) ==
    /\ slots[i] \in {"killing", "killingRetry"}
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    \* The process may have buffered a complete result before it stalled.
    /\ stale' = (stale \/ ~DiscardExpired)
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, orphans, standby>>

FinishQuiet(i) ==
    /\ slots[i] = "quiet"
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    /\ cached' = TRUE
    /\ reply' = IF reply = "pending" THEN "full" ELSE reply
    /\ UNCHANGED <<queue, requested, ticks, stale, orphans, standby>>

Tick ==
    /\ reply = "pending" /\ ticks < 2
    /\ ticks' = ticks + 1
    /\ reply' = IF HonorBudget /\ ticks' = 2 THEN "branch" ELSE reply
    /\ UNCHANGED <<slots, queue, requested, cached, stale, orphans, standby>>

DispatchAny == \E i \in Slots : Dispatch(i)
Next ==
    \/ Prepare \/ Retire
    \/ OfferQuiet \/ OfferNoisy \/ Tick \/ DispatchAny
    \/ \E i \in Slots : Expire(i) \/ Reap(i) \/ FinishQuiet(i)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(DispatchAny) /\ WF_vars(Tick)
    /\ \A i \in Slots : WF_vars(Expire(i)) /\ WF_vars(Reap(i)) /\ WF_vars(FinishQuiet(i))

Active == Cardinality({i \in Slots : slots[i] # "idle"}) + Cardinality(orphans)
BoundedScans == Active <= Cardinality(Slots)
BoundedChildren == Active + standby <= Cardinality(Slots) + 1
NoExpiredPublication == ~stale
CallerBudgetPreserved == ticks = 2 => reply = "branch"
HealthyRepoRecovers == requested ~> cached
====
