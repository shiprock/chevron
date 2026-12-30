---- MODULE LateRefresh ----
EXTENDS Naturals
CONSTANTS RewatchOnDispatch, OrderResults, RecheckDelayed, CompareStamp, KeepRacingEvent
VARIABLES phase, watched, changed, blocked, newer, pending, checking, delayed, installed
vars == <<phase, watched, changed, blocked, newer, pending, checking, delayed, installed>>

Init ==
    /\ phase = "queued" /\ watched = TRUE
    /\ changed = FALSE /\ blocked = FALSE /\ newer = FALSE
    /\ pending = FALSE /\ checking = FALSE /\ delayed = FALSE /\ installed = FALSE

Evict ==
    /\ phase = "queued" /\ watched
    /\ watched' = FALSE
    /\ UNCHANGED <<phase, changed, blocked, newer, pending, checking, delayed, installed>>

Dispatch ==
    /\ phase = "queued"
    /\ phase' = "running"
    /\ watched' = (watched \/ RewatchOnDispatch)
    /\ UNCHANGED <<changed, blocked, newer, pending, checking, delayed, installed>>

Active == phase \in {"running", "checking", "ready"}

\* A delayed notification describes metadata the worker already read.
\* Only notifications before the worker's final check are recoverable.
Delayed ==
    /\ phase = "running" /\ watched /\ ~delayed
    /\ delayed' = TRUE
    /\ pending' = TRUE
    /\ UNCHANGED <<phase, watched, changed, blocked, newer, checking, installed>>

\* Covered metadata changes require a new stamp. Worktree edits,
\* dropped events and untracked metadata set an independent barrier.
Change(covered) ==
    /\ Active /\ ~changed
    /\ changed' = TRUE
    /\ pending' = (pending \/ (watched /\ covered))
    /\ blocked' = (watched /\ ~covered)
    /\ UNCHANGED <<phase, watched, newer, checking, delayed, installed>>

Standalone ==
    /\ Active /\ ~newer
    /\ newer' = TRUE
    /\ UNCHANGED <<phase, watched, changed, blocked, pending, checking, delayed, installed>>

BeginCheck ==
    /\ phase = "running"
    /\ phase' = "checking"
    /\ checking' = pending
    /\ pending' = (pending /\ ~RecheckDelayed)
    /\ UNCHANGED <<watched, changed, blocked, newer, delayed, installed>>

EndCheck ==
    /\ phase = "checking"
    /\ phase' = "ready"
    /\ pending' = ((KeepRacingEvent /\ pending) \/ (checking /\ CompareStamp /\ changed))
    /\ UNCHANGED <<watched, changed, blocked, newer, checking, delayed, installed>>

Finish ==
    /\ phase = "ready"
    /\ phase' = "done"
    /\ installed' = (~blocked /\ ~pending /\ (~OrderResults \/ ~newer))
    /\ UNCHANGED <<watched, changed, blocked, newer, pending, checking, delayed>>

Next == Evict \/ Dispatch \/ Change(TRUE) \/ Change(FALSE) \/ Delayed
        \/ Standalone \/ BeginCheck \/ EndCheck \/ Finish
Spec == Init /\ [][Next]_vars
InvalidatedScanRejected == ~(installed /\ changed)
NoRegression == ~(installed /\ newer)
DelayedScanRetained == (phase = "done" /\ delayed /\ ~changed /\ ~newer) => installed
====
