---- MODULE StalledRefresh ----
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS InitialStalls, ShareRequests, HonorBudget
Slots == 1..4
Quiet == "quiet"
Noisy == {"busyA", "busyB"}
Repos == Noisy \cup {Quiet}
VARIABLES slots, queue, demand, reply, elapsed
vars == <<slots, queue, demand, reply, elapsed>>

Init ==
    /\ slots = [i \in Slots |-> IF i <= InitialStalls THEN "stalled" ELSE "idle"]
    /\ queue = <<>> /\ demand = "idle"
    /\ reply = "none" /\ elapsed = 0

Queued == {queue[i] : i \in DOMAIN queue}
Running == {slots[i] : i \in Slots} \intersect Repos
HasCapacity == \E i \in Slots : slots[i] # "stalled"

OfferQuiet ==
    /\ demand = "idle"
    /\ queue' = Append(queue, Quiet)
    /\ demand' = "queued" /\ reply' = "pending"
    /\ UNCHANGED <<slots, elapsed>>

RepeatQuiet ==
    /\ demand \in {"queued", "running"}
    /\ ~ShareRequests /\ Len(queue) <= Cardinality(Repos)
    /\ queue' = Append(queue, Quiet)
    /\ UNCHANGED <<slots, demand, reply, elapsed>>

OfferNoisy(repo) ==
    /\ repo \notin Queued \cup Running
    /\ queue' = Append(queue, repo)
    /\ UNCHANGED <<slots, demand, reply, elapsed>>

Dispatch(i) ==
    /\ slots[i] = "idle" /\ Len(queue) > 0
    /\ slots' = [slots EXCEPT ![i] = Head(queue)]
    /\ queue' = Tail(queue)
    /\ demand' = IF Head(queue) = Quiet THEN "running" ELSE demand
    /\ UNCHANGED <<reply, elapsed>>

Finish(i) ==
    /\ slots[i] \in Repos
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    /\ demand' = IF slots[i] = Quiet THEN "done" ELSE demand
    /\ reply' = IF slots[i] = Quiet /\ reply = "pending" THEN "full" ELSE reply
    /\ UNCHANGED <<queue, elapsed>>

Release(i) ==
    /\ slots[i] = "stalled"
    /\ slots' = [slots EXCEPT ![i] = "idle"]
    /\ UNCHANGED <<queue, demand, reply, elapsed>>

Tick ==
    /\ reply = "pending" /\ elapsed < 2
    /\ elapsed' = elapsed + 1
    /\ reply' = IF HonorBudget /\ elapsed' = 2 THEN "branch" ELSE reply
    /\ UNCHANGED <<slots, queue, demand>>

DispatchAny == \E i \in Slots : Dispatch(i)
Next ==
    \/ OfferQuiet \/ RepeatQuiet \/ Tick \/ DispatchAny
    \/ (\E r \in Noisy : OfferNoisy(r))
    \/ (\E i \in Slots : Finish(i) \/ Release(i))

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(DispatchAny) /\ WF_vars(Tick)
    /\ (\A i \in Slots : WF_vars(Finish(i)))

UniqueRefresh ==
    /\ Len(queue) = Cardinality(Queued)
    /\ Queued \intersect Running = {}
    /\ Cardinality(Running) = Cardinality({i \in Slots : slots[i] \in Repos})

CallerEventuallyGetsReply ==
    (reply = "pending") ~> (reply \in {"branch", "full"})

QuietFinishesWithCapacity ==
    (HasCapacity /\ demand \in {"queued", "running"}) ~> (demand = "done")
====
