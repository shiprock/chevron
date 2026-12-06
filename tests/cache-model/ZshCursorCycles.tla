---- MODULE ZshCursorCycles ----
EXTENDS Naturals

CONSTANT SkipRewriteAfterMiss

\* Both commands occupy one row, both print one row, and neither scrolls.
\* A 1 in savedSource denotes a report sampled at command 1's preexec.
VARIABLES phase, firstMissed, firstOutstanding, savedSource, currentRow, erasedRow
vars == <<phase, firstMissed, firstOutstanding, savedSource, currentRow, erasedRow>>

Init ==
    /\ phase = "first-read"
    /\ firstMissed = FALSE /\ firstOutstanding = TRUE
    /\ savedSource = 0 /\ currentRow = 0 /\ erasedRow = 0

FirstTimely ==
    /\ phase = "first-read"
    /\ phase' = "second-read"
    /\ firstOutstanding' = FALSE
    /\ UNCHANGED <<firstMissed, savedSource, currentRow, erasedRow>>

FirstTimeout ==
    /\ phase = "first-read"
    /\ phase' = "first-sweep"
    /\ firstMissed' = TRUE
    /\ UNCHANGED <<firstOutstanding, savedSource, currentRow, erasedRow>>

FinishSweep ==
    /\ phase = "first-sweep"
    /\ phase' = "second-read"
    /\ firstOutstanding' \in BOOLEAN
    /\ UNCHANGED <<firstMissed, savedSource, currentRow, erasedRow>>

SecondSave ==
    /\ phase = "second-read"
    /\ savedSource' \in (IF firstOutstanding THEN {0, 1, 2} ELSE {0, 2})
    /\ phase' = IF savedSource' = 0 THEN "done" ELSE "second-rewrite-read"
    /\ firstOutstanding' = (firstOutstanding /\ savedSource' # 1)
    /\ UNCHANGED <<firstMissed, currentRow, erasedRow>>

SavedRow == IF savedSource = 1 THEN 2 ELSE 4
ScreenBottom == 24

\* The second read may get the new position, the leftover first report,
\* or no report. The shell's row guards accept 5 with either saved row.
SecondFinish ==
    /\ phase = "second-rewrite-read"
    /\ currentRow' \in (IF firstOutstanding THEN {0, 2, 5} ELSE {0, 5})
    /\ erasedRow' = IF currentRow' >= SavedRow /\ currentRow' < ScreenBottom
                         /\ ~(SkipRewriteAfterMiss /\ firstMissed)
                    THEN SavedRow - 1
                    ELSE 0
    /\ phase' = "done"
    /\ UNCHANGED <<firstMissed, firstOutstanding, savedSource>>

Next == FirstTimely \/ FirstTimeout \/ FinishSweep \/ SecondSave \/ SecondFinish
Spec == Init /\ [][Next]_vars

PreserveEarlierRows == erasedRow = 0 \/ erasedRow = 3
FreshReportsRecolor == (~firstMissed /\ savedSource = 2 /\ currentRow = 5) => erasedRow = 3
====
