---- MODULE SpoolReservations ----
EXTENDS Naturals, FiniteSets
CONSTANTS Cap, Lease, ReserveAtStart, PreserveOnRestart, ConsumeSlot, ReapExpired
Ids == {"long", "other"}
None == "none"
VARIABLES starts, ends, slots, age, writer, attempted, accepted, abandoned,
          ended, refused, protected, committedEnd, filler, alive, restarted
vars == <<starts, ends, slots, age, writer, attempted, accepted, abandoned,
          ended, refused, protected, committedEnd, filler, alive, restarted>>

Init ==
    /\ starts = {} /\ ends = {} /\ slots = {}
    /\ age = [id \in Ids |-> 0]
    /\ writer = None /\ attempted = {} /\ accepted = {} /\ abandoned = {}
    /\ ended = {} /\ refused = {} /\ protected = {} /\ committedEnd = {}
    /\ filler = 0 /\ alive = TRUE /\ restarted = FALSE

Used == Cardinality(starts) + Cardinality(ends) + Cardinality(slots) + filler

ClaimStart(id) ==
    /\ writer = None /\ id \notin attempted
    /\ Used + (IF ReserveAtStart THEN 2 ELSE 1) <= Cap
    /\ writer' = id /\ attempted' = attempted \cup {id}
    /\ slots' = IF ReserveAtStart THEN slots \cup {id} ELSE slots
    /\ UNCHANGED <<starts, ends, age, accepted, abandoned, ended, refused,
                   protected, committedEnd, filler, alive, restarted>>

PublishStart ==
    /\ writer \in Ids
    /\ starts' = starts \cup {writer} /\ accepted' = accepted \cup {writer}
    /\ writer' = None
    /\ UNCHANGED <<ends, slots, age, attempted, abandoned, ended, refused,
                   protected, committedEnd, filler, alive, restarted>>

WriterCrash ==
    /\ writer \in Ids
    /\ abandoned' = abandoned \cup {writer}
    /\ writer' = None
    /\ UNCHANGED <<starts, ends, slots, age, attempted, accepted, ended,
                   refused, protected, committedEnd, filler, alive, restarted>>

ReplayStart(id) ==
    /\ alive /\ id \in starts
    /\ starts' = starts \ {id}
    /\ UNCHANGED <<ends, slots, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, filler, alive, restarted>>

ReplayEnd(id) ==
    /\ alive /\ id \in ends
    /\ ends' = ends \ {id} /\ committedEnd' = committedEnd \cup {id}
    /\ UNCHANGED <<starts, slots, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, filler, alive, restarted>>

SpoolEnd(id) ==
    /\ writer = None /\ id \in accepted \ (ended \cup abandoned)
    /\ ended' = ended \cup {id}
    /\ protected' = IF age[id] < Lease THEN protected \cup {id} ELSE protected
    /\ IF ConsumeSlot /\ id \in slots
          THEN /\ slots' = slots \ {id} /\ ends' = ends \cup {id}
               /\ UNCHANGED refused
       ELSE IF Used < Cap
          THEN /\ ends' = ends \cup {id}
               /\ UNCHANGED <<slots, refused>>
          ELSE /\ refused' = refused \cup {id}
               /\ UNCHANGED <<ends, slots>>
    /\ UNCHANGED <<starts, age, writer, attempted, accepted, abandoned,
                   committedEnd, filler, alive, restarted>>

WireEnd(id) ==
    /\ alive /\ writer = None /\ id \in accepted \ (ended \cup abandoned)
    /\ ended' = ended \cup {id} /\ committedEnd' = committedEnd \cup {id}
    /\ slots' = slots \ {id}
    /\ UNCHANGED <<starts, ends, age, writer, attempted, accepted, abandoned,
                   refused, protected, filler, alive, restarted>>

Abandon(id) ==
    /\ id \in accepted \ (ended \cup abandoned)
    /\ abandoned' = abandoned \cup {id}
    /\ UNCHANGED <<starts, ends, slots, age, writer, attempted, accepted,
                   ended, refused, protected, committedEnd, filler, alive, restarted>>

Tick(id) ==
    /\ id \in slots /\ age[id] < Lease
    /\ age' = [age EXCEPT ![id] = @ + 1]
    /\ UNCHANGED <<starts, ends, slots, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, filler, alive, restarted>>

Reap(id) ==
    /\ ReapExpired /\ writer = None /\ id \in slots /\ age[id] = Lease
    /\ slots' = slots \ {id}
    /\ UNCHANGED <<starts, ends, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, filler, alive, restarted>>

Crash ==
    /\ alive /\ ~restarted
    /\ alive' = FALSE
    /\ UNCHANGED <<starts, ends, slots, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, filler, restarted>>

Restart ==
    /\ ~alive /\ writer = None
    /\ alive' = TRUE /\ restarted' = TRUE
    /\ slots' = IF PreserveOnRestart THEN slots ELSE {}
    /\ UNCHANGED <<starts, ends, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, filler>>

Fill ==
    /\ writer = None /\ Used < Cap
    /\ filler' = filler + 1
    /\ UNCHANGED <<starts, ends, slots, age, writer, attempted, accepted, abandoned,
                   ended, refused, protected, committedEnd, alive, restarted>>

Next ==
    \/ PublishStart \/ WriterCrash \/ Crash \/ Restart \/ Fill
    \/ \E id \in Ids :
       ClaimStart(id) \/ ReplayStart(id) \/ ReplayEnd(id) \/ SpoolEnd(id)
       \/ WireEnd(id) \/ Abandon(id) \/ Tick(id) \/ Reap(id)

WriterDone == PublishStart \/ WriterCrash
Spec ==
    /\ Init /\ [][Next]_vars /\ WF_vars(WriterDone)
    /\ (\A id \in Ids : WF_vars(Tick(id)) /\ SF_vars(Reap(id)))

Bounded == Used <= Cap
ReservedUntilEndOrLease ==
    \A id \in accepted \ ended : age[id] < Lease => id \in slots
ProtectedEndFits == protected \cap refused = {}
PublishedEndRetained == (ended \ refused) \subseteq ends \cup committedEnd
AbandonedSlotsExpire == \A id \in Ids :
    (id \in abandoned \intersect slots) ~> (id \notin slots)
====
