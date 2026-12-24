---- MODULE WatchCoverage ----
EXTENDS FiniteSets, Naturals
CONSTANTS FanOut, ShareExcludes, KeepShared, Replan, CompareListing, RespectBudget, Cap
Trees == {"main", "linked"}
VARIABLES owners, physical, active, child, planned, oversized, scope, sent,
          starting, listed, notices
watchVars == <<starting, listed, notices>>
vars == <<owners, physical, active, child, planned, oversized, scope, sent, watchVars>>

Init ==
    /\ owners = {} /\ physical = FALSE /\ active = {}
    /\ child = {} /\ planned = {} /\ oversized = {}
    /\ scope = {} /\ sent = {}
    /\ starting = {} /\ listed = {} /\ notices = {}

\* Whether a listing taken now includes the new directory.
Wanted(w) == w \in child \ oversized

\* The watch starts later and covers only what this listing saw.
List(w) ==
    /\ starting' = starting \cup {w}
    /\ listed' = IF Wanted(w) THEN listed \cup {w} ELSE listed \ {w}

Attach(w) ==
    /\ w \notin owners
    /\ owners' = owners \cup {w}
    /\ physical' = TRUE
    /\ UNCHANGED <<active, child, planned, oversized, scope, sent, watchVars>>

Detach(w) ==
    /\ w \in owners
    /\ owners' = owners \ {w}
    /\ physical' = (KeepShared /\ owners' # {})
    /\ active' = active \ {w}
    /\ planned' = planned \ {w}
    /\ starting' = starting \ {w}
    /\ listed' = listed \ {w}
    /\ notices' = notices \ {w}
    /\ UNCHANGED <<child, oversized, scope, sent>>

Enroll(w) ==
    /\ w \in owners \ active
    /\ ~RespectBudget \/ Cardinality(active) < Cap
    /\ active' = active \cup {w}
    /\ List(w)
    /\ UNCHANGED <<owners, physical, child, planned, oversized, scope, sent, notices>>

StartWatch(w) ==
    /\ w \in starting
    /\ starting' = starting \ {w}
    /\ listed' = listed \ {w}
    /\ planned' = IF w \in listed THEN planned \cup {w} ELSE planned
    /\ notices' = IF CompareListing /\ (w \in listed) # Wanted(w)
                   THEN notices \cup {w} ELSE notices
    /\ UNCHANGED <<owners, physical, active, child, oversized, scope, sent>>

CreateDir(w) ==
    /\ w \notin child
    /\ child' = child \cup {w}
    \* Only a running watch reports the new directory.
    /\ notices' = IF w \in active \ starting THEN notices \cup {w} ELSE notices
    /\ UNCHANGED <<owners, physical, active, planned, oversized, scope, sent,
                   starting, listed>>

GrowOverBudget(w) ==
    /\ w \notin oversized
    /\ oversized' = oversized \cup {w}
    /\ planned' = planned \ {w}
    /\ listed' = listed \ {w}
    /\ UNCHANGED <<owners, physical, active, child, scope, sent, starting, notices>>

Plan(w) ==
    /\ Replan
    /\ w \in (notices \intersect active) \ starting
    /\ notices' = notices \ {w}
    /\ IF Wanted(w) = (w \in planned)
       THEN UNCHANGED <<planned, starting, listed>>
       ELSE planned' = planned \ {w} /\ List(w)
    /\ UNCHANGED <<owners, physical, active, child, oversized, scope, sent>>

SharedEdit(path) ==
    /\ physical /\ owners # {}
    /\ scope' = owners
    /\ sent' = IF path = "info/exclude" /\ ~ShareExcludes THEN owners \ {"linked"}
               ELSE IF FanOut THEN owners ELSE CHOOSE ws \in SUBSET owners : Cardinality(ws) = 1
    /\ UNCHANGED <<owners, physical, active, child, planned, oversized, watchVars>>

PrivateEdit(w) ==
    /\ w \in owners
    /\ scope' = {w} /\ sent' = {w}
    /\ UNCHANGED <<owners, physical, active, child, planned, oversized, watchVars>>

Next ==
    \/ \E path \in {"refs/heads/main", "info/exclude"} : SharedEdit(path)
    \/ \E w \in Trees :
        Attach(w) \/ Detach(w) \/ Enroll(w) \/ StartWatch(w) \/ CreateDir(w)
        \/ GrowOverBudget(w) \/ Plan(w) \/ PrivateEdit(w)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ \A w \in Trees : WF_vars(StartWatch(w)) /\ WF_vars(Plan(w))
Routing == sent = scope
WatchRetained == (owners # {}) => physical
Bounded == Cardinality(active) <= Cap /\ planned \subseteq active \ oversized
NewDirEventuallyWatched ==
    \A w \in Trees :
        (w \in (active \intersect child) \ (oversized \cup planned))
        ~> (w \in planned \/ w \notin active \/ w \in oversized)
====
