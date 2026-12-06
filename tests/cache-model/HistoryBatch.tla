---- MODULE HistoryBatch ----
EXTENDS Naturals, FiniteSets

CONSTANTS WaitForSync, FixedDeadline
Events == {"liveEvent", "offlineEvent"}
Sources == {"live", "replay"}
Item(e, s) == [event |-> e, source |-> s]
Offline == {"offlineEvent"}
MaxBatch == 2
MaxWait == 2

VARIABLES batch, phase, age, noise, stable, spool, receipts, acked,
          unlinked, powerInterrupted
vars == <<batch, phase, age, noise, stable, spool, receipts, acked,
          unlinked, powerInterrupted>>

Init ==
    /\ batch = {} /\ phase = "collecting" /\ age = 0 /\ noise = FALSE
    /\ stable = {} /\ spool = Offline /\ receipts = {}
    /\ acked = {} /\ unlinked = {} /\ powerInterrupted = FALSE

Admit(e, s) ==
    /\ phase = "collecting" /\ age < MaxWait /\ Cardinality(batch) < MaxBatch
    /\ s = "replay" => e \in spool
    /\ LET item == Item(e, s) IN
          /\ item \notin batch \cup receipts
          /\ batch' = batch \cup {item}
    /\ UNCHANGED <<phase, age, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted>>

Tick ==
    /\ phase = "collecting" /\ batch # {} /\ age < MaxWait
    /\ age' = age + 1
    /\ UNCHANGED <<batch, phase, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted>>

OtherTraffic ==
    /\ phase # "off"
    /\ noise' = ~noise
    /\ age' = IF FixedDeadline THEN age ELSE 0
    /\ UNCHANGED <<batch, phase, stable, spool, receipts, acked,
                   unlinked, powerInterrupted>>

Begin ==
    /\ phase = "collecting" /\ batch # {}
    /\ age = MaxWait \/ Cardinality(batch) = MaxBatch
    /\ phase' = "writing"
    \* An erroneous implementation reports success before the storage flush.
    /\ receipts' = IF WaitForSync THEN receipts ELSE receipts \cup batch
    /\ UNCHANGED <<batch, age, noise, stable, spool, acked, unlinked,
                   powerInterrupted>>

Commit ==
    /\ phase = "writing"
    /\ stable' = stable \cup {item.event : item \in batch}
    /\ receipts' = receipts \cup batch
    /\ phase' = "collecting" /\ batch' = {} /\ age' = 0
    /\ UNCHANGED <<noise, spool, acked, unlinked, powerInterrupted>>

Abort ==
    /\ phase = "writing"
    /\ phase' = "collecting" /\ batch' = {} /\ age' = 0
    /\ UNCHANGED <<noise, stable, spool, receipts, acked, unlinked, powerInterrupted>>

Ack(e) ==
    /\ Item(e, "live") \in receipts
    /\ receipts' = receipts \ {Item(e, "live")}
    /\ acked' = acked \cup {e}
    /\ UNCHANGED <<batch, phase, age, noise, stable, spool, unlinked,
                   powerInterrupted>>

Unlink(e) ==
    /\ e \in spool /\ Item(e, "replay") \in receipts
    /\ receipts' = receipts \ {Item(e, "replay")}
    /\ spool' = spool \ {e} /\ unlinked' = unlinked \cup {e}
    /\ UNCHANGED <<batch, phase, age, noise, stable, acked, powerInterrupted>>

PowerCut ==
    /\ ~powerInterrupted
    /\ phase' = "off" /\ powerInterrupted' = TRUE
    /\ batch' = {} /\ receipts' = {} /\ age' = 0
    /\ UNCHANGED <<noise, stable, spool, acked, unlinked>>

Restart ==
    /\ phase = "off"
    /\ phase' = "collecting"
    /\ UNCHANGED <<batch, age, noise, stable, spool, receipts, acked,
                   unlinked, powerInterrupted>>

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
CollectionEnds == (phase = "collecting" /\ batch # {}) ~> (phase \in {"writing", "off"})
WriteResolves == (phase = "writing") ~> (phase # "writing")
====
