---- MODULE CaptureShutdown ----
EXTENDS Naturals, Sequences

CONSTANTS Cap, DrainAfterExit, ReadHup, StopWithoutHangup, PreserveWriteOrder,
          KeepBlockedInput, RespectCap

Input == <<"a", "b", "c">>
Output == <<"one", "two", "three", "four", "five">>
ReadSize == 2

Min(a, b) == IF a < b THEN a ELSE b

VARIABLES phase, hangup, inputQueued, pending, sent, emitted, displayed,
          captured, truncated
vars == <<phase, hangup, inputQueued, pending, sent, emitted, displayed,
          captured, truncated>>

Init ==
    /\ phase = "running" /\ hangup = "none"
    /\ inputQueued = FALSE /\ pending = <<>> /\ sent = <<>>
    /\ emitted = 0 /\ displayed = <<>> /\ captured = <<>> /\ truncated = FALSE

QueueInput ==
    /\ phase \in {"running", "exited"} /\ ~inputQueued
    /\ inputQueued' = TRUE /\ pending' = Input
    /\ UNCHANGED <<phase, hangup, sent, emitted, displayed, captured, truncated>>

\* A short write accepts a prefix. Zero progress leaves the queue intact.
WriteInput ==
    /\ phase \in {"running", "exited"} /\ Len(pending) > 0
    /\ \E n \in 0..Len(pending):
          /\ sent' = sent \o (IF PreserveWriteOrder THEN SubSeq(pending, 1, n)
                              ELSE SubSeq(pending, Len(pending) - n + 1, Len(pending)))
          /\ pending' = IF n = 0 /\ ~KeepBlockedInput THEN <<>>
                        ELSE SubSeq(pending, n + 1, Len(pending))
    /\ UNCHANGED <<phase, hangup, inputQueued, emitted, displayed, captured, truncated>>

EmitOutput ==
    /\ phase = "running" /\ emitted < Len(Output)
    /\ emitted' = emitted + 1
    /\ UNCHANGED <<phase, hangup, inputQueued, pending, sent, displayed, captured, truncated>>

ChildExits ==
    /\ phase = "running" /\ phase' = "exited"
    /\ UNCHANGED <<hangup, inputQueued, pending, sent, emitted, displayed, captured, truncated>>

ObserveExit ==
    /\ phase = "exited" /\ phase' = "observed"
    /\ UNCHANGED <<hangup, inputQueued, pending, sent, emitted, displayed, captured, truncated>>

\* The peer can stay open, or signal HUP with or without POLLIN.
PeerHangsUp ==
    /\ phase \in {"exited", "observed"} /\ hangup = "none"
    /\ hangup' \in {"hup-only", "readable-and-hup"}
    /\ UNCHANGED <<phase, inputQueued, pending, sent, emitted, displayed, captured, truncated>>

ReadOutput ==
    /\ phase # "done" /\ Len(displayed) < emitted
    /\ (hangup # "hup-only" \/ ReadHup)
    /\ LET last == Min(Len(displayed) + ReadSize, emitted)
           chunk == SubSeq(Output, Len(displayed) + 1, last)
           keep == IF RespectCap THEN Min(Len(chunk), Cap - Len(captured)) ELSE Len(chunk)
       IN /\ displayed' = displayed \o chunk
          /\ captured' = captured \o SubSeq(chunk, 1, keep)
          /\ truncated' = (truncated \/ keep < Len(chunk))
    /\ UNCHANGED <<phase, hangup, inputQueued, pending, sent, emitted>>

Finish ==
    /\ phase \in {"exited", "observed"}
    /\ (hangup # "none" \/ (phase = "observed" /\ StopWithoutHangup))
    /\ (Len(displayed) = emitted \/ ~DrainAfterExit \/ (hangup = "hup-only" /\ ~ReadHup))
    /\ phase' = "done"
    /\ UNCHANGED <<hangup, inputQueued, pending, sent, emitted, displayed, captured, truncated>>

Next ==
    \/ QueueInput \/ WriteInput \/ EmitOutput \/ ChildExits \/ ObserveExit
    \/ PeerHangsUp \/ ReadOutput \/ Finish

Spec == Init /\ [][Next]_vars /\ WF_vars(ObserveExit) /\ WF_vars(ReadOutput) /\ WF_vars(Finish)

InputInOrder == sent \o pending = (IF inputQueued THEN Input ELSE <<>>)
CaptureKeepsPrefix ==
    /\ captured = SubSeq(displayed, 1, Min(Len(displayed), Cap))
    /\ truncated = (Len(displayed) > Cap)
DrainsBeforeExit == phase = "done" => displayed = SubSeq(Output, 1, emitted)
ReturnsAfterChildExit == (phase \in {"exited", "observed"}) ~> (phase = "done")
====
