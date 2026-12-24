---- MODULE CommandCache ----
EXTENDS Naturals
CONSTANTS CheckOwner, EntryLifetime
\* Two misses for the same command can finish in either order. A different
\* command in the same directory has a shorter retention period.
VARIABLES owner, running, value, age, removedFresh
vars == <<owner, running, value, age, removedFresh>>
Init ==
    /\ owner = 0 /\ running = {} /\ value = 0 /\ age = 0
    /\ removedFresh = FALSE

\* Reserve the entry before running the command. Zero means no readable value.
Begin ==
    /\ owner < 2
    /\ owner' = owner + 1 /\ running' = running \cup {owner'}
    /\ value' = 0 /\ age' = 0
    /\ UNCHANGED removedFresh

Finish(writer) ==
    /\ running' = running \ {writer}
    /\ IF writer = owner \/ ~CheckOwner
          THEN value' = writer /\ age' = 0
          ELSE UNCHANGED <<value, age>>
    /\ UNCHANGED <<owner, removedFresh>>

Tick ==
    /\ value # 0 /\ age < 2
    /\ age' = age + 1
    /\ UNCHANGED <<owner, running, value, removedFresh>>

Prune ==
    /\ value # 0 /\ age >= (IF EntryLifetime THEN 2 ELSE 1)
    /\ removedFresh' = (age < 2)
    /\ value' = 0
    /\ UNCHANGED <<owner, running, age>>

Next == Begin \/ Tick \/ Prune \/ \E writer \in running : Finish(writer)
Spec == Init /\ [][Next]_vars
NoSupersededWrite == value = 0 \/ value = owner
KeepUnexpired == ~removedFresh
====
