---- MODULE WarmPrompt ----
\* A foreground prompt after the repository changed while the cached counts
\* predate the change. `cmdRan` says the shell ran the change itself; otherwise
\* another program made it and the prompt follows an empty Enter. A "metadata"
\* change, such as `git push`, moves a ref by renaming it into place: the
\* request's metadata stamp sees it at once and the watcher reports it at an
\* arbitrary later point. A "worktree" edit is seen by neither, so only a new
\* scan reveals it. Another prompt's refresh may already be running against
\* the old state. `Hopeless` is a worktree whose scan history says no scan can
\* land before the deadline, so the daemon answers at once.
EXTENDS Naturals

CONSTANTS Deadline, Hopeless, WaitForScan, RequireRequestOrder, DropInvalidated,
          ReuseShared, CheckSharedStamp,
          CheckStamp, BranchAfterCommand, KeepCommandBarrier, RetryJoinedScan, StampUpstream,
          StampExcludes, StampFileMode, ResolveDefaultExcludes, StampHeadOid, StampUpstreamOid
VARIABLES change, fresh, cmdRan, repeat, refill, clock, repo, notified, scan, scanAfter, scanOutdated,
          phase, invalidAtRequest, fallback, outcome, shown
vars == <<change, fresh, cmdRan, repeat, refill, clock, repo, notified, scan, scanAfter, scanOutdated,
          phase, invalidAtRequest, fallback, outcome, shown>>

Init ==
    /\ change \in {"metadata", "includedUpstream", "includedFileMode",
                   "externalExcludes", "defaultExcludes", "inPlaceHead", "inPlaceUpstream", "worktree"}
    \* A snapshot inside the TTL can be returned immediately unless invalidated.
    /\ fresh \in BOOLEAN
    /\ cmdRan \in BOOLEAN /\ repeat = FALSE /\ refill = FALSE
    /\ clock = 0
    /\ repo = "old"
    /\ notified = FALSE
    /\ scan \in {"none", "old"}
    /\ scanAfter = FALSE
    /\ scanOutdated = FALSE
    /\ phase = "command"
    /\ invalidAtRequest = FALSE
    /\ fallback = "none"
    /\ outcome = "none"
    /\ shown = "none"

Command ==
    /\ phase = "command"
    /\ repo' = "new" /\ phase' = "request"
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, clock, notified, scan, scanAfter, scanOutdated,
                   invalidAtRequest, fallback, outcome, shown>>

Metadata == change # "worktree"
\* Rewriting a loose ref in place preserves its directory entry and the
\* symbolic names. Only the resolved target distinguishes the two snapshots.
StampChanged == change = "metadata"
                \/ (change = "inPlaceHead" /\ StampHeadOid)
                \/ (change = "inPlaceUpstream" /\ StampUpstreamOid)
                \/ (change = "includedUpstream" /\ StampUpstream)
                \/ (change = "includedFileMode" /\ StampFileMode)
                \/ (change = "externalExcludes" /\ StampExcludes)
                \/ (change = "defaultExcludes" /\ ResolveDefaultExcludes /\ StampExcludes)

\* The watcher event outdates the cached snapshot and any running scan.
Notify ==
    /\ Metadata /\ repo = "new" /\ ~notified
    /\ notified' = TRUE
    /\ scanOutdated' = (scan # "none")
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, clock, repo, scan, scanAfter, phase,
                   invalidAtRequest, fallback, outcome, shown>>

