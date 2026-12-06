---- MODULE SpoolCapacity ----
EXTENDS Naturals, FiniteSets
CONSTANTS Serialized, Cap
Writers == {"older-end", "new-start"}
VARIABLES spool, admitted, attempted, dropped
vars == <<spool, admitted, attempted, dropped>>

Init ==
    /\ spool = {"older-start"}
    /\ admitted = {} /\ attempted = {} /\ dropped = {}

Check(w) ==
    /\ w \notin attempted
    /\ ~Serialized \/ admitted = {}
    /\ attempted' = attempted \cup {w}
    /\ IF Cardinality(spool) < Cap
          THEN /\ admitted' = admitted \cup {w}
               /\ UNCHANGED dropped
          ELSE /\ dropped' = dropped \cup {w}
               /\ UNCHANGED admitted
    /\ UNCHANGED spool

Publish(w) ==
    /\ w \in admitted
    /\ spool' = spool \cup {w}
    /\ admitted' = admitted \ {w}
    /\ UNCHANGED <<attempted, dropped>>

Replay(e) ==
    /\ e \in spool
    /\ spool' = spool \ {e}
    /\ UNCHANGED <<admitted, attempted, dropped>>

Next == (\E w \in Writers : Check(w) \/ Publish(w))
        \/ (\E e \in spool : Replay(e))
Spec == Init /\ [][Next]_vars
BoundedSpool == Cardinality(spool) <= Cap
====
