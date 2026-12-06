--------------------------- MODULE CacheProgress ---------------------------
EXTENDS Sequences

CONSTANTS None, FairAdmission
Quiet == "quiet"
Noisy == {"busyA", "busyB"}
Repos == Noisy \cup {Quiet}

VARIABLES queue, worker, demand
vars == <<queue, worker, demand>>

Init ==
    /\ queue = <<>>
    /\ worker = None
    /\ demand = "idle"

Enqueue(repo) ==
    /\ Len(queue) = 0
    /\ worker # repo
    /\ queue' = Append(queue, repo)
    /\ UNCHANGED <<worker, demand>>

Request ==
    /\ demand = "idle"
    /\ demand' = "retrying"
    /\ UNCHANGED <<queue, worker>>

Admit ==
    /\ demand = "retrying"
    /\ Len(queue) = 0
    /\ worker # Quiet
    /\ queue' = Append(queue, Quiet)
    /\ demand' = "admitted"
    /\ UNCHANGED worker

Start ==
    /\ queue # <<>>
    /\ worker = None
    /\ worker' = Head(queue)
    /\ queue' = Tail(queue)
    /\ UNCHANGED demand

Finish ==
    /\ worker \in Repos
    /\ demand' = IF worker = Quiet THEN "done" ELSE demand
    /\ worker' = None
    /\ UNCHANGED queue

Next == Request \/ Admit \/ Start \/ Finish \/ \E repo \in Noisy : Enqueue(repo)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Start) /\ WF_vars(Finish)
    /\ IF FairAdmission THEN SF_vars(Admit) ELSE TRUE

AdmittedRefreshFinishes == (demand = "admitted") ~> (demand = "done")
RetryingRefreshFinishes == (demand = "retrying") ~> (demand = "done")
=============================================================================
