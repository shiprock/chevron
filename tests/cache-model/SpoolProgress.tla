------------------------------ MODULE SpoolProgress -------------------------
EXTENDS Naturals, Sequences

CONSTANTS SkipFailed, RestartLimit
Ids == {"a", "b"}
Events == {"bad", "a-start", "a-capture", "a-retry", "b-start", "b-end"}
Capture == [id \in Ids |-> IF id = "a" THEN 42 ELSE 17]
orders == {
    <<"bad", "a-capture", "b-start", "a-retry", "a-start", "b-end">>,
    <<"bad", "a-start", "b-end", "a-capture", "b-start", "a-retry">>
}

VARIABLES order, kept, position, receipt, restarts, alive, failed,
          started, staged, finished, bytes
vars == <<order, kept, position, receipt, restarts, alive, failed,
          started, staged, finished, bytes>>

Init ==
    /\ order \in orders
    /\ kept = Events
    /\ position = 1
    /\ receipt = FALSE
    /\ restarts = 0
    /\ alive = TRUE
    /\ failed = FALSE
    /\ started = {}
    /\ staged = {}
    /\ finished = {}
    /\ bytes = [id \in Ids |-> 0]

Advance ==
    /\ alive /\ position \in DOMAIN order
    /\ receipt \/ order[position] \notin kept
    /\ kept' = kept \ {order[position]}
    /\ position' = position + 1
    /\ receipt' = FALSE
    /\ UNCHANGED <<order, restarts, alive, failed, started, staged, finished, bytes>>

Commit ==
    /\ alive /\ ~receipt /\ position \in DOMAIN order
    /\ LET e == order[position]
           begin == e \in {"a-start", "b-start"}
           id == IF e \in {"b-start", "b-end"} THEN "b" ELSE "a"
       IN
           /\ e \in kept \ {"bad"}
           /\ started' = IF begin THEN started \cup {id} ELSE started
           /\ staged' = IF begin THEN staged \ {id}
                         ELSE IF id \in started THEN staged ELSE staged \cup {id}
           /\ finished' = IF (begin /\ id \in staged) \/ (~begin /\ id \in started)
                           THEN finished \cup {id} ELSE finished
           /\ bytes' = IF e \in {"a-capture", "b-end"}
                        THEN [bytes EXCEPT ![id] = Capture[id]]
                        ELSE bytes
    /\ receipt' = TRUE
    /\ UNCHANGED <<order, kept, position, restarts, alive, failed>>

Fail ==
    /\ alive /\ ~receipt /\ position \in DOMAIN order
    /\ order[position] = "bad"
    /\ position' = IF SkipFailed THEN position + 1 ELSE 1
    /\ failed' = ~failed
    /\ UNCHANGED <<order, kept, receipt, restarts, alive, started, staged, finished, bytes>>

AnotherPass ==
    /\ alive /\ position > Len(order)
    /\ position' = 1
    /\ UNCHANGED <<order, kept, receipt, restarts, alive, failed, started, staged,
                   finished, bytes>>

Crash ==
    /\ alive /\ restarts < RestartLimit
    /\ alive' = FALSE
    /\ receipt' = FALSE
    /\ restarts' = restarts + 1
    /\ UNCHANGED <<order, kept, position, failed, started, staged, finished, bytes>>

Restart ==
    /\ ~alive
    /\ alive' = TRUE
    /\ position' = 1
    /\ UNCHANGED <<order, kept, receipt, restarts, failed, started, staged, finished, bytes>>

Replay == Advance \/ Commit \/ Fail \/ AnotherPass
Spec == Init /\ [][Replay \/ Crash \/ Restart]_vars /\ WF_vars(Replay) /\ WF_vars(Restart)

RowsBelongToTheirStarts ==
    /\ finished \subseteq started
    /\ staged \cap started = {}
    /\ \A id \in Ids : bytes[id] \in {0, Capture[id]}
    /\ "a-capture" \notin kept => bytes["a"] = Capture["a"]
    /\ "b-end" \notin kept => bytes["b"] = Capture["b"]

LaterCommandsFinish == <>(finished = Ids /\ kept = {"bad"})
=============================================================================
