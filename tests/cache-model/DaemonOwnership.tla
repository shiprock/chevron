-------------------------- MODULE DaemonOwnership --------------------------
CONSTANTS Daemons, None

VARIABLES phase, lock, socket, pidfile, lockRemoved, socketRemoved,
          lastUnlink, stopRead, stopStage, wrongSignal
vars == <<phase, lock, socket, pidfile, lockRemoved, socketRemoved,
          lastUnlink, stopRead, stopStage, wrongSignal>>

Init ==
    /\ phase = [d \in Daemons |-> "new"]
    /\ lock = None
    /\ socket = None
    /\ pidfile = None
    /\ lockRemoved = FALSE
    /\ socketRemoved = FALSE
    /\ lastUnlink = None
    /\ stopRead = None
    /\ stopStage = "ready"
    /\ wrongSignal = FALSE

Acquire(d) ==
    /\ phase[d] = "new"
    /\ lock = None
    /\ phase' = [phase EXCEPT ![d] = "starting"]
    /\ lock' = d
    /\ UNCHANGED <<socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

PublishSocket(d) ==
    /\ phase[d] = "starting"
    /\ phase' = [phase EXCEPT ![d] = "bound"]
    /\ socket' = d
    /\ UNCHANGED <<lock, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

PublishPid(d) ==
    /\ phase[d] = "bound"
    /\ phase' = [phase EXCEPT ![d] = "serving"]
    /\ pidfile' = d
    /\ UNCHANGED <<lock, socket, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

Renew(d) ==
    /\ phase[d] = "serving"
    /\ socket = d
    /\ lock \in {None, d}
    /\ lock' = d
    /\ pidfile' = d
    /\ UNCHANGED <<phase, socket, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

RemoveLock ==
    /\ lock # None
    /\ ~lockRemoved
    /\ lock' = None
    /\ lockRemoved' = TRUE
    /\ UNCHANGED <<phase, socket, pidfile, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

RemoveSocket ==
    /\ socket # None
    /\ ~socketRemoved
    /\ socket' = None
    /\ socketRemoved' = TRUE
    /\ UNCHANGED <<phase, lock, pidfile, lockRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

CheckRelease(d) ==
    /\ phase[d] = "serving"
    /\ phase' = [phase EXCEPT ![d] = IF socket = d THEN "unlink" ELSE "exit"]
    /\ UNCHANGED <<lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

UnlinkSocket(d) ==
    /\ phase[d] = "unlink"
    /\ phase' = [phase EXCEPT ![d] = "cleanPid"]
    /\ lastUnlink' = [daemon |-> d, owner |-> socket]
    /\ socket' = None
    /\ UNCHANGED <<lock, pidfile, lockRemoved, socketRemoved,
                   stopRead, stopStage, wrongSignal>>

Exit(d) ==
    /\ phase[d] \in {"exit", "cleanPid"}
    /\ phase' = [phase EXCEPT ![d] = "dead"]
    /\ lock' = IF lock = d THEN None ELSE lock
    /\ pidfile' = IF phase[d] = "cleanPid" /\ pidfile = d THEN None ELSE pidfile
    /\ UNCHANGED <<socket, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

Crash(d) ==
    /\ phase[d] \notin {"new", "dead"}
    /\ phase' = [phase EXCEPT ![d] = "dead"]
    /\ lock' = IF lock = d THEN None ELSE lock
    /\ UNCHANGED <<socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopRead, stopStage, wrongSignal>>

ReadStopPid ==
    /\ stopStage = "ready"
    /\ stopRead = None
    /\ pidfile # None
    /\ stopRead' = pidfile
    /\ UNCHANGED <<phase, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopStage, wrongSignal>>

CheckStopLock ==
    /\ stopRead # None
    /\ stopStage = "ready"
    /\ stopStage' = IF lock = None THEN "done" ELSE "checked"
    /\ pidfile' = IF lock = None THEN None ELSE pidfile
    /\ socket' = IF lock = None THEN None ELSE socket
    /\ stopRead' = IF lock = None THEN None ELSE stopRead
    /\ UNCHANGED <<phase, lock, lockRemoved, socketRemoved, lastUnlink, wrongSignal>>

SignalStop ==
    /\ stopRead # None
    /\ stopStage = "checked"
    /\ phase[stopRead] # "dead"
    /\ wrongSignal' = (lock \in Daemons \ {stopRead})
    /\ stopStage' = "done"
    /\ UNCHANGED <<phase, lock, socket, pidfile, lockRemoved, socketRemoved,
                   lastUnlink, stopRead>>

Next ==
    \/ \E d \in Daemons :
          Acquire(d) \/ PublishSocket(d) \/ PublishPid(d) \/ Renew(d)
          \/ CheckRelease(d) \/ UnlinkSocket(d) \/ Exit(d) \/ Crash(d)
    \/ RemoveLock \/ RemoveSocket \/ ReadStopPid \/ CheckStopLock \/ SignalStop

Spec == Init /\ [][Next]_vars

FileReferences ==
    /\ lock \in Daemons \cup {None}
    /\ socket \in Daemons \cup {None}
    /\ pidfile \in Daemons \cup {None}
    /\ \A d \in Daemons :
        /\ lock = d => phase[d] \notin {"new", "dead"}
        /\ socket = d => phase[d] \notin {"new", "starting"}
        /\ pidfile = d => phase[d] \notin {"new", "starting", "bound"}

StableLockOwnership ==
    ~lockRemoved => \A d \in Daemons :
        phase[d] \in {"starting", "bound", "serving", "unlink", "cleanPid", "exit"} => lock = d

ReleasePreservesSuccessor ==
    lastUnlink = None \/ lastUnlink.owner \in {None, lastUnlink.daemon}

StopTargetsLockOwner == ~wrongSignal
=============================================================================
