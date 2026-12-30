---- MODULE RefreshRecovery ----
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS HasTimeout, ReapBeforeReuse, DiscardExpired, HonorBudget, SingleStandby, CheckLaunchBudget, ReportUnwind
Slots == 1..4
VARIABLES slots, queue, requested, reply, ticks, cached, stale, orphans, standby, stuck
vars == <<slots, queue, requested, reply, ticks, cached, stale, orphans, standby, stuck>>

Init ==
    \* Slots are interchangeable. Cover zero through four permanently
    \* blocked children without assuming that a kill always makes progress.
    /\ stuck \in {1..n : n \in 0..Cardinality(Slots)}
    /\ slots \in [Slots -> {"hung", "launching"}]
    /\ queue = <<>>
    /\ requested = FALSE /\ reply = "none" /\ ticks = 0
    /\ cached = FALSE /\ stale = FALSE /\ orphans = {} /\ standby = 0

\* Overapproximate refill signals from prior successful scans. An idle
\* process has no repository and owns no refresh slot. Reaping it may
\* interleave with a cold dispatch.
Prepare ==
    /\ standby < (IF SingleStandby THEN 1 ELSE 2)
    /\ standby' = standby + 1
    /\ UNCHANGED <<slots, queue, requested, reply, ticks, cached, stale, orphans, stuck>>

Retire ==
    /\ standby > 0
    /\ standby' = standby - 1
    /\ UNCHANGED <<slots, queue, requested, reply, ticks, cached, stale, orphans, stuck>>

OfferQuiet ==
    /\ ~requested
    /\ requested' = TRUE /\ reply' = "pending"
    /\ queue' = Append(queue, "quiet")
    /\ UNCHANGED <<slots, ticks, cached, stale, orphans, standby, stuck>>

OfferNoisy ==
    /\ \A i \in Slots : slots[i] \notin {"retry", "killingRetry"}
    /\ "retry" \notin {queue[j] : j \in DOMAIN queue}
    /\ queue' = Append(queue, "retry")
    /\ UNCHANGED <<slots, requested, reply, ticks, cached, stale, orphans, standby, stuck>>

Dispatch(i) ==
    /\ slots[i] = "idle" /\ Len(queue) > 0
    /\ slots' = [slots EXCEPT ![i] = Head(queue)]
    /\ queue' = Tail(queue)
    /\ standby' = IF standby > 0 THEN standby - 1 ELSE 0
    /\ UNCHANGED <<requested, reply, ticks, cached, stale, orphans, stuck>>

ExpireLaunch(i) ==
    /\ HasTimeout /\ slots[i] = "launching"
    /\ slots' = [slots EXCEPT ![i] = "expiredLaunch"]
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale, orphans, standby, stuck>>

\* Acquiring the spawn lock does not renew a launch ticket. If the
\* lock never becomes available the supervisor still owns the permit.
ResumeLaunch(i) ==
    /\ i \notin stuck /\ slots[i] = "expiredLaunch"
    /\ slots' = [slots EXCEPT ![i] = IF CheckLaunchBudget THEN "idle" ELSE "late"]
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale, orphans, standby, stuck>>

Expire(i) ==
    /\ HasTimeout /\ slots[i] \in {"hung", "retry"}
    /\ slots' = [slots EXCEPT ![i] =
        IF ReapBeforeReuse
        THEN IF slots[i] = "hung" THEN "killing" ELSE "killingRetry"
        ELSE "idle"]
    /\ orphans' = IF ReapBeforeReuse THEN orphans ELSE orphans \cup {i}
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale, standby, stuck>>

Reap(i) ==
    /\ i \notin stuck
    /\ slots[i] \in {"killing", "killingRetry"}
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    \* The process may have buffered a complete result before it stalled.
    /\ stale' = (stale \/ ~DiscardExpired)
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, orphans, standby, stuck>>

\* An unwind after a failed launch or child cleanup reports a failed
\* scan. An unreaped child cannot reach this point.
Unwind(i) ==
    /\ i \notin stuck
    /\ slots[i] \in {"expiredLaunch", "killing", "killingRetry"}
    /\ slots' = [slots EXCEPT ![i] = IF ReportUnwind THEN "idle" ELSE "lost"]
    /\ UNCHANGED <<queue, requested, reply, ticks, cached, stale, orphans, standby, stuck>>

FinishQuiet(i) ==
    /\ slots[i] = "quiet"
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    /\ cached' = TRUE
    /\ reply' = IF reply = "pending" THEN "full" ELSE reply
    /\ UNCHANGED <<queue, requested, ticks, stale, orphans, standby, stuck>>

Tick ==
    /\ reply = "pending" /\ ticks < 2
    /\ ticks' = ticks + 1
    /\ reply' \in IF HonorBudget /\ ticks' = 2 THEN {"branch", "omit"} ELSE {reply}
    /\ UNCHANGED <<slots, queue, requested, cached, stale, orphans, standby, stuck>>

DispatchAny == \E i \in Slots : Dispatch(i)
Next ==
    \/ Prepare \/ Retire
    \/ OfferQuiet \/ OfferNoisy \/ Tick \/ DispatchAny
    \/ \E i \in Slots : Expire(i) \/ Reap(i) \/ Unwind(i) \/ FinishQuiet(i) \/ ExpireLaunch(i) \/ ResumeLaunch(i)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(DispatchAny) /\ WF_vars(Tick)
    /\ \A i \in Slots : WF_vars(ExpireLaunch(i)) /\ WF_vars(ResumeLaunch(i))
    /\ \A i \in Slots : WF_vars(Expire(i)) /\ WF_vars(Reap(i)) /\ WF_vars(FinishQuiet(i))

Active == Cardinality({i \in Slots : slots[i] # "idle"}) + Cardinality(orphans)
BoundedScans == Active <= Cardinality(Slots)
BoundedChildren == Active + standby <= Cardinality(Slots) + 1
NoLostPermit == \A i \in Slots : slots[i] # "lost"
NoExpiredPublication == ~stale
NoExpiredLaunch == \A i \in Slots : slots[i] # "late"
CallerBudgetPreserved == ticks = 2 => reply \in {"branch", "omit"}
StuckSlotsRetained == \A i \in stuck : slots[i] \in {"hung", "killing", "launching", "expiredLaunch"}
CallerReturns == requested ~> (reply \in {"branch", "omit", "full"})
HealthyRepoRecovers == (stuck # Slots) => (requested ~> cached)
====
