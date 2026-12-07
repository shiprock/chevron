---- MODULE RefreshRecovery ----
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS HasTimeout, ReapBeforeReuse, DiscardExpired, HonorBudget
Slots == 1..4
VARIABLES slots, queue, requested, reply, ticks, cached, stale, orphans
vars == <<slots, queue, requested, reply, ticks, cached, stale, orphans>>

Init ==
    /\ slots = [i \in Slots |-> "hung"]
    /\ queue = <<>>
    /\ requested = FALSE /\ reply = "none" /\ ticks = 0
    /\ cached = FALSE /\ stale = FALSE /\ orphans = {}

OfferQuiet ==
    /\ ~requested
    /\ requested' = TRUE /\ reply' = "pending"
    /\ queue' = Append(queue, "quiet")
    /\ UNCHANGED <<slots, ticks, cached, stale, orphans>>

OfferNoisy ==
    /\ \A i \in Slots : slots[i] \notin {"retry", "killingRetry"}
    /\ "retry" \notin {queue[j] : j \in DOMAIN queue}
    /\ queue' = Append(queue, "retry")
    /\ UNCHANGED <<slots, requested, reply, ticks, cached, stale, orphans>>

Dispatch(i) ==
    /\ slots[i] = "idle" /\ Len(queue) > 0
    /\ slots' = [slots EXCEPT ![i] = Head(queue)]
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<requested, reply, ticks, cached, stale, orphans>>

Expire(i) ==
    /\ HasTimeout /\ slots[i] \in {"hung", "retry"}
    /\ slots' = [slots EXCEPT ![i] =
        IF ReapBeforeReuse
        THEN IF slots[i] = "hung" THEN "killing" ELSE "killingRetry"
        ELSE "idle"]
    /\ orphans' = IF ReapBeforeReuse THEN orphans ELSE orphans \cup {i}
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale>>

Reap(i) ==
    /\ slots[i] \in {"killing", "killingRetry"}
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    \* The process may have buffered a complete result before it stalled.
    /\ stale' = (stale \/ ~DiscardExpired)
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, orphans>>

FinishQuiet(i) ==
    /\ slots[i] = "quiet"
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    /\ cached' = TRUE
    /\ reply' = IF reply = "pending" THEN "full" ELSE reply
    /\ UNCHANGED <<queue, requested, ticks, stale, orphans>>

Tick ==
    /\ reply = "pending" /\ ticks < 2
    /\ ticks' = ticks + 1
    /\ reply' = IF HonorBudget /\ ticks' = 2 THEN "branch" ELSE reply
    /\ UNCHANGED <<slots, queue, requested, cached, stale, orphans>>

DispatchAny == \E i \in Slots : Dispatch(i)
Next ==
    \/ OfferQuiet \/ OfferNoisy \/ Tick \/ DispatchAny
    \/ \E i \in Slots : Expire(i) \/ Reap(i) \/ FinishQuiet(i)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(DispatchAny) /\ WF_vars(Tick)
    /\ \A i \in Slots : WF_vars(Expire(i)) /\ WF_vars(Reap(i)) /\ WF_vars(FinishQuiet(i))

BoundedScans == Cardinality({i \in Slots : slots[i] # "idle"}) + Cardinality(orphans) <= Cardinality(Slots)
NoExpiredPublication == ~stale
CallerBudgetPreserved == ticks = 2 => reply = "branch"
HealthyRepoRecovers == requested ~> cached
====
