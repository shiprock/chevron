--------------------------- MODULE CommandHistory ---------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS None, MaxQueue, Durable
Legacy == "legacy"
Current == "current"
Live == "live"
Spools == {Legacy, Current}
Starts == {"original", "duplicate"}
End == "end"
Events == Starts \cup {End}
Item(source, event) == [source |-> source, event |-> event]

VARIABLES mode, queue, spools, receipts, start, firstStart, ending,
          pendingEnd, ack, unlinked, crashed
vars == <<mode, queue, spools, receipts, start, firstStart, ending,
          pendingEnd, ack, unlinked, crashed>>

Init ==
    /\ mode = "open"
    /\ queue = <<>>
    /\ spools = [source \in Spools |-> {}]
    /\ receipts = {}
    /\ start = None
    /\ firstStart = None
    /\ ending = FALSE
    /\ pendingEnd = FALSE
    /\ ack = {}
    /\ unlinked = {}
    /\ crashed = FALSE

InQueue(item) == \E i \in DOMAIN queue : queue[i] = item

ReplayBusy ==
    \/ \E i \in DOMAIN queue : queue[i].source \in Spools
    \/ \E item \in receipts : item.source \in Spools

Admit(source, event) ==
    /\ mode = "open"
    /\ Len(queue) < MaxQueue
    /\ IF source = Live THEN TRUE ELSE event \in spools[source] /\ ~ReplayBusy
    /\ LET item == Item(source, event) IN
        /\ ~InQueue(item)
        /\ item \notin receipts
        /\ queue' = Append(queue, item)
    /\ UNCHANGED <<mode, spools, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Spool(source, event) ==
    /\ source \in Spools
    /\ Cardinality(spools[source]) < 2
    /\ spools' = [spools EXCEPT ![source] = @ \cup {event}]
    /\ UNCHANGED <<mode, queue, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Commit ==
    /\ queue # <<>>
    /\ LET item == Head(queue)
           begin == item.event \in Starts
       IN
        /\ start' = IF begin /\ start = None THEN item.event ELSE start
        /\ firstStart' = IF begin /\ firstStart = None THEN item.event ELSE firstStart
        /\ ending' = (ending \/ (begin /\ pendingEnd) \/ (~begin /\ start # None))
        /\ pendingEnd' = IF begin THEN FALSE ELSE (pendingEnd \/ start = None)
        /\ receipts' = receipts \cup {item}
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<mode, spools, ack, unlinked, crashed>>

FailedWrite ==
    /\ queue # <<>>
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<mode, spools, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

CanConfirm(item) == item \in receipts \/ (~Durable /\ InQueue(item))

Ack(event) ==
    /\ LET item == Item(Live, event) IN
        /\ CanConfirm(item)
        /\ receipts' = receipts \ {item}
    /\ ack' = ack \cup {event}
    /\ UNCHANGED <<mode, queue, spools, start, firstStart, ending, pendingEnd,
                   unlinked, crashed>>

LoseAck(event) ==
    /\ Item(Live, event) \in receipts
    /\ receipts' = receipts \ {Item(Live, event)}
    /\ UNCHANGED <<mode, queue, spools, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Unlink(source, event) ==
    /\ event \in spools[source]
    /\ LET item == Item(source, event) IN
        /\ CanConfirm(item)
        /\ receipts' = receipts \ {item}
    /\ spools' = [spools EXCEPT ![source] = @ \ {event}]
    /\ unlinked' = unlinked \cup {event}
    /\ UNCHANGED <<mode, queue, start, firstStart, ending, pendingEnd, ack, crashed>>

Close ==
    /\ mode = "open"
    /\ mode' = "draining"
    /\ UNCHANGED <<queue, spools, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Stop ==
    /\ mode = "draining"
    /\ queue = <<>>
    /\ mode' = "stopped"
    /\ UNCHANGED <<queue, spools, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Crash ==
    /\ mode \in {"open", "draining"}
    /\ ~crashed
    /\ mode' = "crashed"
    /\ crashed' = TRUE
    /\ queue' = <<>>
    /\ receipts' = {}
    /\ UNCHANGED <<spools, start, firstStart, ending, pendingEnd, ack, unlinked>>

Restart ==
    /\ mode = "crashed"
    /\ mode' = "open"
    /\ UNCHANGED <<queue, spools, receipts, start, firstStart, ending,
                   pendingEnd, ack, unlinked, crashed>>

Next ==
    \/ \E e \in Events :
          Admit(Live, e) \/ Ack(e) \/ LoseAck(e)
          \/ \E s \in Spools : Spool(s, e) \/ Admit(s, e) \/ Unlink(s, e)
    \/ Commit \/ FailedWrite \/ Close \/ Stop \/ Crash \/ Restart

Spec == Init /\ [][Next]_vars

EndRequiresStart == ending => start # None
ReplayPreservesFirstStart == start = firstStart
CommittedPairIsComplete == pendingEnd => start = None /\ ~ending
DrainEmptiesQueue == mode = "stopped" => queue = <<>>

Saved(e) == IF e = End THEN ending \/ pendingEnd ELSE start # None
AcknowledgedSurvives == \A e \in ack : Saved(e)
UnlinkedSurvives == \A e \in unlinked : Saved(e)
=============================================================================
