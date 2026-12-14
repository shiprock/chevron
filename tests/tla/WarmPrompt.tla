---- MODULE WarmPrompt ----
\* A foreground prompt after a command changed the repository while the cached
\* counts predate it. A "metadata" change, such as `git push`, moves a ref by
\* renaming it into place: the request's metadata stamp sees it at once and
\* the watcher reports it at an arbitrary later point. A "worktree" edit is
\* seen by neither, so only a new scan reveals it. Another prompt's refresh
\* may already be running against the old state.
EXTENDS Naturals

CONSTANTS Deadline, WaitForScan, RequireRequestOrder, DropInvalidated, CheckStamp
VARIABLES change, clock, repo, notified, scan, scanAfter, scanOutdated,
          phase, invalidAtRequest, outcome, shown
vars == <<change, clock, repo, notified, scan, scanAfter, scanOutdated,
          phase, invalidAtRequest, outcome, shown>>

Init ==
    /\ change \in {"metadata", "worktree"}
    /\ clock = 0
    /\ repo = "old"
    /\ notified = FALSE
    /\ scan \in {"none", "old"}
    /\ scanAfter = FALSE
    /\ scanOutdated = FALSE
    /\ phase = "command"
    /\ invalidAtRequest = FALSE
    /\ outcome = "none"
    /\ shown = "none"

Command ==
    /\ phase = "command"
    /\ repo' = "new" /\ phase' = "request"
    /\ UNCHANGED <<change, clock, notified, scan, scanAfter, scanOutdated,
                   invalidAtRequest, outcome, shown>>

\* The watcher event outdates the cached snapshot and any running scan.
Notify ==
    /\ change = "metadata" /\ repo = "new" /\ ~notified
    /\ notified' = TRUE
    /\ scanOutdated' = (scan # "none")
    /\ UNCHANGED <<change, clock, repo, scan, scanAfter, phase, invalidAtRequest,
                   outcome, shown>>

\* The cached snapshot is older than the TTL. A stamp mismatch counts as an
\* invalidation and, like the watcher's, outdates any running scan. Without
\* WaitForScan the daemon serves a snapshot it has not seen invalidated at once.
Request ==
    /\ phase = "request"
    /\ LET stamped == CheckStamp /\ change = "metadata"
           invalid == notified \/ stamped
       IN /\ invalidAtRequest' = invalid
          /\ scanOutdated' = (scanOutdated \/ (stamped /\ scan # "none"))
          /\ IF ~WaitForScan /\ ~(invalid /\ DropInvalidated)
                 THEN /\ phase' = "done" /\ outcome' = "snapshot" /\ shown' = "old"
                 ELSE /\ phase' = "waiting" /\ UNCHANGED <<outcome, shown>>
    /\ UNCHANGED <<change, clock, repo, notified, scan, scanAfter>>

StartScan ==
    /\ phase = "waiting" /\ scan = "none"
    /\ scan' = repo /\ scanAfter' = TRUE /\ scanOutdated' = FALSE
    /\ UNCHANGED <<change, clock, repo, notified, phase, invalidAtRequest,
                   outcome, shown>>

\* An installed scan answers the waiting prompt only if it started after the
\* request. Otherwise the prompt keeps waiting for a rescan.
FinishScan ==
    /\ scan # "none"
    /\ scan' = "none" /\ scanAfter' = FALSE /\ scanOutdated' = FALSE
    /\ IF /\ phase = "waiting" /\ ~scanOutdated
          /\ (scanAfter \/ ~RequireRequestOrder)
           THEN /\ phase' = "done" /\ outcome' = "scan" /\ shown' = scan
           ELSE UNCHANGED <<phase, outcome, shown>>
    /\ UNCHANGED <<change, clock, repo, notified, invalidAtRequest>>

Tick ==
    /\ phase = "waiting" /\ clock < Deadline
    /\ clock' = clock + 1
    /\ UNCHANGED <<change, repo, notified, scan, scanAfter, scanOutdated, phase,
                   invalidAtRequest, outcome, shown>>

\* At the deadline the prompt shows the snapshot, unless the daemon knew it
\* was outdated, in which case it shows the branch with unknown counts.
Expire ==
    /\ phase = "waiting" /\ clock = Deadline
    /\ phase' = "done"
    /\ IF invalidAtRequest /\ DropInvalidated
           THEN outcome' = "branch" /\ shown' = "unknown"
           ELSE outcome' = "snapshot" /\ shown' = "old"
    /\ UNCHANGED <<change, clock, repo, notified, scan, scanAfter, scanOutdated,
                   invalidAtRequest>>

Next ==
    \/ Command \/ Notify \/ Request \/ StartScan \/ FinishScan \/ Tick \/ Expire
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Command) /\ WF_vars(Request) /\ WF_vars(StartScan)
    /\ WF_vars(FinishScan) /\ WF_vars(Tick) /\ WF_vars(Expire)

PromptCompletes == <> (phase = "done")
\* Counts from a scan always reflect the command.
ScanReplyIsCurrent == outcome = "scan" => shown = "new"
\* Counts the daemon has seen invalidated are never shown.
NoKnownStaleCounts == outcome = "snapshot" => ~invalidAtRequest
\* A Git metadata change never shows the counts from before it, even when
\* the watcher reports it late.
MetadataChangeNeverShowsOldCounts == change = "metadata" => shown # "old"
\* In a worktree that waits, the old snapshot is only a fallback for a scan
\* that missed the deadline.
SnapshotOnlyAtDeadline == outcome = "snapshot" => clock = Deadline
====
