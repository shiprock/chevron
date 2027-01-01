---- MODULE WireProtocol ----
\* Only VERSION and SHUTDOWN clients can reconnect to a legacy peer.
\* A second call on the same stream models a diagnostic followed by a retry.
EXTENDS Naturals, Sequences
CONSTANTS ExplicitOnly, FreshSocket, FreshId, MatchLog, KeepBudget, GateWork, CheckStatsCapability
VARIABLES phase, clock, limit, reason, stream, replies, logs, operation
vars == <<phase,clock,limit,reason,stream,replies,logs,operation>>

recovery == operation = "recovery"
Init == /\ operation \in {"recovery", "work", "stats"}
        /\ phase = "hello2" /\ clock = 0 /\ limit = 2
        /\ reason = "none" /\ stream = 1 /\ replies = <<>> /\ logs = <<>>

Hello == /\ phase = "hello2" /\ clock < limit
         /\ reason' \in {"accepted", "unsupported", "serverMismatch", "clientMismatch", "missingCapability", "bad", "closed"}
         /\ phase' = CASE reason' = "accepted" -> "json"
                        [] reason' \in {"serverMismatch","clientMismatch"} /\ (recovery \/ ~GateWork) -> "json"
                        [] (reason' = "unsupported" \/ ~ExplicitOnly) /\ (recovery \/ ~GateWork) -> "retry"
                        [] operation = "stats" /\ reason' = "missingCapability" /\ ~CheckStatsCapability -> "json"
                        [] OTHER -> "done"
         /\ UNCHANGED <<clock,limit,stream,replies,logs,operation>>

Reconnect == /\ phase = "retry" /\ clock < limit
             /\ stream' = IF FreshSocket THEN 2 ELSE stream
             /\ limit' = IF KeepBudget THEN limit ELSE clock + 2
             /\ phase' = "hello1"
             /\ UNCHANGED <<clock,reason,replies,logs,operation>>

Legacy == /\ phase = "hello1" /\ clock < limit
          /\ phase' \in {"legacy","done"}
          /\ UNCHANGED <<clock,limit,reason,stream,replies,logs,operation>>

Call == /\ phase = "json" /\ clock < limit
        /\ Len(replies) < 2
        /\ LET id == IF FreshId THEN Len(replies) + 1 ELSE 1
           IN /\ replies' = Append(replies, id)
              /\ logs' = Append(logs, IF MatchLog THEN id ELSE stream)
        \* A subscription is terminal. Its unsolicited frames are not calls.
        /\ phase' \in IF operation # "work" THEN {phase,"done"} ELSE {phase,"relay","done"}
        /\ UNCHANGED <<clock,limit,reason,stream,operation>>

Tick == /\ phase \notin {"done", "relay"} /\ clock < limit
        /\ clock' = clock + 1
        /\ UNCHANGED <<phase,limit,reason,stream,replies,logs,operation>>

V1Call == /\ phase = "legacy" /\ clock < limit
          /\ phase' = "done"
          /\ UNCHANGED <<clock,limit,reason,stream,replies,logs,operation>>

Disconnect == /\ phase = "relay"
              /\ phase' = "done"
              /\ UNCHANGED <<clock,limit,reason,stream,replies,logs,operation>>

Next == Disconnect \/ V1Call \/ Hello \/ Reconnect \/ Legacy \/ Call \/ Tick
Spec == Init /\ [][Next]_vars
ExplicitRejection == phase \in {"retry","hello1","legacy"} => reason = "unsupported"
CompatibleWork == ~recovery /\ phase \in {"json","relay","retry","hello1","legacy"}
                  => reason = "accepted" /\ stream = 1
StatsAuthorized == operation = "stats" /\ replies # <<>> => reason = "accepted"
SeparateStreams == phase \in {"hello1","legacy"} => stream = 2
OriginalDeadline == (ENABLED Call \/ ENABLED V1Call) => clock < 2
UniqueIds == Len(replies) = 2 => replies[1] # replies[2]
Correlated == logs = replies
====
