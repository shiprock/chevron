---- MODULE PromptDeadline ----
\* A prompt request reaches the actor behind a backlog. The client allows
\* `Deadline`; the actor sets the effective wait `until` from the worktree's
\* scan history, from zero for a worktree whose scan cannot land in time up
\* to the client's limit. Without safe cached counts (e.g. after a command
\* or a branch switch), an admitted scan gets the whole remaining budget.
\* Without CapBudget it may exceed that limit.
EXTENDS Naturals
CONSTANTS Deadline, DeadlineWins, CapBudget, KeepScanDeadline
VARIABLES tick, backlog, phase, fullAt, until, needsCounts
vars == <<tick, backlog, phase, fullAt, until, needsCounts>>

Init ==
    /\ tick = 0 /\ backlog = 2 /\ phase = "queued" /\ fullAt = 0
    /\ needsCounts \in BOOLEAN
    /\ until \in IF needsCounts /\ KeepScanDeadline
                  THEN {0, Deadline}
                  ELSE 0..(IF CapBudget THEN Deadline ELSE Deadline + 1)
Drain ==
    /\ backlog > 0
    /\ backlog' = backlog - 1
    /\ UNCHANGED <<tick, phase, fullAt, until, needsCounts>>

Dispatch ==
    /\ backlog = 0 /\ phase = "queued"
    /\ phase' = "scan"
    /\ UNCHANGED <<tick, backlog, fullAt, until, needsCounts>>

Finish ==
    /\ phase = "scan"
    /\ phase' = IF DeadlineWins /\ tick >= until THEN "branch" ELSE "full"
    /\ fullAt' = tick
    /\ UNCHANGED <<tick, backlog, until, needsCounts>>

Tick ==
    /\ tick < until
    /\ tick' = tick + 1
    /\ UNCHANGED <<phase, backlog, fullAt, until, needsCounts>>

Expire ==
    /\ DeadlineWins /\ tick = until /\ phase \in {"queued", "scan"}
    /\ phase' = "branch"
    /\ UNCHANGED <<tick, backlog, fullAt, until, needsCounts>>

Next == Drain \/ Dispatch \/ Finish \/ Tick \/ Expire
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Expire)
TightBudgetReturns == (tick = until) ~> (phase \in {"full", "branch"})
\* No full reply arrives after the client's own deadline.
NoLateFullReply == phase = "full" => fullAt < Deadline
\* Zero means the worktree's scan was not expected to fit.
NoEarlyBranchFallback == needsCounts /\ until > 0 /\ phase = "branch" => tick >= Deadline
====
