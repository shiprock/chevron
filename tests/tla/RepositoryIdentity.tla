---- MODULE RepositoryIdentity ----
EXTENDS Integers
CONSTANTS ValidateScan, MatchLookup, LastIdentity
VARIABLES identity, started, cached, mixed, wrongReply
vars == <<identity, started, cached, mixed, wrongReply>>

Init ==
    /\ identity = 0 /\ started = -1 /\ cached = -1
    /\ mixed = FALSE /\ wrongReply = FALSE

Change ==
    /\ identity < LastIdentity
    /\ identity' = identity + 1
    /\ UNCHANGED <<started, cached, mixed, wrongReply>>

Start ==
    /\ started = -1
    /\ started' = identity
    /\ UNCHANGED <<identity, cached, mixed, wrongReply>>

Finish ==
    /\ started # -1
    /\ started' = -1
    /\ IF started = identity \/ ~ValidateScan
          THEN /\ cached' = started
               /\ mixed' = (started # identity)
          ELSE UNCHANGED <<cached, mixed>>
    /\ UNCHANGED <<identity, wrongReply>>

Lookup ==
    /\ cached # -1
    /\ wrongReply' = (~MatchLookup /\ cached # identity)
    /\ UNCHANGED <<identity, started, cached, mixed>>

Next == Change \/ Start \/ Finish \/ Lookup
Spec == Init /\ [][Next]_vars
NoMixedScan == ~mixed
NoWrongLookup == ~wrongReply
====
