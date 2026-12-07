---------------------------- MODULE EvictionProgress -------------------------
CONSTANT LocalCutoff
VARIABLES phase, evicted, churn
vars == <<phase, evicted, churn>>

Init ==
    /\ phase = "queued"
    /\ evicted = FALSE
    /\ churn = FALSE

Start ==
    /\ phase = "queued"
    /\ phase' = "scanning"
    /\ evicted' = FALSE
    /\ UNCHANGED churn

EvictOther ==
    /\ phase = "scanning"
    /\ evicted' = TRUE
    /\ churn' = ~churn
    /\ UNCHANGED phase

Finish ==
    /\ phase = "scanning"
    /\ phase' = IF LocalCutoff \/ ~evicted THEN "installed" ELSE "queued"
    /\ UNCHANGED <<evicted, churn>>

Spec ==
    /\ Init /\ [][Start \/ EvictOther \/ Finish]_vars
    /\ WF_vars(Start) /\ WF_vars(Finish)

QuietSnapshotEventuallyInstalls == <>(phase = "installed")
=============================================================================
