--------------------------- MODULE CacheProgress ---------------------------
EXTENDS Sequences, FiniteSets

CONSTANTS None, RememberOverflow
Quiet == "quiet"
Noisy == {"busyA", "busyB", "busyC"}
Repos == Noisy \cup {Quiet}

VARIABLES queue, worker, demand, retried
vars == <<queue, worker, demand, retried>>

Init ==
    /\ queue = <<>>
    /\ worker = None
    /\ demand = "idle"
    /\ retried = FALSE

Queued == {queue[i] : i \in DOMAIN queue}
Admits == RememberOverflow \/ Len(queue) = 0

OfferNoisy(repo) ==
    /\ Admits
    /\ repo \notin Queued \cup {worker}
    /\ queue' = Append(queue, repo)
    /\ UNCHANGED <<worker, demand, retried>>

OfferQuiet ==
    /\ demand \in {"idle", "retrying"}
    /\ queue' = IF Admits THEN Append(queue, Quiet) ELSE queue
    /\ demand' = IF Admits THEN "admitted" ELSE "retrying"
    /\ retried' = ~retried
    /\ UNCHANGED worker

RetryQuiet == demand = "retrying" /\ OfferQuiet

Start ==
    /\ queue # <<>>
    /\ worker = None
    /\ worker' = Head(queue)
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<demand, retried>>

Finish ==
    /\ worker \in Repos
    /\ demand' = IF worker = Quiet THEN "done" ELSE demand
    /\ worker' = None
    /\ UNCHANGED <<queue, retried>>

Next == OfferQuiet \/ Start \/ Finish \/ \E repo \in Noisy : OfferNoisy(repo)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Start) /\ WF_vars(Finish) /\ WF_vars(RetryQuiet)

UniqueWork ==
    /\ Len(queue) = Cardinality(Queued)
    /\ worker \notin Queued
    /\ Queued \subseteq Repos

RequestedRefreshFinishes ==
    (demand \in {"retrying", "admitted"}) ~> (demand = "done")
=============================================================================
