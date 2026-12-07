---- MODULE ZshCursorCycles ----
EXTENDS Naturals

CONSTANT StopAfterUnresolvedReport

\* Both commands occupy one row, both print one row, and neither scrolls.
\* A 1 in savedSource denotes a report sampled at command 1's preexec
\* (row 2) or its precmd (row 3).
VARIABLES phase, firstRow, firstOutstanding, savedSource, currentRow, erasedRow
vars == <<phase, firstRow, firstOutstanding, savedSource, currentRow, erasedRow>>

Init ==
    /\ phase = "first-read"
    /\ firstRow \in {2, 3} /\ firstOutstanding = TRUE
    /\ savedSource = 0 /\ currentRow = 0 /\ erasedRow = 0

FirstTimely ==
    /\ phase = "first-read"
    /\ phase' = "second-read"
    /\ firstOutstanding' = FALSE
    /\ UNCHANGED <<firstRow, savedSource, currentRow, erasedRow>>

FirstTimeout ==
    /\ phase = "first-read"
    /\ phase' = "first-sweep"
    /\ UNCHANGED <<firstRow, firstOutstanding, savedSource, currentRow, erasedRow>>

FinishSweep ==
    /\ phase = "first-sweep"
    /\ firstOutstanding' \in BOOLEAN
    /\ phase' = IF StopAfterUnresolvedReport /\ firstOutstanding' THEN "done" ELSE "second-read"
    /\ UNCHANGED <<firstRow, savedSource, currentRow, erasedRow>>

SecondSave ==
    /\ phase = "second-read"
    /\ savedSource' \in (IF firstOutstanding THEN {0, 1, 2} ELSE {0, 2})
    /\ phase' = IF savedSource' = 0 THEN "done" ELSE "second-rewrite-read"
    /\ firstOutstanding' = (firstOutstanding /\ savedSource' # 1)
    /\ UNCHANGED <<firstRow, currentRow, erasedRow>>

SavedRow == IF savedSource = 1 THEN firstRow ELSE 4
ScreenBottom == 24

\* The second read may get the new position, the leftover first report,
\* or no report. The shell's row guards accept 5 with either saved row.
SecondFinish ==
    /\ phase = "second-rewrite-read"
    /\ currentRow' \in (IF firstOutstanding THEN {0, firstRow, 5} ELSE {0, 5})
    /\ erasedRow' = IF currentRow' >= SavedRow /\ currentRow' < ScreenBottom
                    THEN SavedRow - 1
                    ELSE 0
    /\ phase' = "done"
    /\ UNCHANGED <<firstRow, firstOutstanding, savedSource>>

Next == FirstTimely \/ FirstTimeout \/ FinishSweep \/ SecondSave \/ SecondFinish
Spec == Init /\ [][Next]_vars

PreserveEarlierRows == erasedRow = 0 \/ erasedRow = 3
FreshReportsRecolor == (savedSource = 2 /\ currentRow = 5) => erasedRow = 3
====