\* A stamp mismatch counts as an invalidation and, like the watcher's,
\* outdates any running scan. The snapshot is no fallback once the daemon has
\* seen it invalidated, or after a command, whose effects it may predate (even
\* within the TTL, so the cached snapshot's age does not matter here). A fresh
\* usable hit needs no scan. For older counts the prompt waits unless the
\* worktree is hopeless or WaitForScan is disabled.
Request ==
    /\ phase = "request"
    /\ LET stamped == CheckStamp /\ StampChanged
           invalid == notified \/ stamped
           usable == ~(invalid /\ DropInvalidated) /\ ~(cmdRan /\
                      (IF repeat THEN KeepCommandBarrier ELSE BranchAfterCommand))
       IN /\ invalidAtRequest' = invalid
          /\ refill' = (refill \/ (cmdRan /\ scan = "old"))
          /\ scanOutdated' = (scanOutdated \/ (stamped /\ scan # "none"))
          /\ fallback' = IF usable THEN "snapshot" ELSE "branch"
          /\ IF Hopeless \/ (usable /\ (fresh \/ ~WaitForScan))
                 THEN /\ phase' = "done"
                      /\ IF usable
                            THEN outcome' = "snapshot" /\ shown' = "old"
                            ELSE outcome' = "branch" /\ shown' = "unknown"
                 ELSE /\ phase' = "waiting" /\ UNCHANGED <<outcome, shown>>
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, clock, repo, notified, scan, scanAfter>>

\* Another shell dispatches a worker after the command but before its
\* prompt arrives. A second metadata change can make the worker's stamp
\* differ from the prompt's even in the absence of a cached snapshot.
SharedScan ==
    /\ phase = "request" /\ cmdRan /\ ~repeat /\ scan = "none"
    /\ scan' \in {"new", "mismatch"}
    /\ scanAfter' = FALSE /\ scanOutdated' = FALSE
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, clock, repo, notified, phase,
                   invalidAtRequest, fallback, outcome, shown>>

StartScan ==
    /\ phase = "waiting" /\ scan = "none"
    /\ scan' = repo /\ scanAfter' = TRUE /\ scanOutdated' = FALSE
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, clock, repo, notified, phase, invalidAtRequest,
                   fallback, outcome, shown>>

\* A shared worker can answer only when it covers the command and its
\* metadata agrees with the request. Empty Enter retains request ordering.
SharedEligible == cmdRan /\ ~repeat /\ scan # "old"
                  /\ (scan = "new" \/ ~CheckSharedStamp)

FinishScan ==
    /\ scan # "none"
    \* A command that joined an older scan still needs a replacement
    \* when no waiter survives. Abstract FIFO admission as an immediate start.
    /\ scan' = IF scan = "old" /\ refill /\ RetryJoinedScan THEN "new" ELSE "none"
    /\ scanAfter' = (scan' = "new") /\ scanOutdated' = FALSE
    /\ refill' = (refill /\ scan # "new")
    /\ IF /\ phase = "waiting" /\ ~scanOutdated
          /\ (scanAfter \/ (ReuseShared /\ SharedEligible) \/ ~RequireRequestOrder)
           THEN /\ phase' = "done" /\ outcome' = "scan" /\ shown' = scan
           ELSE UNCHANGED <<phase, outcome, shown>>
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, clock, repo, notified, invalidAtRequest,
                   fallback>>

Tick ==
    /\ phase = "waiting" /\ clock < Deadline
    /\ clock' = clock + 1
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, repo, notified, scan, scanAfter, scanOutdated,
                   phase, invalidAtRequest, fallback, outcome, shown>>

\* At the deadline the prompt shows its fallback: the snapshot, or the branch
\* with unknown counts.
Expire ==
    /\ phase = "waiting" /\ clock = Deadline
    /\ phase' = "done"
    /\ IF fallback = "branch"
           THEN outcome' = "branch" /\ shown' = "unknown"
           ELSE outcome' = "snapshot" /\ shown' = "old"
    /\ UNCHANGED <<change, fresh, cmdRan, repeat, refill, clock, repo, notified, scan, scanAfter,
                   scanOutdated, invalidAtRequest, fallback>>

\* An empty Enter can arrive before the background scan has filled the cache.
\* A scan already running predates this second request.
Enter ==
    /\ cmdRan /\ ~repeat /\ phase = "done" /\ outcome = "branch"
    /\ repeat' = TRUE /\ clock' = 0 /\ phase' = "request" /\ scanAfter' = FALSE
    /\ outcome' = "none" /\ shown' = "none"
    /\ UNCHANGED <<change, fresh, cmdRan, refill, repo, notified, scan, scanOutdated,
                   invalidAtRequest, fallback>>

Next ==
    \/ Command \/ Enter \/ Notify \/ Request \/ SharedScan \/ StartScan \/ FinishScan \/ Tick \/ Expire
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Command) /\ WF_vars(Request) /\ WF_vars(StartScan)
    /\ WF_vars(FinishScan) /\ WF_vars(Tick) /\ WF_vars(Expire)

\* If this worker completes while the command caller still waits, a
\* matching post-command result must satisfy it in that same transition.
ShareEligibleScan == [][(phase = "waiting" /\ cmdRan /\ ~repeat /\ scan = "new"
                         /\ ~scanAfter /\ ~scanOutdated /\ scan' = "none")
                        => outcome' = "scan"]_vars
JoinedScanReplaced == refill ~> ~refill
PromptCompletes == []<> (phase = "done")
\* Counts from a scan always reflect the command.
ScanReplyIsCurrent == outcome = "scan" => shown = "new"
\* Counts the daemon has seen invalidated are never shown.
NoKnownStaleCounts == outcome = "snapshot" => ~invalidAtRequest
\* A Git metadata change never shows the counts from before it, even when
\* the watcher reports it late.
MetadataChangeNeverShowsOldCounts == Metadata => shown # "old"
\* A prompt after a command never shows counts from before it.
NoStaleAfterCommand == cmdRan /\ ~repeat => shown # "old"
NoStaleOnEnter == repeat => shown # "old"
\* An aged snapshot is a fallback only at the deadline or in a slow worktree.
SnapshotOnlyAtDeadline == outcome = "snapshot" => (clock = Deadline \/ Hopeless \/ fresh)
====
