---- MODULE LiveCache ----
EXTENDS Integers
CONSTANTS IdleSample, LastVersion, GuardWatchGeneration
VARIABLES version, cached, fresh, scanning, mailbox, render, painted,
          watch, callback, lastEditDuringGap, acceptedOldCallback
watchVars == <<watch, callback, lastEditDuringGap, acceptedOldCallback>>
vars == <<version, cached, fresh, scanning, mailbox, render, painted, watchVars>>

Init ==
    /\ version = 0 /\ cached = 0 /\ painted = 0 /\ fresh = TRUE
    /\ scanning = -1 /\ mailbox = FALSE /\ render = FALSE
    /\ watch = "old" /\ callback = "none"
    /\ lastEditDuringGap = FALSE /\ acceptedOldCallback = FALSE

Edit ==
    /\ version < LastVersion
    /\ version' = version + 1
    /\ lastEditDuringGap' = (watch = "gap")
    \* An edit may have no matching watch. During the gap it cannot emit a callback.
    /\ callback' \in (IF watch # "gap" /\ callback = "none"
                     THEN {callback, watch} ELSE {callback})
    /\ UNCHANGED <<cached, fresh, scanning, mailbox, render, painted, watch,
                   acceptedOldCallback>>

DropWatch ==
    /\ watch = "old" /\ watch' = "gap"
    /\ UNCHANGED <<version, cached, fresh, scanning, mailbox, render, painted,
                   callback, lastEditDuringGap, acceptedOldCallback>>

RegisterWatch ==
    /\ watch = "gap" /\ watch' = "new"
    \* Handling the topology change also invalidates the cache and sends a hint.
    /\ fresh' = FALSE /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, scanning, render, painted, callback,
                   lastEditDuringGap, acceptedOldCallback>>

DeliverCallback ==
    /\ callback # "none" /\ watch # "gap"
    /\ callback' = "none"
    /\ LET current == (callback = watch)
           accept == (~GuardWatchGeneration \/ current)
       IN /\ fresh' = IF accept THEN FALSE ELSE fresh
          /\ mailbox' = (mailbox \/ accept)
          /\ acceptedOldCallback' = (acceptedOldCallback \/ (accept /\ ~current))
    /\ UNCHANGED <<version, cached, scanning, render, painted, watch, lastEditDuringGap>>

Expire ==
    /\ fresh /\ cached # version
    /\ fresh' = FALSE
    /\ UNCHANGED <<version, cached, scanning, mailbox, render, painted>>
    /\ UNCHANGED watchVars

Heartbeat ==
    /\ IdleSample /\ ~mailbox
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, render, painted>>
    /\ UNCHANGED watchVars

ReadHint ==
    /\ mailbox /\ ~render
    /\ mailbox' = FALSE /\ render' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, painted>>
    /\ UNCHANGED watchVars

Sample ==
    /\ render
    /\ painted' = cached
    /\ scanning' = IF ~fresh /\ scanning = -1 THEN version ELSE scanning
    /\ render' = FALSE
    /\ UNCHANGED <<version, cached, fresh, mailbox>>
    /\ UNCHANGED watchVars

Finish ==
    /\ scanning # -1
    /\ cached' = scanning /\ scanning' = -1 /\ fresh' = TRUE
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, render, painted>>
    /\ UNCHANGED watchVars

Next ==
    \/ Edit \/ DropWatch \/ RegisterWatch \/ DeliverCallback
    \/ Expire \/ Heartbeat \/ ReadHint \/ Sample \/ Finish
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Expire) /\ WF_vars(Heartbeat) /\ WF_vars(ReadHint)
    /\ WF_vars(Sample) /\ WF_vars(Finish)
    /\ WF_vars(RegisterWatch) /\ WF_vars(DeliverCallback)

FinalEditEventuallyPaints == (version = LastVersion) ~> (painted = LastVersion)
OldWatchCallbackIgnored == ~acceptedOldCallback
WatchGapRecovers ==
    (version = LastVersion /\ lastEditDuringGap /\ watch = "gap")
        ~> (watch = "new" /\ painted = LastVersion)
====
