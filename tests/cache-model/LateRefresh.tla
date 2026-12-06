---- MODULE LateRefresh ----
EXTENDS Naturals
CONSTANTS RewatchOnDispatch, OrderResults
VARIABLES phase, watched, changed, observed, newer, staleInstall, regressed
vars == <<phase, watched, changed, observed, newer, staleInstall, regressed>>

Init ==
    /\ phase = "queued" /\ watched = TRUE
    /\ changed = FALSE /\ observed = FALSE /\ newer = FALSE
    /\ staleInstall = FALSE /\ regressed = FALSE

Evict ==
    /\ phase = "queued" /\ watched
    /\ watched' = FALSE
    /\ UNCHANGED <<phase, changed, observed, newer, staleInstall, regressed>>

Dispatch ==
    /\ phase = "queued"
    /\ phase' = "running"
    /\ watched' = (watched \/ RewatchOnDispatch)
    /\ UNCHANGED <<changed, observed, newer, staleInstall, regressed>>

Change ==
    /\ phase = "running" /\ ~changed
    /\ changed' = TRUE /\ observed' = watched
    /\ UNCHANGED <<phase, watched, newer, staleInstall, regressed>>

Standalone ==
    /\ phase = "running" /\ ~newer
    /\ newer' = TRUE
    /\ UNCHANGED <<phase, watched, changed, observed, staleInstall, regressed>>

Finish ==
    /\ phase = "running"
    /\ phase' = "done"
    /\ LET installs == ~observed /\ (~OrderResults \/ ~newer)
       IN /\ staleInstall' = (installs /\ changed)
          /\ regressed' = (installs /\ newer)
    /\ UNCHANGED <<watched, changed, observed, newer>>

Next == Evict \/ Dispatch \/ Change \/ Standalone \/ Finish
Spec == Init /\ [][Next]_vars
InvalidatedScanRejected == ~staleInstall
NoRegression == ~regressed
====
