------------------------- MODULE WorkerShutdown -------------------------
EXTENDS Naturals
CONSTANTS WakeListener, WakeWatcher, ReleaseSubscribers, JoinBeforeRelease,
          InterruptClients, CancelScans, OwnReply, CoalesceEvents, RescanOverflow

\* One busy daemon or an embedded restart. In the latter case the old
\* listener stays bound until after the actor exits and the socket is replaced.
VARIABLES restart, stopping, live, receipt, released, blocked, reaped
VARIABLES dirty, batch, wakes
events == <<dirty, batch, wakes>>
workers == <<restart, stopping, live, receipt, released, blocked, reaped>>
vars == <<workers, events>>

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
    /\ dirty = {} /\ batch = {} /\ wakes = 0

\* Model one slow consumer with room for one distinct path. Repeated
\* notifications may queue at most one wake before the FIFO stop marker.
\* Later arrivals cannot get ahead of the marker.
Edit ==
    /\ ~stopping
    /\ \E path \in {"a", "b"} :
         /\ dirty' = dirty \cup {path}
         /\ batch' = IF batch = {} \/ batch = {path} THEN {path}
                      ELSE IF RescanOverflow THEN {"rescan"} ELSE batch
    /\ wakes' = IF CoalesceEvents THEN 1 ELSE wakes + 1
    /\ UNCHANGED workers

Drain ==
    /\ wakes > 0
    /\ dirty' = {} /\ batch' = {} /\ wakes' = 0
    /\ UNCHANGED workers

OneWake == wakes <= 1
Covered == dirty = {} \/ (wakes = 1 /\ (batch = {"rescan"} \/ batch = dirty))

\* Registration succeeds but the listener times out before receiving
\* the reply. Dropping the reply must release the subscription, even
\* without further broadcasts. Abstract the actor processing its removal.
AbandonReply ==
    /\ ~stopping /\ "relay" \in live
    /\ live' = (live \ {"relay"}) \cup (IF OwnReply THEN {} ELSE {"orphan"})
    /\ UNCHANGED <<events, restart, stopping, receipt, released, blocked, reaped>>

Stop ==
    /\ ~stopping
    /\ stopping' = TRUE
    /\ UNCHANGED <<events, restart, live, receipt, released, blocked, reaped>>

\* A watchdog draining the spool can be waiting for an actor reply.
Commit ==
    /\ receipt
    /\ "actor" \in live
    /\ receipt' = FALSE
    /\ UNCHANGED <<events, restart, stopping, live, released, blocked, reaped>>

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
    /\ UNCHANGED <<events, restart, stopping, live, receipt, released, blocked>>

CanExit(w) ==
    CASE w = "orphan" -> ActorStopping
      [] w = "listener" -> ListenerStopping /\ live \cap {"connection", "relay"} = {}
      [] w = "connection" -> ListenerStopping /\ InterruptClients
      [] w = "relay" -> (ListenerStopping /\ ReleaseSubscribers) \/ ActorStopping
      [] w = "watchdog" -> stopping /\ "listener" \notin live /\ ~receipt
      [] w = "startup" -> stopping /\ "watchdog" \notin live
      [] w \in {"watcher", "metadata"} -> ActorStopping /\ WakeWatcher /\ wakes = 0
      [] w = "actor" -> ActorStopping /\ live \cap {"watcher", "metadata", "scan"} = {}
      [] w = "scan" -> reaped

Exit ==
    /\ \E w \in live : CanExit(w) /\ live' = live \ {w}
    /\ UNCHANGED <<events, restart, stopping, receipt, released, blocked, reaped>>

Release ==
    /\ stopping /\ ~released
    /\ ~JoinBeforeRelease \/ live \cap Owned = {}
    /\ released' = TRUE
    /\ UNCHANGED <<events, restart, stopping, live, receipt, blocked, reaped>>

Done == released /\ live = {}
Next == Edit \/ Drain \/ AbandonReply \/ Stop \/ Commit \/ Reap \/ Exit \/ Release \/ (Done /\ UNCHANGED vars)
\* After Stop each nonterminal step consumes one action, so weak fairness
\* suffices. A circular wait can stutter forever even with this assumption.
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
NoOrphanedSubscription == "orphan" \notin live
OwnersJoined == released => live \cap Owned = {}
ShutdownCompletes == stopping ~> Done
=========================================================================
