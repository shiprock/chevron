---- MODULE WatchReplacement ----
EXTENDS Integers
CONSTANTS KeepDiscovery, VerifyEpoch, DropSnapshot, MatchEnrollment,
          RequirePriorCoverage, RevokeWait, CheckIgnorePlan, RevokeIgnoreChange
Sides == {"metadata", "worktree"}
VARIABLES rules, planned, epoch, watched, scan, cached, native, grants, during, eligible,
          waiting, safeScan, safeCache, safeWait
proof == <<native, grants, during, eligible, waiting, safeScan, safeCache, safeWait>>
base == <<epoch, watched, scan, cached, proof>>
vars == <<rules, planned, base>>

NoCoverage ==
    /\ native = {} /\ grants = {}
    /\ during = FALSE /\ eligible = FALSE /\ waiting = FALSE
    /\ safeScan = FALSE /\ safeCache = FALSE /\ safeWait = FALSE

Init == rules = 0 /\ planned = -1 /\ epoch = 0 /\ watched = 0 /\ scan = -1 /\ cached = -1 /\ NoCoverage

DiscoverReplacement ==
    /\ epoch < 2
    /\ epoch' = epoch + 1
    \* The second replacement can restore the original directory path.
    /\ watched' = epoch' % 2
    /\ cached' = IF DropSnapshot THEN -1 ELSE cached
    /\ UNCHANGED scan
    /\ native' = {} /\ grants' = {}
    /\ during' = FALSE /\ eligible' = FALSE /\ waiting' = FALSE
    /\ safeScan' = FALSE /\ safeCache' = FALSE /\ safeWait' = FALSE

\* Only full local registrations issue grants. An old response can arrive
\* after eviction, including when the same pathname has been reused.
Grant(side, owner) ==
    /\ owner \in 0..epoch
    /\ LET stable == side = "metadata" \/ planned = rules
       IN /\ stable \/ (~CheckIgnorePlan /\ planned # -1)
          /\ native' = IF owner = epoch /\ stable THEN native \cup {side} ELSE native
    /\ grants' = IF owner = epoch \/ ~MatchEnrollment THEN grants \cup {side} ELSE grants
    /\ UNCHANGED <<epoch, watched, scan, cached, during, eligible, waiting,
                   safeScan, safeCache, safeWait>>

Lose(side) ==
    /\ side \in native
    /\ native' = native \ {side} /\ grants' = grants \ {side}
    /\ during' = FALSE /\ eligible' = FALSE /\ safeScan' = FALSE /\ safeCache' = FALSE /\ safeWait' = FALSE
    /\ waiting' = (waiting /\ ~RevokeWait)
    /\ UNCHANGED <<epoch, watched, scan, cached>>

Start ==
    /\ scan = -1
    /\ scan' = epoch
    /\ during' = (grants = Sides)
    /\ safeScan' = (native = Sides)
    /\ UNCHANGED <<epoch, watched, cached, native, grants, eligible, waiting,
                   safeCache, safeWait>>

Finish ==
    /\ scan # -1
    /\ scan' = -1
    /\ watched' = IF KeepDiscovery THEN watched ELSE scan % 2
    /\ LET install == scan = epoch \/ (~VerifyEpoch /\ scan % 2 = watched)
       IN /\ cached' = IF install THEN scan ELSE cached
          /\ eligible' = IF install THEN during ELSE eligible
          /\ safeCache' = IF install THEN safeScan ELSE safeCache
    /\ UNCHANGED <<epoch, native, grants, during, waiting, safeScan, safeWait>>

\* An expired snapshot can be offered to a listener awaiting a new scan.
\* The listener's original fallback must remain safe even across installs.
Offer ==
    /\ cached # -1 /\ grants = Sides /\ (eligible \/ ~RequirePriorCoverage)
    /\ waiting' = TRUE /\ safeWait' = safeCache
    /\ UNCHANGED <<epoch, watched, scan, cached, native, grants, during,
                   eligible, safeScan, safeCache>>

\* 0 watches an ancestor, 1 the newly created parent, and 2 a
\* replacement directory with the same name but a different identity.
PlanIgnore ==
    /\ "worktree" \notin native
    /\ planned' = rules
    /\ UNCHANGED <<rules, base>>

ChangeIgnore ==
    /\ rules < 2
    /\ rules' = rules + 1 /\ UNCHANGED planned
    /\ IF "worktree" \notin native THEN UNCHANGED base
       ELSE IF RevokeIgnoreChange THEN Lose("worktree")
       ELSE /\ native' = native \ {"worktree"}
            /\ safeScan' = FALSE /\ safeCache' = FALSE /\ safeWait' = FALSE
            /\ UNCHANGED <<epoch, watched, scan, cached, grants, during, eligible, waiting>>

Normal == DiscoverReplacement \/ Start \/ Finish \/ Offer
          \/ \E side \in Sides : Lose(side) \/ (\E owner \in 0..epoch : Grant(side, owner))
Next == PlanIgnore \/ ChangeIgnore \/ (Normal /\ UNCHANGED <<rules, planned>>)
Spec == Init /\ [][Next]_vars
WatchTracksDiscovery == watched = epoch % 2
NoObsoleteSnapshot == cached \in {-1, epoch}
AgedFallbackSafe == waiting => safeWait
====
