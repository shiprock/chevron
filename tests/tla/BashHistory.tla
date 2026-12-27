---- MODULE BashHistory ----
EXTENDS Naturals, Sequences

CONSTANTS ConsumeArm, ArmAfterHooks, ClearPending, RejectAmbiguousRepeats, SampleAfterHooks, CheckPromptvars, DecodeWidthMarkers
VARIABLES mode, policy, phase, cycle, kind, history, firstCommand, saved, status,
          armed, pending, starts, ends, unsampledHistory
vars == <<mode, policy, phase, cycle, kind, history, firstCommand, saved, status,
          armed, pending, starts, ends, unsampledHistory>>

Texts == {"echo one", "echo two"}
Kinds == {"saved", "repeat", "hidden-repeat", "hidden-other", "subshell", "empty"}
MaxCycles == 3

Init ==
    /\ mode \in {"ps0", "noExpansion", "legacy", "legacyLiteral"}
    /\ policy \in {"duplicates-only", "may-hide"}
    \* Install the initial prompt through the same tail hook as later prompts.
    /\ phase = "tail"
    /\ cycle = 0
    /\ kind = "empty"
    /\ history = "" /\ firstCommand = "" /\ saved = FALSE
    /\ status = 0
    /\ armed = FALSE
    /\ pending = 0 /\ starts = <<>> /\ ends = <<>>
    /\ unsampledHistory = FALSE

\* Legacy Bash never displays PS0. Modern Bash without promptvars
\* displays it but skips expansion. Only expanded PS0 can arm DEBUG.
Legacy == mode \in {"legacy", "legacyLiteral"}
ExpandsPrompt == mode \in {"ps0", "legacy"}
HasArmExpression == ExpandsPrompt \/ ~CheckPromptvars
Ps0Effect ==
    IF Legacy \/ ~HasArmExpression THEN "none"
    ELSE IF mode = "ps0" THEN "arm" ELSE "literal"

\* "hidden-repeat" executes the same simple command as the previous entry.
\* Under ignoreboth it and a visible repeat both leave history 1 unchanged.
Accept ==
    /\ phase = "ready" /\ cycle < MaxCycles
    /\ kind' \in Kinds
    /\ (kind' \in {"repeat", "hidden-repeat"} => history # "")
    /\ (kind' \in {"hidden-repeat", "hidden-other"} => policy = "may-hide")
    /\ cycle' = cycle + 1
    /\ saved' = (kind' \in {"saved", "subshell"})
    /\ history' \in IF saved' THEN Texts \ {history} ELSE {history}
    /\ firstCommand' = CASE kind' \in {"saved", "repeat", "hidden-repeat"} -> history'
                          [] kind' = "hidden-other" -> "echo other"
                          [] OTHER -> ""
    /\ status' \in 0..1
    /\ armed' = IF Ps0Effect = "arm" THEN kind' # "empty" ELSE armed
    /\ phase' = IF kind' \in {"subshell", "empty"} THEN "precmd" ELSE "debug"
    /\ UNCHANGED <<mode, policy, pending, starts, ends, unsampledHistory>>

ObservedStart ==
    /\ history # ""
    /\ kind # "empty"
    /\ (saved \/ unsampledHistory \/ IF policy = "duplicates-only" THEN TRUE
                 ELSE ~RejectAmbiguousRepeats /\ firstCommand = history)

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
    /\ UNCHANGED <<mode, policy, cycle, kind, history, firstCommand, saved, status, ends, unsampledHistory>>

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
    /\ armed' = (mode # "ps0" /\ ~ArmAfterHooks)
    /\ phase' = "hooks"
    /\ UNCHANGED <<mode, policy, cycle, kind, history, firstCommand, saved, status, unsampledHistory>>

\* Other PROMPT_COMMAND hooks can consume an arm set too early.
OtherPromptHook ==
    /\ phase = "hooks"
    /\ armed' = FALSE
    /\ phase' = "tail"
    /\ unsampledHistory' \in BOOLEAN
    /\ history' = IF unsampledHistory' THEN "echo imported" ELSE history
    /\ UNCHANGED <<mode, policy, cycle, kind, firstCommand, saved, status, pending, starts, ends>>

LateArm ==
    /\ phase = "tail"
    /\ armed' = (mode # "ps0" /\ ArmAfterHooks)
    /\ phase' = "ready"
    /\ unsampledHistory' = (mode # "ps0" /\ ~SampleAfterHooks /\ unsampledHistory)
    /\ UNCHANGED <<mode, policy, cycle, kind, history, firstCommand, saved, status, pending, starts, ends>>

Next == Accept \/ Debug \/ Precmd \/ OtherPromptHook \/ LateArm
Spec == Init /\ [][Next]_vars

StartForLine(n) == \E i \in 1..Len(starts) : starts[i].line = n
\* With promptvars enabled the body arrives after PS1 decoding. Otherwise
\* it passes through the decoder, which quotes raw markers on Bash 3.2.
WidthEncoding == IF ~ExpandsPrompt /\ DecodeWidthMarkers THEN "escapes" ELSE "raw"
NoWidthBytes ==
    phase = "ready" => ~(Legacy /\ ~ExpandsPrompt /\ WidthEncoding = "raw")

NoLiteralArm ==
    (phase # "ready" /\ kind # "empty") => Ps0Effect # "literal"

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

AmbiguousRepeatsStayOut ==
    (policy = "may-hide" /\ kind = "repeat") => ~StartForLine(cycle)

EligibleLinesRecorded ==
    (phase = "ready" /\ cycle > 0 /\
     (kind = "saved" \/ (kind = "repeat" /\ policy = "duplicates-only") \/
      (kind = "subshell" /\ mode = "ps0")))
        => StartForLine(cycle)
====
