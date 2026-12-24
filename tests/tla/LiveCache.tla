---- MODULE LiveCache ----
EXTENDS Integers
CONSTANTS IdleSample, LastVersion, GuardWatchGeneration, OwedRedraw,
          ReportSeesInstall, UseCachedCounts, Covered, SignalCovered
\* Worktree watch callbacks leave the snapshot servable. `invalid` marks a
\* snapshot that a Git metadata change outdated, such as another tool
\* rewriting the index without changing the counts. The daemon never serves
\* it, so a prompt sampled then paints the branch without counts (-1). A
\* prompt that waited for a scan reports the miss after painting
\* (`report`); the report sets `owed` so the next installed scan repaints
\* it, or hints at once if a scan installed after the sample.
VARIABLES version, cached, fresh, scanning, mailbox, render, painted,
          watch, callback, lastEditDuringGap, acceptedOldCallback, invalid, owed,
          report, metaChanges
watchVars == <<watch, callback, lastEditDuringGap, acceptedOldCallback>>
metaVars == <<invalid, owed, report, metaChanges>>
vars == <<version, cached, fresh, scanning, mailbox, render, painted, watchVars,
          metaVars>>

Init ==
    /\ version = 0 /\ cached = 0 /\ painted = 0 /\ fresh = TRUE
    /\ scanning = -1 /\ mailbox = FALSE /\ render = FALSE
    /\ watch = "old" /\ callback = "none"
    /\ lastEditDuringGap = FALSE /\ acceptedOldCallback = FALSE
    /\ invalid = FALSE /\ owed = FALSE /\ report = FALSE /\ metaChanges = 0

Edit ==
    /\ version < LastVersion
    /\ version' = version + 1
    /\ lastEditDuringGap' = (watch = "gap")
    \* In the heartbeat-free scenario, edits outside a replacement gap
    \* have a matching watch. Coalesce callbacks for the same generation.
    /\ callback' \in (IF Covered /\ SignalCovered /\ watch # "gap" THEN {watch}
                     ELSE IF watch # "gap" /\ callback = "none"
                     THEN {callback, watch} ELSE {callback})
    /\ UNCHANGED <<cached, fresh, scanning, mailbox, render, painted, watch,
                   acceptedOldCallback>>
    /\ UNCHANGED metaVars

DropWatch ==
    /\ watch = "old" /\ watch' = "gap"
    /\ UNCHANGED <<version, cached, fresh, scanning, mailbox, render, painted,
                   callback, lastEditDuringGap, acceptedOldCallback>>
    /\ UNCHANGED metaVars

\* -2 denotes a scan invalidated in flight. Its rejection sends a retry hint.
InvalidateScan == IF scanning = -1 THEN -1 ELSE -2

RegisterWatch ==
    /\ watch = "gap" /\ watch' = "new"
    \* Handling the topology change also invalidates the cache and sends a hint.
    /\ scanning' = InvalidateScan
    /\ fresh' = FALSE /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, render, painted, callback,
                   lastEditDuringGap, acceptedOldCallback>>
    /\ UNCHANGED metaVars

DeliverCallback ==
    /\ callback # "none" /\ watch # "gap"
    /\ callback' = "none"
    /\ LET current == (callback = watch)
           accept == (~GuardWatchGeneration \/ current)
       IN /\ scanning' = IF accept THEN InvalidateScan ELSE scanning
          /\ fresh' = IF accept THEN FALSE ELSE fresh
          /\ mailbox' = (mailbox \/ accept)
          /\ acceptedOldCallback' = (acceptedOldCallback \/ (accept /\ ~current))
    /\ UNCHANGED <<version, cached, render, painted, watch, lastEditDuringGap>>
    /\ UNCHANGED metaVars

\* A Git metadata change with no effect on the counts.
MetadataChange ==
    /\ metaChanges < 2
    /\ metaChanges' = metaChanges + 1
    /\ scanning' = InvalidateScan
    /\ invalid' = TRUE /\ fresh' = FALSE /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, render, painted, owed, report>>
    /\ UNCHANGED watchVars

Expire ==
    /\ fresh /\ cached # version
    /\ fresh' = FALSE
    /\ UNCHANGED <<version, cached, scanning, mailbox, render, painted>>
    /\ UNCHANGED metaVars
    /\ UNCHANGED watchVars

Heartbeat ==
    /\ IdleSample /\ ~mailbox
    /\ mailbox' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, render, painted>>
    /\ UNCHANGED metaVars
    /\ UNCHANGED watchVars

ReadHint ==
    /\ mailbox /\ ~render
    /\ mailbox' = FALSE /\ render' = TRUE
    /\ UNCHANGED <<version, cached, fresh, scanning, painted>>
    /\ UNCHANGED metaVars
    /\ UNCHANGED watchVars

Sample ==
    /\ render
    /\ LET miss == invalid \/ ~UseCachedCounts
       IN /\ painted' = IF miss THEN -1 ELSE cached
          /\ report' = (report \/ miss)
    /\ scanning' = IF ~fresh /\ scanning = -1 THEN version ELSE scanning
    /\ render' = FALSE
    /\ UNCHANGED <<version, cached, fresh, mailbox, invalid, owed, metaChanges>>
    /\ UNCHANGED watchVars

\* The countless paint reaches the daemon, possibly after the scan it waited
\* for installed. `~invalid` means a scan installed since the sample.
ReportFallback ==
    /\ report /\ report' = FALSE
    /\ IF ReportSeesInstall /\ ~invalid
          THEN mailbox' = TRUE /\ owed' = owed
          ELSE owed' = TRUE /\ mailbox' = mailbox
    /\ UNCHANGED <<version, cached, fresh, scanning, render, painted, invalid,
                   metaChanges>>
    /\ UNCHANGED watchVars

Finish ==
    /\ scanning # -1
    /\ scanning' = -1
    /\ IF scanning = -2
       THEN /\ mailbox' = TRUE
            /\ UNCHANGED <<cached, fresh, invalid, owed>>
       ELSE /\ cached' = scanning /\ fresh' = TRUE /\ invalid' = FALSE
            /\ mailbox' = (mailbox \/ scanning # cached \/ (OwedRedraw /\ owed))
            /\ owed' = FALSE
    /\ UNCHANGED <<version, render, painted, report, metaChanges>>
    /\ UNCHANGED watchVars

Next ==
    \/ Edit \/ DropWatch \/ RegisterWatch \/ DeliverCallback \/ MetadataChange
    \/ Expire \/ Heartbeat \/ ReadHint \/ Sample \/ ReportFallback \/ Finish
Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Expire) /\ WF_vars(Heartbeat) /\ WF_vars(ReadHint)
    /\ WF_vars(Sample) /\ WF_vars(ReportFallback) /\ WF_vars(Finish)
    /\ WF_vars(RegisterWatch) /\ WF_vars(DeliverCallback)

FinalEditEventuallyPaints == (version = LastVersion) ~> (painted = LastVersion)
OldWatchCallbackIgnored == ~acceptedOldCallback
\* A prompt painted without counts is repainted with counts without waiting
\* for the idle heartbeat.
CountlessPaintRepaints == (painted = -1) ~> (painted # -1)
\* With no heartbeat and finitely many edits, rendering eventually goes quiet.
IdleSettles == <>[] (~mailbox /\ ~render)
WatchGapRecovers ==
    (version = LastVersion /\ lastEditDuringGap /\ watch = "gap")
        ~> (watch = "new" /\ painted = LastVersion)
====
