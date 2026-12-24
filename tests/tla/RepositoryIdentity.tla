---- MODULE RepositoryIdentity ----
EXTENDS Integers
CONSTANTS ValidateScan, RejectUnreadable, MatchLookup, LastIdentity
VARIABLES identity, started, cached, mixed, wrongReply, falseClean
vars == <<identity, started, cached, mixed, wrongReply, falseClean>>

Init ==
    /\ identity = 0 /\ started = -1 /\ cached = -1
    /\ mixed = FALSE /\ wrongReply = FALSE /\ falseClean = FALSE

Change ==
    /\ identity < LastIdentity
    /\ identity' = identity + 1
    /\ UNCHANGED <<started, cached, mixed, wrongReply, falseClean>>

Start ==
    /\ started = -1
    /\ started' = identity
    /\ UNCHANGED <<identity, cached, mixed, wrongReply, falseClean>>

Finish(readable) ==
    /\ started # -1
    /\ started' = -1
    /\ IF (started = identity \/ ~ValidateScan) /\ (readable \/ ~RejectUnreadable)
          THEN /\ cached' = started
               /\ falseClean' = ~readable
               /\ mixed' = (started # identity)
          ELSE UNCHANGED <<cached, mixed, falseClean>>
    /\ UNCHANGED <<identity, wrongReply>>

Lookup ==
    /\ cached # -1
    /\ wrongReply' = (~MatchLookup /\ cached # identity)
    /\ UNCHANGED <<identity, started, cached, mixed, falseClean>>

Next == Change \/ Start \/ Lookup \/ \E readable \in BOOLEAN : Finish(readable)
Spec == Init /\ [][Next]_vars
NoFalseClean == ~falseClean
NoMixedScan == ~mixed
NoWrongLookup == ~wrongReply
====
