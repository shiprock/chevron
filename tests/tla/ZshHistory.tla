---- MODULE ZshHistory ----
EXTENDS Naturals, Sequences

CONSTANTS KeepCommandStatus, ClearEndedId
VARIABLES phase, line, pending, status, starts, ends
vars == <<phase, line, pending, status, starts, ends>>

Init ==
    /\ phase = "prompt" /\ line = 0 /\ pending = 0 /\ status = 0
    /\ starts = <<>> /\ ends = <<>>

\* Start failure returns no ID. Hidden commands and disabled history
\* both take preexec's skip branch.
Preexec ==
    /\ phase = "prompt" /\ line < 3
    /\ line' = line + 1 /\ phase' = "running"
    /\ \/ /\ pending' = line' /\ starts' = Append(starts, line')
       \/ /\ pending' = 0 /\ UNCHANGED starts
    /\ UNCHANGED <<status, ends>>

\* 130 represents Zsh returning to the prompt after SIGINT.
Finish ==
    /\ phase = "running"
    /\ phase' = "precmd" /\ status' \in {0, 1, 130}
    /\ UNCHANGED <<line, pending, starts, ends>>

Precmd ==
    /\ phase = "precmd"
    /\ phase' = "prompt"
    /\ ends' = IF pending = 0 THEN ends
               ELSE Append(ends, <<pending, line, IF KeepCommandStatus THEN status ELSE 0>>)
    /\ pending' = IF ClearEndedId THEN 0 ELSE pending
    /\ UNCHANGED <<line, status, starts>>

\* Accepting an empty prompt runs precmd again without starting a line.
EmptyEnter ==
    /\ phase = "prompt" /\ line < 3
    /\ phase' = "precmd" /\ line' = line + 1 /\ status' = 0
    /\ UNCHANGED <<pending, starts, ends>>

Next == Preexec \/ Finish \/ Precmd \/ EmptyEnter
Spec == Init /\ [][Next]_vars

EndUsesCurrentId ==
    \A i \in 1..Len(ends) :
        /\ ends[i][1] = ends[i][2]
        /\ \E j \in 1..Len(starts) : starts[j] = ends[i][1]

EndKeepsStatus ==
    (phase = "prompt" /\ (\E i \in 1..Len(starts) : starts[i] = line))
        => /\ Len(ends) > 0
           /\ ends[Len(ends)] = <<line, line, status>>

EndSentOnce ==
    \A i, j \in 1..Len(ends) : ends[i][1] = ends[j][1] => i = j
====
