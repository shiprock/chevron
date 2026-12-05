--------------------------- MODULE CommandHistory ---------------------------
EXTENDS Naturals, Sequences

CONSTANTS Ids, Payloads, None, MaxQueue, MaxSpool

VARIABLES mode, queue, spool, ingestPending, starts, firstStart, ends,
          acknowledged, admitted, attempted, unlinked, crashed
vars == <<mode, queue, spool, ingestPending, starts, firstStart, ends,
          acknowledged, admitted, attempted, unlinked, crashed>>

Starts == [kind : {"start"}, id : Ids, payload : Payloads]
Ends == [kind : {"end"}, id : Ids, payload : Payloads]
Events == Starts \cup Ends

Init ==
    /\ mode = "open"
    /\ queue = <<>>
    /\ spool = <<>>
    /\ ingestPending = FALSE
    /\ starts = [id \in Ids |-> None]
    /\ firstStart = [id \in Ids |-> None]
    /\ ends = [id \in Ids |-> None]
    /\ acknowledged = {}
    /\ admitted = {}
    /\ attempted = {}
    /\ unlinked = {}
    /\ crashed = FALSE

SpoolContainsStart(id) ==
    \E i \in DOMAIN spool : spool[i].kind = "start" /\ spool[i].id = id

Accept(e) ==
    /\ mode = "open"
    /\ Len(queue) < MaxQueue
    /\ e.kind = "start" \/ ~SpoolContainsStart(e.id)
    /\ queue' = Append(queue, e)
    /\ acknowledged' = acknowledged \cup {e}
    /\ admitted' = admitted \cup {e}
    /\ UNCHANGED <<mode, spool, ingestPending, starts, firstStart, ends,
                   attempted, unlinked, crashed>>

Spool(e) ==
    /\ Len(spool) < MaxSpool
    /\ spool' = Append(spool, e)
    /\ UNCHANGED <<mode, queue, ingestPending, starts, firstStart, ends,
                   acknowledged, admitted, attempted, unlinked, crashed>>

EnqueueSpool ==
    /\ mode = "open"
    /\ spool # <<>>
    /\ ~ingestPending
    /\ Len(queue) < MaxQueue
    /\ queue' = Append(queue, Head(spool))
    /\ ingestPending' = TRUE
    /\ admitted' = admitted \cup {Head(spool)}
    /\ UNCHANGED <<mode, spool, starts, firstStart, ends,
                   acknowledged, attempted, unlinked, crashed>>

UnlinkSpool ==
    /\ ingestPending
    /\ spool' = Tail(spool)
    /\ ingestPending' = FALSE
    /\ unlinked' = unlinked \cup {Head(spool)}
    /\ UNCHANGED <<mode, queue, starts, firstStart, ends,
                   acknowledged, admitted, attempted, crashed>>

Persist ==
    /\ queue # <<>>
    /\ LET e == Head(queue) IN
        /\ starts' =
            IF e.kind = "start" /\ starts[e.id] = None
            THEN [starts EXCEPT ![e.id] = e.payload]
            ELSE starts
        /\ firstStart' =
            IF e.kind = "start" /\ firstStart[e.id] = None
            THEN [firstStart EXCEPT ![e.id] = e.payload]
            ELSE firstStart
        /\ ends' =
            IF e.kind = "end" /\ starts[e.id] # None
            THEN [ends EXCEPT ![e.id] = e.payload]
            ELSE ends
        /\ attempted' = attempted \cup {e}
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<mode, spool, ingestPending, acknowledged, admitted,
                   unlinked, crashed>>

CloseIntake ==
    /\ mode = "open"
    /\ mode' = "draining"
    /\ UNCHANGED <<queue, spool, ingestPending, starts, firstStart, ends,
                   acknowledged, admitted, attempted, unlinked, crashed>>

FinishDrain ==
    /\ mode = "draining"
    /\ queue = <<>>
    /\ ~ingestPending
    /\ mode' = "stopped"
    /\ UNCHANGED <<queue, spool, ingestPending, starts, firstStart, ends,
                   acknowledged, admitted, attempted, unlinked, crashed>>

Crash ==
    /\ mode \in {"open", "draining"}
    /\ ~crashed
    /\ mode' = "crashed"
    /\ crashed' = TRUE
    /\ queue' = <<>>
    /\ ingestPending' = FALSE
    /\ admitted' = {}
    /\ attempted' = {}
    /\ UNCHANGED <<spool, starts, firstStart, ends, acknowledged, unlinked>>

Restart ==
    /\ mode = "crashed"
    /\ mode' = "open"
    /\ UNCHANGED <<queue, spool, ingestPending, starts, firstStart, ends,
                   acknowledged, admitted, attempted, unlinked, crashed>>

Next ==
    \/ \E e \in Events : Accept(e) \/ Spool(e)
    \/ EnqueueSpool \/ UnlinkSpool \/ Persist \/ CloseIntake
    \/ FinishDrain \/ Crash \/ Restart

Spec == Init /\ [][Next]_vars

EndRequiresStart == \A id \in Ids : ends[id] # None => starts[id] # None
ReplayPreservesFirstStart == starts = firstStart
DrainAttemptsAllAdmitted == mode = "stopped" => admitted \subseteq attempted

RecoverableStart(e) ==
    \/ starts[e.id] # None
    \/ \E i \in DOMAIN queue : queue[i] = e
    \/ \E i \in DOMAIN spool : spool[i] = e

AcknowledgedStartsSurvive ==
    \A e \in acknowledged \cap Starts : RecoverableStart(e)

UnlinkedStartsSurvive ==
    \A e \in unlinked \cap Starts : RecoverableStart(e)
=============================================================================
