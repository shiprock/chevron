---- MODULE BashHistory ----
EXTENDS Naturals, Sequences

CONSTANTS ConsumeArm, ArmAfterHooks, ClearPending, DistinguishHiddenRepeats
VARIABLES mode, phase, cycle, kind, history, firstCommand, saved, status,
          armed, pending, starts, ends
vars == <<mode, phase, cycle, kind, history, firstCommand, saved, status,
          armed, pending, starts, ends>>

Texts == {"echo one", "echo two"}
Kinds == {"saved", "repeat", "hidden-repeat", "hidden-other", "subshell", "empty"}
MaxCycles == 3

Init ==
    /\ mode \in {"ps0", "legacy"}
    /\ phase = "ready"
    /\ cycle = 0
    /\ kind = "empty"
    /\ history = "" /\ firstCommand = "" /\ saved = FALSE
    /\ status = 0
    /\ armed = (mode = "legacy")
    /\ pending = 0 /\ starts = <<>> /\ ends = <<>>

\* "hidden-repeat" executes the same simple command as the previous entry.
\* Under ignoreboth it and a visible repeat both leave history 1 unchanged.
Accept ==
    /\ phase = "ready" /\ cycle < MaxCycles
    /\ kind' \in Kinds
    /\ (kind' \in {"repeat", "hidden-repeat"} => history # "")
    /\ cycle' = cycle + 1
    /\ saved' = (kind' \in {"saved", "subshell"})
    /\ history' \in IF saved' THEN Texts \ {history} ELSE {history}
    /\ firstCommand' = CASE kind' \in {"saved", "repeat", "hidden-repeat"} -> history'
                          [] kind' = "hidden-other" -> "echo other"
                          [] OTHER -> ""
    /\ status' \in 0..1
    /\ armed' = IF mode = "ps0" THEN kind' # "empty" ELSE armed
    /\ phase' = IF kind' \in {"subshell", "empty"} THEN "precmd" ELSE "debug"
    /\ UNCHANGED <<mode, pending, starts, ends>>

ObservedStart ==
    /\ history # ""
    /\ (saved \/ firstCommand = history)
    /\ kind # "empty"
    /\ (DistinguishHiddenRepeats => kind # "hidden-repeat")

EmitStart(record) ==
    IF record
    THEN /\ starts' = Append(starts, [line |-> cycle, text |-> history, exit |-> status])
         /\ pending' = Len(starts')
    ELSE UNCHANGED <<starts, pending>>

\* Two DEBUG callbacks on one accepted line exercise the one-shot arm.
Debug ==
    /\ phase \in {"debug", "second-debug"}
    /\ EmitStart(armed /\ ObservedStart)
    /\ armed' = (armed /\ ~ConsumeArm)
    /\ phase' = IF phase = "debug" THEN "second-debug" ELSE "precmd"
    /\ UNCHANGED <<mode, cycle, kind, history, firstCommand, saved, status, ends>>

\* PS0 also arms a line that never fires DEBUG in the parent shell.
Precmd ==
    /\ phase = "precmd"
    /\ LET recordSubshell == mode = "ps0" /\ armed /\ kind = "subshell"
           id == IF recordSubshell THEN Len(starts) + 1 ELSE pending
       IN /\ starts' = IF recordSubshell
                       THEN Append(starts, [line |-> cycle, text |-> history, exit |-> status])
                       ELSE starts
          /\ ends' = IF id = 0 THEN ends ELSE Append(ends, [id |-> id, line |-> cycle, exit |-> status])
    /\ pending' = IF ClearPending THEN 0 ELSE pending
    /\ armed' = (mode = "legacy" /\ ~ArmAfterHooks)
    /\ phase' = "hooks"
    /\ UNCHANGED <<mode, cycle, kind, history, firstCommand, saved, status>>

\* Other PROMPT_COMMAND hooks can consume an arm set too early.
OtherPromptHook ==
    /\ phase = "hooks"
    /\ armed' = FALSE
    /\ phase' = "tail"
    /\ UNCHANGED <<mode, cycle, kind, history, firstCommand, saved, status, pending, starts, ends>>

LateArm ==
    /\ phase = "tail"
    /\ armed' = (mode = "legacy" /\ ArmAfterHooks)
    /\ phase' = "ready"
    /\ UNCHANGED <<mode, cycle, kind, history, firstCommand, saved, status, pending, starts, ends>>

Next == Accept \/ Debug \/ Precmd \/ OtherPromptHook \/ LateArm
Spec == Init /\ [][Next]_vars

StartForLine(n) == \E i \in 1..Len(starts) : starts[i].line = n
AtMostOneStart ==
    \A i, j \in 1..Len(starts) : starts[i].line = starts[j].line => i = j

EndsMatchStarts ==
    /\ \A i \in 1..Len(ends) :
           /\ ends[i].id \in 1..Len(starts)
           /\ starts[ends[i].id].line = ends[i].line
           /\ starts[ends[i].id].exit = ends[i].exit
    /\ \A i, j \in 1..Len(ends) : ends[i].id = ends[j].id => i = j
    /\ phase = "ready" => Len(starts) = Len(ends)

HiddenLinesStayOut ==
    kind \in {"hidden-repeat", "hidden-other", "empty"} => ~StartForLine(cycle)

EligibleLinesRecorded ==
    (phase = "ready" /\ cycle > 0 /\
     (kind \in {"saved", "repeat"} \/ (kind = "subshell" /\ mode = "ps0")))
        => StartForLine(cycle)
====
