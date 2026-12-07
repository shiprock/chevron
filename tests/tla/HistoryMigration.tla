---- MODULE HistoryMigration ----
CONSTANTS RetryFailedImport, KeepExistingTarget, VerifyBeforePublish

VARIABLES sourcePresent, existingTarget, storageReady, phase, target, staging,
          crashed, newEvent
vars == <<sourcePresent, existingTarget, storageReady, phase, target, staging,
          crashed, newEvent>>

NeedsImport == sourcePresent /\ ~existingTarget

Init ==
    /\ sourcePresent \in BOOLEAN /\ existingTarget \in BOOLEAN
    /\ storageReady \in BOOLEAN
    /\ target = IF existingTarget THEN "existing" ELSE "absent"
    /\ phase = "off" /\ staging = "absent"
    /\ crashed = FALSE /\ newEvent = "unpublished"

Start ==
    /\ phase = "off"
    /\ phase' = "starting"
    \* A new startup discards an abandoned staging file.
    /\ staging' = IF sourcePresent /\ (target = "absent" \/ ~KeepExistingTarget)
                  THEN "copying" ELSE "absent"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, target, crashed, newEvent>>

FailCopy ==
    /\ phase = "starting" /\ staging = "copying" /\ ~storageReady
    /\ staging' = "absent"
    /\ phase' = IF RetryFailedImport THEN "off" ELSE "starting"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, target, crashed, newEvent>>

Repair ==
    /\ ~storageReady /\ storageReady' = TRUE
    /\ UNCHANGED <<sourcePresent, existingTarget, phase, target, staging, crashed, newEvent>>

VerifyCopy ==
    /\ phase = "starting" /\ staging = "copying" /\ storageReady
    /\ staging' = "verified"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, phase, target, crashed, newEvent>>

PublishCopy ==
    /\ phase = "starting"
    /\ staging = "verified" \/ (staging = "copying" /\ ~VerifyBeforePublish)
    /\ target' = IF staging = "verified" THEN "imported" ELSE "partial"
    /\ staging' = "absent"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, phase, crashed, newEvent>>

OpenTarget ==
    /\ phase = "starting" /\ staging = "absent"
    /\ target' = IF target = "absent" THEN "empty" ELSE target
    /\ phase' = "serving"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, staging, crashed, newEvent>>

Crash ==
    /\ phase # "off" /\ ~crashed
    /\ phase' = "off" /\ crashed' = TRUE
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, target, staging, newEvent>>

Spool ==
    /\ phase # "serving" /\ newEvent = "unpublished"
    /\ newEvent' = "spooled"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, phase, target, staging, crashed>>

Replay ==
    /\ phase = "serving" /\ newEvent = "spooled"
    /\ newEvent' = "committed"
    /\ UNCHANGED <<sourcePresent, existingTarget, storageReady, phase, target, staging, crashed>>

Next ==
    \/ Start \/ FailCopy \/ Repair \/ VerifyCopy \/ PublishCopy \/ OpenTarget
    \/ Crash \/ Spool \/ Replay

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Start) /\ WF_vars(VerifyCopy) /\ WF_vars(PublishCopy)
    /\ WF_vars(OpenTarget) /\ WF_vars(Replay)

ExistingTargetRetained == existingTarget => target = "existing"
NoPartialPublication == target # "partial"
NewEventRecoverable == newEvent = "committed" => target \in {"existing", "imported", "empty"}
LegacyHistoryRecovers == (NeedsImport /\ storageReady) ~> (target = "imported")
OfflineEventReplays == (storageReady /\ newEvent = "spooled") ~> (newEvent = "committed")
====
