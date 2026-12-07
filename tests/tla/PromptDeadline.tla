---- MODULE PromptDeadline ----
EXTENDS Naturals
CONSTANTS Deadline, DeadlineWins
VARIABLES tick, backlog, phase, fullAt
vars == <<tick, backlog, phase, fullAt>>

Init == tick = 0 /\ backlog = 2 /\ phase = "queued" /\ fullAt = 0
Drain ==
    /\ backlog > 0
    /\ backlog' = backlog - 1
    /\ UNCHANGED <<tick, phase, fullAt>>

Dispatch ==
    /\ backlog = 0 /\ phase = "queued"
    /\ phase' = "scan"
    /\ UNCHANGED <<tick, backlog, fullAt>>

Finish ==
    /\ phase = "scan"
    /\ phase' = IF DeadlineWins /\ tick >= Deadline THEN "branch" ELSE "full"
    /\ fullAt' = tick
    /\ UNCHANGED <<tick, backlog>>

Tick ==
    /\ tick < Deadline
    /\ tick' = tick + 1
    /\ UNCHANGED <<phase, backlog, fullAt>>

Expire ==
    /\ DeadlineWins /\ tick = Deadline /\ phase \in {"queued", "scan"}
    /\ phase' = "branch"
    /\ UNCHANGED <<tick, backlog, fullAt>>

Next == Drain \/ Dispatch \/ Finish \/ Tick \/ Expire
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Expire)
TightBudgetReturns == (tick = Deadline) ~> (phase \in {"full", "branch"})
NoLateFullReply == phase = "full" => fullAt < Deadline
====
