----------------------------- MODULE RedrawDelivery -------------------------
EXTENDS Naturals

CONSTANTS KeepRetrying, LastVersion, RetryLimit, None
VARIABLES phase, connected, attempts, version, painted, mailbox, debounce, render
vars == <<phase, connected, attempts, version, painted, mailbox, debounce, render>>

Init ==
    /\ phase = "initial"
    /\ connected = TRUE
    /\ attempts = 0
    /\ version = 0
    /\ painted = 0
    /\ mailbox = FALSE
    /\ debounce = FALSE
    /\ render = None

Change ==
    /\ version < LastVersion
    /\ version' = version + 1
    /\ mailbox' = connected
    /\ UNCHANGED <<phase, connected, attempts, painted, debounce, render>>

ReadHint ==
    /\ mailbox
    /\ mailbox' = FALSE
    /\ debounce' = TRUE
    /\ UNCHANGED <<phase, connected, attempts, version, painted, render>>

StartRender ==
    /\ debounce /\ render = None
    /\ debounce' = FALSE
    /\ render' = version
    /\ UNCHANGED <<phase, connected, attempts, version, painted, mailbox>>

Paint ==
    /\ render # None
    /\ painted' = render
    /\ render' = None
    /\ UNCHANGED <<phase, connected, attempts, version, mailbox, debounce>>

Disconnect ==
    /\ phase = "initial"
    /\ phase' = "down"
    /\ connected' = FALSE
    /\ mailbox' = FALSE
    /\ UNCHANGED <<attempts, version, painted, debounce, render>>

RetryWhileDown ==
    /\ phase = "down" /\ attempts < RetryLimit
    /\ attempts' = attempts + 1
    /\ UNCHANGED <<phase, connected, version, painted, mailbox, debounce, render>>

Recover ==
    /\ phase = "down"
    /\ phase' = "recovered"
    /\ UNCHANGED <<connected, attempts, version, painted, mailbox, debounce, render>>

Reconnect ==
    /\ phase = "recovered" /\ ~connected
    /\ KeepRetrying \/ attempts < RetryLimit
    /\ connected' = TRUE
    /\ debounce' = TRUE
    /\ UNCHANGED <<phase, attempts, version, painted, mailbox, render>>

Next == Change \/ ReadHint \/ StartRender \/ Paint
        \/ Disconnect \/ RetryWhileDown \/ Recover \/ Reconnect

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(ReadHint) /\ WF_vars(StartRender) /\ WF_vars(Paint)
    /\ WF_vars(Recover) /\ WF_vars(Reconnect)

FinalVersionEventuallyPaints == (version = LastVersion) ~> (painted = LastVersion)
=============================================================================
