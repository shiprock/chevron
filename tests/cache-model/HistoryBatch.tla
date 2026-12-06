---- MODULE HistoryBatch ----
EXTENDS Naturals, FiniteSets

CONSTANTS WaitForSync, FixedDeadline, KeepValidOnReject, ExcludeRejectedReceipts, AbortReportsFailure
Rejected == "rejectedEvent"
Events == {"liveEvent", "offlineEvent", Rejected}
Sources == {"live", "replay"}
Item(e, s) == [event |-> e, source |-> s]
Offline == {"offlineEvent", Rejected}
MaxBatch == 2
MaxWait == 2

VARIABLES batch, phase, age, noise, stable, spool, receipts, acked,
          unlinked, powerInterrupted, mixedExpected
vars == <<batch, phase, age, noise, stable, spool, receipts, acked,
          unlinked, powerInterrupted, mixedExpected>>

ValidItems == {item \in batch : item.event # Rejected}
HasRejection == batch # ValidItems

Init ==
    /\ batch = {} /\ phase = "collecting" /\ age = 0 /\ noise = FALSE
    /\ stable = {} /\ spool = Offline /\ receipts = {}
    /\ acked = {} /\ unlinked = {} /\ powerInterrupted = FALSE /\ mixedExpected = {}

Admit(e, s) ==
    /\ phase = "collecting" /\ age < MaxWait /\ Cardinality(batch) < MaxBatch
    /\ s = "replay" => e \in spool
    /\ e = Rejected => s = "replay"
    /\ LET item == Item(e, s) IN
          /\ item \notin batch \cup receipts
          /\ batch' = batch \cup {item}
    /\ UNCHANGED <<phase, age, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted, mixedExpected>>

Tick ==
    /\ phase = "collecting" /\ batch # {} /\ age < MaxWait
    /\ age' = age + 1
    /\ UNCHANGED <<batch, phase, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted, mixedExpected>>

OtherTraffic ==
    /\ phase # "off"
    /\ noise' = ~noise
    /\ age' = IF FixedDeadline THEN age ELSE 0
    /\ UNCHANGED <<batch, phase, stable, spool, receipts, acked,
                   unlinked, powerInterrupted, mixedExpected>>

Begin ==
    /\ phase = "collecting" /\ batch # {}
    /\ age = MaxWait \/ Cardinality(batch) = MaxBatch
    /\ phase' = "writing"
    \* An erroneous implementation reports success before the storage flush.
    /\ receipts' = IF WaitForSync THEN receipts ELSE receipts \cup ValidItems
    /\ UNCHANGED <<batch, age, noise, stable, spool, acked, unlinked,
                   powerInterrupted, mixedExpected>>

Commit ==
    /\ phase = "writing"
    \* A rejected savepoint rolls back only its own event.
    /\ LET committed == IF KeepValidOnReject \/ ~HasRejection THEN ValidItems ELSE {}
           reported == IF ExcludeRejectedReceipts THEN committed
                       ELSE committed \cup (batch \ ValidItems)
       IN /\ stable' = stable \cup {item.event : item \in committed}
          /\ receipts' = receipts \cup reported
    /\ mixedExpected' = IF HasRejection THEN mixedExpected \cup ValidItems ELSE mixedExpected
    /\ phase' = "collecting" /\ batch' = {} /\ age' = 0
    /\ UNCHANGED <<noise, spool, acked, unlinked, powerInterrupted>>

Abort ==
    /\ phase = "writing"
    /\ phase' = "collecting" /\ batch' = {} /\ age' = 0
    /\ receipts' = IF AbortReportsFailure THEN receipts ELSE receipts \cup ValidItems
    /\ UNCHANGED <<noise, stable, spool, acked, unlinked, powerInterrupted, mixedExpected>>

Ack(e) ==
    /\ Item(e, "live") \in receipts
    /\ receipts' = receipts \ {Item(e, "live")}
    /\ acked' = acked \cup {e}
    /\ UNCHANGED <<batch, phase, age, noise, stable, spool, unlinked,
                   powerInterrupted, mixedExpected>>

Unlink(e) ==
    /\ e \in spool /\ Item(e, "replay") \in receipts
    /\ receipts' = receipts \ {Item(e, "replay")}
    /\ spool' = spool \ {e} /\ unlinked' = unlinked \cup {e}
    /\ UNCHANGED <<batch, phase, age, noise, stable, acked, powerInterrupted, mixedExpected>>

PowerCut ==
    /\ ~powerInterrupted
    /\ phase' = "off" /\ powerInterrupted' = TRUE
    /\ batch' = {} /\ receipts' = {} /\ age' = 0
    /\ mixedExpected' = {}
    /\ UNCHANGED <<noise, stable, spool, acked, unlinked>>

Restart ==
    /\ phase = "off"
    /\ phase' = "collecting"
    /\ UNCHANGED <<batch, age, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted, mixedExpected>>

Finish == Commit \/ Abort

Next ==
    \/ Tick \/ OtherTraffic \/ Begin \/ Finish \/ PowerCut \/ Restart
    \/ \E e \in Events : Ack(e) \/ Unlink(e) \/ \E s \in Sources : Admit(e, s)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Tick) /\ WF_vars(Begin) /\ WF_vars(Finish)

AckAfterSync == acked \subseteq stable
UnlinkAfterSync == unlinked \subseteq stable
ReplayRemainsAvailable == Offline \subseteq (spool \cup stable)
BoundedBatch == Cardinality(batch) <= MaxBatch
MixedCommitReportsValid ==
    \A item \in mixedExpected :
        /\ item.event \in stable
        /\ item \in receipts \/
           IF item.source = "live" THEN item.event \in acked ELSE item.event \in unlinked
RejectedReplayRetained == Rejected \in spool /\ Item(Rejected, "replay") \notin receipts
SuccessReceiptsFollowCommit == \A item \in receipts : item.event \in stable
CollectionEnds == (phase = "collecting" /\ batch # {}) ~> (phase \in {"writing", "off"})
WriteResolves == (phase = "writing") ~> (phase # "writing")
====
