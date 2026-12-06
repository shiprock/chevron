---- MODULE LiveCache ----
EXTENDS Integers
CONSTANTS IdleSample, LastVersion
VARIABLES version, cached, fresh, scanning, mailbox, render, painted
vars == <<version, cached, fresh, scanning, mailbox, render, painted>>

Init ==
    /\ version = 0 /\ cached = 0 /\ painted = 0 /\ fresh = TRUE
    /\ scanning = -1 /\ mailbox = FALSE /\ render = FALSE

Edit ==
    /\ version < LastVersion
    /\ version' = version + 1
    \* A worktree edit may have no matching watch.
    /\ mailbox' \in {mailbox, TRUE}
    /\ UNCHANGED <<cached, fresh, scanning, render, painted>>

Expire ==
    /\ fresh /\ cached # version
    /\ fresh' = FALSE
    /\ UNCHANGED <<version, cached, scanning, mailbox, render, painted>>

Heartbeat ==
    /\ IdleSample /\ ~mailbox
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, render, painted>>

ReadHint ==
    /\ mailbox /\ ~render
    /\ mailbox' = FALSE /\ render' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, painted>>

Sample ==
    /\ render
    /\ painted' = cached
    /\ scanning' = IF ~fresh /\ scanning = -1 THEN version ELSE scanning
    /\ render' = FALSE
    /\ UNCHANGED <<version, cached, fresh, mailbox>>

Finish ==
    /\ scanning # -1
    /\ cached' = scanning /\ scanning' = -1 /\ fresh' = TRUE
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, render, painted>>

Next == Edit \/ Expire \/ Heartbeat \/ ReadHint \/ Sample \/ Finish
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Expire) /\ WF_vars(Heartbeat) /\ WF_vars(ReadHint)
    /\ WF_vars(Sample) /\ WF_vars(Finish)

FinalEditEventuallyPaints == (version = LastVersion) ~> (painted = LastVersion)
====
