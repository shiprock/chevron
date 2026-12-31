-------------------------- MODULE DaemonOwnership --------------------------
CONSTANTS Daemons, None, Serialized, SocketStop, PinRetry

VARIABLES phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
          lastUnlink, stopStage, target, connected, wrongStop
vars == <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
          lastUnlink, stopStage, target, connected, wrongStop>>

Init ==
    /\ phase = [d \in Daemons |-> "new"]
    /\ guard = None
    /\ lock = None
    /\ socket = None
    /\ pidfile = None
    /\ lockRemoved = FALSE
    /\ socketRemoved = FALSE
    /\ lastUnlink = None
    /\ stopStage = "ready"
    /\ target = None
    /\ connected = None
    /\ wrongStop = FALSE

Enter(d) ==
    /\ ~Serialized \/ guard = None
    /\ guard' = IF Serialized THEN d ELSE guard

Acquire(d) ==
    /\ phase[d] = "new"
    /\ lock = None
    /\ Enter(d)
    /\ phase' = [phase EXCEPT ![d] = "starting"]
    /\ lock' = d
    /\ UNCHANGED <<socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

PublishSocket(d) ==
    /\ phase[d] = "starting"
    /\ phase' = [phase EXCEPT ![d] = "bound"]
    /\ socket' = d
    /\ UNCHANGED <<guard, lock, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

PublishPid(d) ==
    /\ phase[d] = "bound"
    /\ phase' = [phase EXCEPT ![d] = "serving"]
    /\ pidfile' = d
    /\ guard' = None
    /\ UNCHANGED <<lock, socket, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

CheckRenew(d) ==
    /\ phase[d] = "serving"
    /\ Enter(d)
    /\ phase' = [phase EXCEPT ![d] = IF socket = d THEN "renew" ELSE "exit"]
    /\ UNCHANGED <<lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

Renew(d) ==
    /\ phase[d] = "renew"
    /\ phase' = [phase EXCEPT ![d] = IF lock \in {None, d} THEN "serving" ELSE "exit"]
    /\ lock' = IF lock \in {None, d} THEN d ELSE lock
    /\ pidfile' = IF lock \in {None, d} THEN d ELSE pidfile
    /\ guard' = None
    /\ UNCHANGED <<socket, lockRemoved, socketRemoved, lastUnlink,
                   stopStage, target, connected, wrongStop>>

RemoveLock ==
    /\ lock # None
    /\ ~lockRemoved
    /\ lock' = None
    /\ lockRemoved' = TRUE
    /\ UNCHANGED <<phase, guard, socket, pidfile, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

RemoveSocket ==
    /\ socket # None
    /\ ~socketRemoved
    /\ socket' = None
    /\ socketRemoved' = TRUE
    /\ UNCHANGED <<phase, guard, lock, pidfile, lockRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

CheckRelease(d) ==
    \* A failed pidfile write still holds the startup guard. Later
    \* failures use the same path as an orderly shutdown.
    /\ \/ /\ phase[d] = "bound"
          /\ UNCHANGED guard
       \/ /\ phase[d] = "serving"
          /\ Enter(d)
    /\ phase' = [phase EXCEPT ![d] = IF socket = d THEN "unlink" ELSE "exit"]
    /\ UNCHANGED <<lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

UnlinkSocket(d) ==
    /\ phase[d] = "unlink"
    /\ phase' = [phase EXCEPT ![d] = "cleanPid"]
    /\ lastUnlink' = [daemon |-> d, owner |-> socket]
    /\ socket' = None
    /\ UNCHANGED <<guard, lock, pidfile, lockRemoved, socketRemoved,
                   stopStage, target, connected, wrongStop>>

Exit(d) ==
    /\ phase[d] \in {"exit", "cleanPid"}
    /\ phase' = [phase EXCEPT ![d] = "dead"]
    /\ guard' = IF guard = d THEN None ELSE guard
    /\ lock' = IF lock = d THEN None ELSE lock
    /\ pidfile' = IF phase[d] = "cleanPid" /\ pidfile = d THEN None ELSE pidfile
    /\ UNCHANGED <<socket, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

Crash(d) ==
    /\ phase[d] \notin {"new", "dead"}
    /\ phase' = [phase EXCEPT ![d] = "dead"]
    /\ guard' = IF guard = d THEN None ELSE guard
    /\ lock' = IF lock = d THEN None ELSE lock
    /\ UNCHANGED <<socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, target, connected, wrongStop>>

ConnectStop ==
    /\ SocketStop
    /\ stopStage = "ready"
    /\ guard = None
    /\ socket # None
    /\ phase[socket] = "serving"
    /\ connected' = socket
    /\ target' = socket
    /\ stopStage' = "connected"
    /\ UNCHANGED <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, wrongStop>>

ReadStopPid ==
    /\ ~SocketStop
    /\ stopStage = "ready"
    /\ pidfile # None
    /\ target' = pidfile
    /\ stopStage' = "read"
    /\ UNCHANGED <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, connected, wrongStop>>

ProbeLock ==
    /\ stopStage = "read"
    /\ lock # None
    /\ stopStage' = "connected"
    /\ UNCHANGED <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, target, connected, wrongStop>>

\* Only a legacy version rejection permits a second connection. The
\* original socket identity must still be current under the ownership lock.
LegacyReconnect ==
    /\ SocketStop
    /\ stopStage = "connected"
    /\ guard = None
    /\ socket # None
    /\ phase[socket] = "serving"
    /\ ~PinRetry \/ socket = target
    /\ connected' = socket
    /\ stopStage' = "legacy"
    /\ UNCHANGED <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, target, wrongStop>>

DeliverStop ==
    /\ stopStage \in {"connected", "legacy"}
    /\ phase[IF SocketStop THEN connected ELSE target] = "serving"
    /\ stopStage' = "done"
    /\ wrongStop' = IF SocketStop THEN target # connected
                    ELSE lock \in Daemons \ {target}
    /\ UNCHANGED <<phase, guard, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, target, connected>>

Next ==
    \/ \E d \in Daemons :
          Acquire(d) \/ PublishSocket(d) \/ PublishPid(d) \/ CheckRenew(d) \/ Renew(d)
          \/ CheckRelease(d) \/ UnlinkSocket(d) \/ Exit(d) \/ Crash(d)
    \/ RemoveLock \/ RemoveSocket \/ ConnectStop \/ ReadStopPid \/ ProbeLock \/ LegacyReconnect \/ DeliverStop

Spec == Init /\ [][Next]_vars

GuardSerializesPathChanges ==
    Serialized => \A d \in Daemons :
        phase[d] \in {"starting", "bound", "renew", "unlink", "cleanPid"} => guard = d

ReleasePreservesSuccessor ==
    lastUnlink = None \/ lastUnlink.owner \in {None, lastUnlink.daemon}

StopTargetsIntendedDaemon == ~wrongStop
=============================================================================
