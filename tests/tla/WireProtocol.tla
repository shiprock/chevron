---- MODULE WireProtocol ----
\* A finite client, with a possible legacy reconnect before application data.
\* A second call on the same stream models a diagnostic followed by a retry.
EXTENDS Naturals, Sequences
CONSTANTS ExplicitOnly, FreshSocket, FreshId, MatchLog, KeepBudget
VARIABLES phase, clock, limit, reason, stream, replies, logs
vars == <<phase,clock,limit,reason,stream,replies,logs>>

Init == /\ phase = "hello2" /\ clock = 0 /\ limit = 2
        /\ reason = "none" /\ stream = 1 /\ replies = <<>> /\ logs = <<>>

Hello == /\ phase = "hello2" /\ clock < limit
         /\ reason' \in {"accepted", "unsupported", "missingCapability", "bad", "closed"}
         /\ phase' = CASE reason' = "accepted" -> "json"
                        [] reason' = "unsupported" \/ ~ExplicitOnly -> "retry"
                        [] OTHER -> "done"
         /\ UNCHANGED <<clock,limit,stream,replies,logs>>

Reconnect == /\ phase = "retry" /\ clock < limit
             /\ stream' = IF FreshSocket THEN 2 ELSE stream
             /\ limit' = IF KeepBudget THEN limit ELSE clock + 2
             /\ phase' = "hello1"
             /\ UNCHANGED <<clock,reason,replies,logs>>

Legacy == /\ phase = "hello1" /\ clock < limit
          /\ phase' \in {"legacy","done"}
          /\ UNCHANGED <<clock,limit,reason,stream,replies,logs>>

Call == /\ phase = "json" /\ clock < limit
        /\ Len(replies) < 2
        /\ LET id == IF FreshId THEN Len(replies) + 1 ELSE 1
           IN /\ replies' = Append(replies, id)
              /\ logs' = Append(logs, IF MatchLog THEN id ELSE stream)
        \* A subscription is terminal. Its unsolicited frames are not calls.
        /\ phase' \in {phase,"relay","done"}
        /\ UNCHANGED <<clock,limit,reason,stream>>

Tick == /\ phase \notin {"done", "relay"} /\ clock < limit
        /\ clock' = clock + 1
        /\ UNCHANGED <<phase,limit,reason,stream,replies,logs>>

V1Call == /\ phase = "legacy" /\ clock < limit
          /\ phase' = "done"
          /\ UNCHANGED <<clock,limit,reason,stream,replies,logs>>

Disconnect == /\ phase = "relay"
              /\ phase' = "done"
              /\ UNCHANGED <<clock,limit,reason,stream,replies,logs>>

Next == Disconnect \/ V1Call \/ Hello \/ Reconnect \/ Legacy \/ Call \/ Tick
Spec == Init /\ [][Next]_vars
ExplicitRejection == phase \in {"retry","hello1","legacy"} => reason = "unsupported"
SeparateStreams == phase \in {"hello1","legacy"} => stream = 2
OriginalDeadline == (ENABLED Call \/ ENABLED V1Call) => clock < 2
UniqueIds == Len(replies) = 2 => replies[1] # replies[2]
Correlated == logs = replies
====
