---- MODULE HistoryPowerLoss ----
CONSTANTS SyncCommit, SyncPayload, SyncDirectory
Events == {"start", "end"}
Sources == {"live", "replay"}
VARIABLES db, spool, confirmed, lostPower
vars == <<db, spool, confirmed, lostPower>>

Init ==
    /\ db = [visible |-> {}, stable |-> {}, receipts |-> [s \in Sources |-> {}]]
    /\ spool = [visible |-> {}, names |-> {}, data |-> {}, publishing |-> {}]
    /\ confirmed = [live |-> {}, offline |-> {}, replay |-> {}]
    /\ lostPower = FALSE

Commit(e, source) ==
    /\ e \notin db.receipts[source]
    /\ source = "replay" => e \in spool.visible
    /\ LET committed == db.visible \cup {e} IN
        db' = [db EXCEPT !.visible = committed,
                         !.stable = IF SyncCommit THEN committed ELSE @,
                         !.receipts[source] = @ \cup {e}]
    /\ UNCHANGED <<spool, confirmed, lostPower>>

Ack(e) ==
    /\ e \in db.receipts["live"]
    /\ db' = [db EXCEPT !.receipts["live"] = @ \ {e}]
    /\ confirmed' = [confirmed EXCEPT !.live = @ \cup {e}]
    /\ UNCHANGED <<spool, lostPower>>

Rename(e) ==
    /\ e \notin spool.publishing \cup confirmed.offline
    /\ e \notin confirmed.live
    \* Syncing the staging file makes its payload persistent, without
    \* persisting the final name used by replay.
    /\ spool' = [spool EXCEPT !.visible = @ \cup {e},
                               !.data = IF SyncPayload THEN @ \cup {e} ELSE @,
                               !.publishing = @ \cup {e}]
    /\ UNCHANGED <<db, confirmed, lostPower>>

ReportSpool(e) ==
    /\ e \in spool.publishing
    \* Replay can commit and unlink the file between rename and sync.
    /\ spool' = [spool EXCEPT !.publishing = @ \ {e},
                               !.names = IF SyncDirectory THEN spool.visible ELSE @]
    /\ confirmed' = [confirmed EXCEPT !.offline = @ \cup {e}]
    /\ UNCHANGED <<db, lostPower>>

Unlink(e) ==
    /\ e \in spool.visible \cap db.receipts["replay"]
    /\ db' = [db EXCEPT !.receipts["replay"] = @ \ {e}]
    /\ spool' = [spool EXCEPT !.visible = @ \ {e}]
    /\ confirmed' = [confirmed EXCEPT !.replay = @ \cup {e}]
    /\ UNCHANGED lostPower

FlushDatabase ==
    /\ db' = [db EXCEPT !.stable = db.visible]
    /\ UNCHANGED <<spool, confirmed, lostPower>>

FlushPayload(e) ==
    /\ e \in spool.visible
    /\ spool' = [spool EXCEPT !.data = @ \cup {e}]
    /\ UNCHANGED <<db, confirmed, lostPower>>

FlushDirectory ==
    /\ spool' = [spool EXCEPT !.names = spool.visible]
    /\ UNCHANGED <<db, confirmed, lostPower>>

PowerCut ==
    /\ db' = [db EXCEPT !.visible = db.stable, !.receipts = [s \in Sources |-> {}]]
    /\ spool' = [spool EXCEPT !.visible = spool.names \cap spool.data, !.publishing = {}]
    /\ lostPower' = TRUE
    /\ UNCHANGED confirmed

Next ==
    /\ ~lostPower
    /\ \/ FlushDatabase \/ FlushDirectory \/ PowerCut
       \/ \E e \in Events :
             Ack(e) \/ Rename(e) \/ ReportSpool(e) \/ Unlink(e) \/ FlushPayload(e)
             \/ \E s \in Sources : Commit(e, s)

Spec == Init /\ [][Next]_vars

Available == db.visible \cup spool.visible
PowerAckSurvives == confirmed.live \subseteq db.visible
PowerSpoolSurvives == confirmed.offline \subseteq Available
PowerReplaySurvives == confirmed.replay \subseteq Available
====
