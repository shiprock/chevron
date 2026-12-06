------------------------------ MODULE ColdWaiters ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANT ReclaimExpired
Old == {"first", "second"}
New == "new"
VARIABLES slots, expired, asked, finished, notified
vars == <<slots, expired, asked, finished, notified>>

Init ==
    /\ slots = Old
    /\ expired = {}
    /\ asked = FALSE
    /\ finished = FALSE
    /\ notified = FALSE

Expire(caller) ==
    /\ caller \in Old \ expired
    /\ expired' = expired \cup {caller}
    /\ UNCHANGED <<slots, asked, finished, notified>>

Ask ==
    /\ ~asked /\ ~finished
    /\ expired # {}
    /\ LET active == IF ReclaimExpired THEN slots \ expired ELSE slots IN
           slots' = IF Cardinality(active) < Cardinality(Old)
                    THEN active \cup {New} ELSE active
    /\ asked' = TRUE
    /\ UNCHANGED <<expired, finished, notified>>

Complete ==
    /\ asked /\ ~finished
    /\ finished' = TRUE
    /\ notified' = (New \in slots)
    /\ slots' = {}
    /\ UNCHANGED <<expired, asked>>

Next == Ask \/ Complete \/ \E caller \in Old : Expire(caller)
Spec == Init /\ [][Next]_vars /\ WF_vars(Complete)

SlotsStayBounded == Cardinality(slots) <= Cardinality(Old)
NewCallerReceivesSnapshot == asked ~> notified
=============================================================================
