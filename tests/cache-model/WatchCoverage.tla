---- MODULE WatchCoverage ----
EXTENDS FiniteSets, Naturals
CONSTANTS FanOut, KeepShared, Replan, RespectBudget, Cap
Trees == {"main", "linked"}
VARIABLES owners, physical, active, child, planned, oversized, scope, sent
vars == <<owners, physical, active, child, planned, oversized, scope, sent>>

Init ==
    /\ owners = {} /\ physical = FALSE /\ active = {}
    /\ child = {} /\ planned = {} /\ oversized = {}
    /\ scope = {} /\ sent = {}

Attach(w) ==
    /\ w \notin owners
    /\ owners' = owners \cup {w}
    /\ physical' = TRUE
    /\ UNCHANGED <<active, child, planned, oversized, scope, sent>>

Detach(w) ==
    /\ w \in owners
    /\ owners' = owners \ {w}
    /\ physical' = (KeepShared /\ owners' # {})
    /\ active' = active \ {w}
    /\ planned' = planned \ {w}
    /\ UNCHANGED <<child, oversized, scope, sent>>

Enroll(w) ==
    /\ w \in owners \ active
    /\ ~RespectBudget \/ Cardinality(active) < Cap
    /\ active' = active \cup {w}
    /\ planned' = IF w \in child \ oversized THEN planned \cup {w} ELSE planned
    /\ UNCHANGED <<owners, physical, child, oversized, scope, sent>>

CreateDir(w) ==
    /\ w \notin child
    /\ child' = child \cup {w}
    /\ UNCHANGED <<owners, physical, active, planned, oversized, scope, sent>>

GrowOverBudget(w) ==
    /\ w \notin oversized
    /\ oversized' = oversized \cup {w}
    /\ planned' = planned \ {w}
    /\ UNCHANGED <<owners, physical, active, child, scope, sent>>

Plan(w) ==
    /\ Replan
    /\ w \in (active \intersect child) \ (oversized \cup planned)
    /\ planned' = planned \cup {w}
    /\ UNCHANGED <<owners, physical, active, child, oversized, scope, sent>>

SharedEdit ==
    /\ physical /\ owners # {}
    /\ scope' = owners
    /\ sent' = IF FanOut THEN owners ELSE CHOOSE ws \in SUBSET owners : Cardinality(ws) = 1
    /\ UNCHANGED <<owners, physical, active, child, planned, oversized>>

PrivateEdit(w) ==
    /\ w \in owners
    /\ scope' = {w} /\ sent' = {w}
    /\ UNCHANGED <<owners, physical, active, child, planned, oversized>>

Next ==
    \/ SharedEdit
    \/ \E w \in Trees :
        Attach(w) \/ Detach(w) \/ Enroll(w) \/ CreateDir(w)
        \/ GrowOverBudget(w) \/ Plan(w) \/ PrivateEdit(w)

Spec == Init /\ [][Next]_vars /\ (\A w \in Trees : WF_vars(Plan(w)))
Routing == sent = scope
WatchRetained == (owners # {}) => physical
Bounded == Cardinality(active) <= Cap /\ planned \subseteq active \ oversized
NewDirEventuallyWatched ==
    \A w \in Trees :
        (w \in (active \intersect child) \ (oversized \cup planned))
        ~> (w \in planned \/ w \notin active \/ w \in oversized)
====
