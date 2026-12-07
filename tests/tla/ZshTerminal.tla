---- MODULE ZshTerminal ----
EXTENDS Sequences

CONSTANTS RestoreOnInterrupt, PreserveTruncatedInput, SweepLate, LingerLate,
          RecheckGeometry

Probes == {"saveProbe", "rewriteProbe"}
Reads == {"saveRead", "rewriteRead"}
Drains == {"sweep", "linger"}
RawPhases == Probes \cup Reads \cup Drains
TruncatedBurst == <<"a", "R", "b">>
Bursts == {<<"a">>, TruncatedBurst}

VARIABLES phase, raw, typed, delivered, late, leaked, geometry, savedGeometry,
          wrongRewrite
vars == <<phase, raw, typed, delivered, late, leaked, geometry, savedGeometry,
          wrongRewrite>>

Init ==
    /\ phase = "saveProbe" /\ raw = TRUE
    /\ typed = <<>> /\ delivered = <<>>
    /\ late = FALSE /\ leaked = FALSE
    /\ geometry = "original" /\ savedGeometry = "none" /\ wrongRewrite = FALSE

PendingInput == typed # <<>> /\ delivered = <<>>
Saving == phase \in {"saveProbe", "saveRead"}

\* One burst may already be queued at the probe or arrive during the read.
Type ==
    /\ phase \in Probes \cup Reads /\ typed = <<>>
    /\ typed' \in Bursts
    /\ UNCHANGED <<phase, raw, delivered, late, leaked, geometry, savedGeometry, wrongRewrite>>

Probe ==
    /\ phase \in Probes
    /\ IF PendingInput
       THEN /\ phase' = IF Saving THEN "command" ELSE "done"
            /\ raw' = FALSE /\ delivered' = typed
       ELSE /\ phase' = IF Saving THEN "saveRead" ELSE "rewriteRead"
            /\ UNCHANGED <<raw, delivered>>
    /\ UNCHANGED <<typed, late, leaked, geometry, savedGeometry, wrongRewrite>>

ReceiveReport ==
    /\ phase \in Reads
    /\ ~PendingInput \/ typed # TruncatedBurst
    /\ phase' = IF Saving THEN "command" ELSE "rewriteReady"
    /\ raw' = FALSE
    /\ delivered' = IF PendingInput THEN typed ELSE delivered
    /\ savedGeometry' = IF Saving THEN geometry ELSE savedGeometry
    /\ UNCHANGED <<typed, late, leaked, geometry, wrongRewrite>>

MissedReport ==
    /\ phase \in Reads
    /\ ~PendingInput \/ typed = TruncatedBurst
    \* A timeout with no typeahead, or a typed R that ends the read early.
    /\ delivered' = IF ~PendingInput THEN delivered
                    ELSE IF PreserveTruncatedInput THEN typed ELSE <<"b", "a">>
    /\ phase' = IF Saving THEN "command" ELSE IF LingerLate THEN "linger" ELSE "done"
    /\ raw' = (phase' = "linger")
    /\ late' = TRUE
    /\ UNCHANGED <<typed, leaked, geometry, savedGeometry, wrongRewrite>>

FinishCommand ==
    /\ phase = "command"
    /\ phase' = IF late /\ SweepLate THEN "sweep"
                ELSE IF savedGeometry = geometry THEN "rewriteProbe" ELSE "done"
    /\ raw' = (phase' \in RawPhases)
    /\ UNCHANGED <<typed, delivered, late, leaked, geometry, savedGeometry, wrongRewrite>>

\* The report arrives in the bounded drain window, or the terminal stays silent.
FinishDrain ==
    /\ phase \in Drains
    /\ phase' = "done" /\ raw' = FALSE /\ late' = FALSE
    /\ UNCHANGED <<typed, delivered, leaked, geometry, savedGeometry, wrongRewrite>>

DeliverLate ==
    /\ phase = "done" /\ late
    /\ late' = FALSE /\ leaked' = TRUE
    /\ UNCHANGED <<phase, raw, typed, delivered, geometry, savedGeometry, wrongRewrite>>

Interrupt ==
    /\ phase \in RawPhases
    /\ phase' = "interrupted"
    /\ raw' = ~RestoreOnInterrupt
    /\ UNCHANGED <<typed, delivered, late, leaked, geometry, savedGeometry, wrongRewrite>>

Resize ==
    /\ phase \in {"command", "rewriteProbe", "rewriteRead", "rewriteReady"}
    /\ geometry = "original" /\ geometry' = "resized"
    /\ UNCHANGED <<phase, raw, typed, delivered, late, leaked, savedGeometry, wrongRewrite>>

FinishRewrite ==
    /\ phase = "rewriteReady"
    /\ phase' = "done"
    /\ wrongRewrite' = (~RecheckGeometry /\ savedGeometry # geometry)
    /\ UNCHANGED <<raw, typed, delivered, late, leaked, geometry, savedGeometry>>

Next ==
    \/ Type \/ Probe \/ ReceiveReport \/ MissedReport \/ FinishCommand
    \/ FinishDrain \/ DeliverLate \/ Interrupt \/ Resize \/ FinishRewrite

Spec == Init /\ [][Next]_vars

TtyRestored == raw => phase \in RawPhases
TypeaheadPreserved == phase = "done" => delivered = typed
NoLeakedReport == ~leaked
RewriteUsesSavedGeometry == ~wrongRewrite
====
