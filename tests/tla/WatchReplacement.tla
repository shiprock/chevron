---- MODULE WatchReplacement ----
EXTENDS Integers
CONSTANTS KeepDiscovery, VerifyEpoch, DropSnapshot
VARIABLES epoch, watched, scan, cached
vars == <<epoch, watched, scan, cached>>

Init == epoch = 0 /\ watched = 0 /\ scan = -1 /\ cached = -1

DiscoverReplacement ==
    /\ epoch < 2
    /\ epoch' = epoch + 1
    \* The second replacement can restore the original directory path.
    /\ watched' = epoch' % 2
    /\ cached' = IF DropSnapshot THEN -1 ELSE cached
    /\ UNCHANGED scan

Start ==
    /\ scan = -1
    /\ scan' = epoch
    /\ UNCHANGED <<epoch, watched, cached>>

Finish ==
    /\ scan # -1
    /\ scan' = -1
    /\ watched' = IF KeepDiscovery THEN watched ELSE scan % 2
    /\ cached' = IF scan = epoch \/ (~VerifyEpoch /\ scan % 2 = watched)
                  THEN scan ELSE cached
    /\ UNCHANGED epoch

Next == DiscoverReplacement \/ Start \/ Finish
Spec == Init /\ [][Next]_vars
WatchTracksDiscovery == watched = epoch % 2
NoObsoleteSnapshot == cached \in {-1, epoch}
====
