---- MODULE RepositoryIdentity ----
EXTENDS Integers
CONSTANTS ValidateScan, RejectUnreadable, MatchLookup, LastIdentity,
          CountStructural, CountIntent, CheckDriver, CheckWorktree, CheckMode, CheckBytes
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

\* A readable index can still yield a false clean answer. Empty intent
\* entries have only the index-new flag. Filters may hide content deltas,
\* but cannot explain a missing file or a change in its type.
Cases == {"unreadable", "clean", "modified", "filteredDelete", "filteredType",
          "emptyIntent", "modifiedIntent", "noDriver",
          "filteredEdit", "filteredTouch", "coldEdit", "filteredMode", "smudgedCheckout"}
\* Raw bytes alone cannot distinguish an unchanged smudged checkout
\* from an edit. The former still matches the index stat information.
Filtered(kind) == kind \in {"filteredEdit", "filteredTouch", "coldEdit", "filteredMode", "smudgedCheckout"}
IndexStatMatches(kind) == kind \in {"smudgedCheckout", "filteredMode"}
Verified(kind) == kind = "filteredTouch" \/ (~CheckBytes /\ kind = "filteredEdit")
ModeMatches(kind) == kind # "filteredMode"

Modified(kind) ==
    IF kind \in {"emptyIntent", "modifiedIntent"}
    THEN CountIntent \/ kind = "modifiedIntent"
    ELSE \/ kind = "modified"
         \/ (Filtered(kind) /\ ((CheckWorktree /\ ~IndexStatMatches(kind) /\ ~Verified(kind))
                                 \/ (CheckMode /\ ~ModeMatches(kind))))
         \/ (CheckDriver /\ kind = "noDriver")
         \/ (CountStructural /\ kind \in {"filteredDelete", "filteredType"})

Finish(kind) ==
    /\ started # -1
    /\ started' = -1
    /\ IF (started = identity \/ ~ValidateScan) /\ (kind # "unreadable" \/ ~RejectUnreadable)
          THEN /\ cached' = started
               /\ falseClean' = (kind \notin {"clean", "smudgedCheckout", "filteredTouch"} /\ ~Modified(kind))
               /\ mixed' = (started # identity)
          ELSE UNCHANGED <<cached, mixed, falseClean>>
    /\ UNCHANGED <<identity, wrongReply>>

Lookup ==
    /\ cached # -1
    /\ wrongReply' = (~MatchLookup /\ cached # identity)
    /\ UNCHANGED <<identity, started, cached, mixed, falseClean>>

Next == Change \/ Start \/ Lookup \/ \E kind \in Cases : Finish(kind)
Spec == Init /\ [][Next]_vars
SmudgedCheckoutClean == ~Modified("smudgedCheckout") /\ ~Modified("filteredTouch")
NoFalseClean == ~falseClean
NoMixedScan == ~mixed
NoWrongLookup == ~wrongReply
====
