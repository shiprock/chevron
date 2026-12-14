---- MODULE LiveCache ----
EXTENDS Integers
CONSTANTS IdleSample, LastVersion, GuardWatchGeneration, OwedRedraw
\* `invalid` marks a snapshot a watch event outdated. The daemon never serves
\* it, so a prompt sampled then paints the branch without counts (-1) and
\* `owed` records that the next installed scan must repaint it.
VARIABLES version, cached, fresh, scanning, mailbox, render, painted,
          watch, callback, lastEditDuringGap, acceptedOldCallback, invalid, owed
watchVars == <<watch, callback, lastEditDuringGap, acceptedOldCallback>>
vars == <<version, cached, fresh, scanning, mailbox, render, painted, watchVars,
          invalid, owed>>

Init ==
    /\ version = 0 /\ cached = 0 /\ painted = 0 /\ fresh = TRUE
    /\ scanning = -1 /\ mailbox = FALSE /\ render = FALSE
    /\ watch = "old" /\ callback = "none"
    /\ lastEditDuringGap = FALSE /\ acceptedOldCallback = FALSE
    /\ invalid = FALSE /\ owed = FALSE

Edit ==
    /\ version < LastVersion
    /\ version' = version + 1
    /\ lastEditDuringGap' = (watch = "gap")
    \* An edit may have no matching watch. During the gap it cannot emit a callback.
    /\ callback' \in (IF watch # "gap" /\ callback = "none"
                     THEN {callback, watch} ELSE {callback})
    /\ UNCHANGED <<cached, fresh, scanning, mailbox, render, painted, watch,
                   acceptedOldCallback, invalid, owed>>

DropWatch ==
    /\ watch = "old" /\ watch' = "gap"
    /\ UNCHANGED <<version, cached, fresh, scanning, mailbox, render, painted,
                   callback, lastEditDuringGap, acceptedOldCallback, invalid, owed>>

RegisterWatch ==
    /\ watch = "gap" /\ watch' = "new"
    \* Handling the topology change also invalidates the cache and sends a hint.
    /\ fresh' = FALSE /\ mailbox' = TRUE /\ invalid' = TRUE
    /\ UNCHANGED <<version, cached, scanning, render, painted, callback,
                   lastEditDuringGap, acceptedOldCallback, owed>>

DeliverCallback ==
    /\ callback # "none" /\ watch # "gap"
    /\ callback' = "none"
    /\ LET current == (callback = watch)
           accept == (~GuardWatchGeneration \/ current)
       IN /\ fresh' = IF accept THEN FALSE ELSE fresh
          /\ mailbox' = (mailbox \/ accept)
          /\ invalid' = (invalid \/ accept)
          /\ acceptedOldCallback' = (acceptedOldCallback \/ (accept /\ ~current))
    /\ UNCHANGED <<version, cached, scanning, render, painted, watch, lastEditDuringGap,
                   owed>>

Expire ==
    /\ fresh /\ cached # version
    /\ fresh' = FALSE
    /\ UNCHANGED <<version, cached, scanning, mailbox, render, painted, invalid, owed>>
    /\ UNCHANGED watchVars

Heartbeat ==
    /\ IdleSample /\ ~mailbox
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, render, painted, invalid, owed>>
    /\ UNCHANGED watchVars

ReadHint ==
    /\ mailbox /\ ~render
    /\ mailbox' = FALSE /\ render' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, painted, invalid, owed>>
    /\ UNCHANGED watchVars

Sample ==
    /\ render
    /\ painted' = IF invalid THEN -1 ELSE cached
    /\ owed' = (owed \/ invalid)
    /\ scanning' = IF ~fresh /\ scanning = -1 THEN version ELSE scanning
    /\ render' = FALSE
    /\ UNCHANGED <<version, cached, fresh, mailbox, invalid>>
    /\ UNCHANGED watchVars

Finish ==
    /\ scanning # -1
    /\ cached' = scanning /\ scanning' = -1 /\ fresh' = TRUE /\ invalid' = FALSE
    \* Hint only for changed counts or a prompt painted without counts.
    /\ mailbox' = (mailbox \/ scanning # cached \/ (OwedRedraw /\ owed))
    /\ owed' = (owed /\ ~OwedRedraw)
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
\* A prompt painted without counts is repainted with counts without waiting
\* for the idle heartbeat.
CountlessPaintRepaints == (painted = -1) ~> (painted # -1)
WatchGapRecovers ==
    (version = LastVersion /\ lastEditDuringGap /\ watch = "gap")
        ~> (watch = "new" /\ painted = LastVersion)
====
