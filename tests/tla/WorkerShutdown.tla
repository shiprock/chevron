------------------------- MODULE WorkerShutdown -------------------------
CONSTANTS WakeListener, WakeWatcher, ReleaseSubscribers, JoinBeforeRelease

\* One busy daemon or an embedded restart. In the latter case the old
\* listener stays bound until after the actor exits and the socket is replaced.
VARIABLES restart, stopping, live, receipt, released
vars == <<restart, stopping, live, receipt, released>>

Owned == {"listener", "watchdog", "actor", "watcher"}

Init ==
    /\ restart \in BOOLEAN
    /\ stopping = FALSE
    /\ live = (IF restart THEN Owned \ {"watchdog"} ELSE Owned)
                \cup {"relay", "scan"}
    /\ receipt \in (IF restart THEN {FALSE} ELSE BOOLEAN)
    /\ released = FALSE

Stop ==
    /\ ~stopping
    /\ stopping' = TRUE
    /\ UNCHANGED <<restart, live, receipt, released>>

\* A watchdog draining the spool can be waiting for an actor reply.
Commit ==
    /\ receipt
    /\ "actor" \in live
    /\ receipt' = FALSE
    /\ UNCHANGED <<restart, stopping, live, released>>

ActorStopping ==
    /\ stopping
    /\ restart \/ live \cap {"listener", "watchdog"} = {}

CanExit(w) ==
    CASE w = "listener" -> stopping /\ WakeListener /\ (~restart \/ "actor" \notin live)
      [] w = "watchdog" -> stopping /\ "listener" \notin live /\ ~receipt
      [] w = "watcher" -> ActorStopping /\ WakeWatcher
      [] w = "actor" -> ActorStopping /\ "watcher" \notin live
                          /\ (ReleaseSubscribers \/ "relay" \notin live)
      [] w = "relay" -> "actor" \notin live
      [] w = "scan" -> TRUE

\* Scans can finish before or after shutdown. Sending completion to a
\* disconnected receiver does not require the actor to acknowledge it.
Exit ==
    /\ \E w \in live : CanExit(w) /\ live' = live \ {w}
    /\ UNCHANGED <<restart, stopping, receipt, released>>

Release ==
    /\ stopping /\ ~released
    /\ ~JoinBeforeRelease \/ live \cap Owned = {}
    /\ released' = TRUE
    /\ UNCHANGED <<restart, stopping, live, receipt>>

Done == released /\ live = {}
Next == Stop \/ Commit \/ Exit \/ Release \/ (Done /\ UNCHANGED vars)
\* Each nonterminal step consumes one pending action, so weak fairness
\* suffices. A circular wait can stutter forever even with this assumption.
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
OwnersJoined == released => live \cap Owned = {}
ShutdownCompletes == stopping ~> Done
=========================================================================
