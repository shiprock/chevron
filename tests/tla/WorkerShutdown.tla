------------------------- MODULE WorkerShutdown -------------------------
CONSTANTS WakeListener, WakeWatcher, ReleaseSubscribers, JoinBeforeRelease,
          InterruptClients, CancelScans, OwnReply

\* One busy daemon or an embedded restart. In the latter case the old
\* listener stays bound until after the actor exits and the socket is replaced.
VARIABLES restart, stopping, live, receipt, released, blocked, reaped
vars == <<restart, stopping, live, receipt, released, blocked, reaped>>

Owned == {"listener", "watchdog", "actor", "watcher", "metadata", "startup",
          "connection", "relay", "scan"}

Init ==
    /\ restart \in BOOLEAN
    /\ stopping = FALSE
    /\ live = (IF restart THEN Owned \ {"watchdog", "startup"} ELSE Owned)
    /\ blocked \in BOOLEAN
    /\ reaped = FALSE
    /\ receipt \in (IF restart THEN {FALSE} ELSE BOOLEAN)
    /\ released = FALSE

\* Registration succeeds but the listener times out before receiving
\* the reply. Dropping the reply must release the subscription, even
\* without further broadcasts. Abstract the actor processing its removal.
AbandonReply ==
    /\ ~stopping /\ "relay" \in live
    /\ live' = (live \ {"relay"}) \cup (IF OwnReply THEN {} ELSE {"orphan"})
    /\ UNCHANGED <<restart, stopping, receipt, released, blocked, reaped>>

Stop ==
    /\ ~stopping
    /\ stopping' = TRUE
    /\ UNCHANGED <<restart, live, receipt, released, blocked, reaped>>

\* A watchdog draining the spool can be waiting for an actor reply.
Commit ==
    /\ receipt
    /\ "actor" \in live
    /\ receipt' = FALSE
    /\ UNCHANGED <<restart, stopping, live, released, blocked, reaped>>

ListenerStopping ==
    /\ stopping /\ WakeListener
    /\ ~restart \/ "actor" \notin live

ActorStopping ==
    /\ stopping
    /\ restart \/ live \cap {"listener", "watchdog", "startup"} = {}

\* Socket shutdown interrupts a blocked read. ChildGuard then kills and
\* reaps the child before its supervisor returns. An ordinary scan may
\* finish at any time. The blocked case checks progress without a timeout.
Reap ==
    /\ ~reaped
    /\ ~blocked \/ (ActorStopping /\ CancelScans)
    /\ reaped' = TRUE
    /\ UNCHANGED <<restart, stopping, live, receipt, released, blocked>>

CanExit(w) ==
    CASE w = "orphan" -> ActorStopping
      [] w = "listener" -> ListenerStopping /\ live \cap {"connection", "relay"} = {}
      [] w = "connection" -> ListenerStopping /\ InterruptClients
      [] w = "relay" -> (ListenerStopping /\ ReleaseSubscribers) \/ ActorStopping
      [] w = "watchdog" -> stopping /\ "listener" \notin live /\ ~receipt
      [] w = "startup" -> stopping /\ "watchdog" \notin live
      [] w \in {"watcher", "metadata"} -> ActorStopping /\ WakeWatcher
      [] w = "actor" -> ActorStopping /\ live \cap {"watcher", "metadata", "scan"} = {}
      [] w = "scan" -> reaped

Exit ==
    /\ \E w \in live : CanExit(w) /\ live' = live \ {w}
    /\ UNCHANGED <<restart, stopping, receipt, released, blocked, reaped>>

Release ==
    /\ stopping /\ ~released
    /\ ~JoinBeforeRelease \/ live \cap Owned = {}
    /\ released' = TRUE
    /\ UNCHANGED <<restart, stopping, live, receipt, blocked, reaped>>

Done == released /\ live = {}
Next == AbandonReply \/ Stop \/ Commit \/ Reap \/ Exit \/ Release \/ (Done /\ UNCHANGED vars)
\* Each nonterminal step consumes one pending action, so weak fairness
\* suffices. A circular wait can stutter forever even with this assumption.
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
NoOrphanedSubscription == "orphan" \notin live
OwnersJoined == released => live \cap Owned = {}
ShutdownCompletes == stopping ~> Done
=========================================================================
