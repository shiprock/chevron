----------------------------- MODULE GitCache -----------------------------
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS Worktrees, Clients, TimeLimit, EpochLimit, Workers, QueueLimit,
          FreshAge, StaleAge, WaitAge, NoValue, EvictionLimit
Heads == {"main", "topic"}

VARIABLES now, head, epoch, cache, newest, queue, workers, standalone,
          waiting, lastReplies, open, workerLimit, eviction

vars == <<now, head, epoch, cache, newest, queue, workers, standalone,
          waiting, lastReplies, open, workerLimit, eviction>>

WorktreeSymmetry == Permutations(Worktrees)
Symmetry == Permutations(Worktrees) \cup Permutations(Clients)

Queued == {queue[i] : i \in 1..Len(queue)}
Running == {w \in Worktrees : workers[w] # NoValue}
Snapshot(w) == [worktree |-> w, branch |-> head[w], epoch |-> epoch[w],
               started |-> now, installEpoch |-> NoValue,
               eviction |-> eviction, installEviction |-> NoValue]
EmptyMap(domain) == [x \in domain |-> NoValue]

Init ==
    /\ now = 0
    /\ head = [w \in Worktrees |-> "main"]
    /\ epoch = [w \in Worktrees |-> 0]
    /\ cache = EmptyMap(Worktrees)
    /\ newest = [w \in Worktrees |-> 0]
    /\ queue = <<>>
    /\ workers = EmptyMap(Worktrees)
    /\ standalone = NoValue
    /\ waiting = EmptyMap(Clients)
    /\ lastReplies = {}
    /\ open = TRUE
    /\ workerLimit \in 1..Workers
    /\ eviction = 0

AtRequest(r, b) == [worktree |-> r, branch |-> b, deadline |-> now + WaitAge]
Reply(r, b, d, kind, result) ==
    [worktree |-> r, branch |-> b, sent |-> now, deadline |-> d,
     observed |-> epoch[r], kind |-> kind, result |-> result]

Usable(w) ==
    IF cache[w] = NoValue THEN FALSE
    ELSE cache[w].branch = head[w] /\ now - cache[w].started < StaleAge

Fresh(w) ==
    IF Usable(w) THEN cache[w].epoch = epoch[w] /\ now - cache[w].started < FreshAge
    ELSE FALSE

Ask(c, w) ==
    /\ open
    /\ waiting[c] = NoValue
    /\ LET accepted == w \in (Queued \cup Running) \/ Len(queue) < QueueLimit
           deadline == now + WaitAge
       IN
         /\ queue' = IF ~Fresh(w) /\ accepted /\ w \notin (Queued \cup Running)
                     THEN Append(queue, w) ELSE queue
         /\ waiting' = [waiting EXCEPT ![c] =
                IF ~Usable(w) /\ accepted THEN AtRequest(w, head[w]) ELSE NoValue]
         /\ lastReplies' =
                IF Usable(w) THEN {Reply(w, head[w], deadline,
                                        IF Fresh(w) THEN "fresh" ELSE "cached", cache[w])}
                ELSE IF accepted THEN {}
                ELSE {Reply(w, head[w], deadline, "branch", NoValue)}
    /\ UNCHANGED <<now, head, epoch, cache, newest, workers, standalone, open>>

Start ==
    /\ open
    /\ Len(queue) > 0 /\ Cardinality(Running) < workerLimit
    /\ LET w == Head(queue)
       IN workers' = [workers EXCEPT ![w] = Snapshot(w)]
    /\ queue' = Tail(queue)
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, standalone, waiting, open>>

StartStandalone(w) ==
    /\ open /\ standalone = NoValue
    /\ standalone' = Snapshot(w)
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, queue, workers, waiting, open>>

CanInstall(w, snap) ==
    /\ snap.epoch = epoch[w]
    /\ snap.eviction = eviction
    /\ IF cache[w] = NoValue THEN TRUE ELSE snap.started >= cache[w].started

Install(w, snap, accepted) ==
    /\ cache' = IF accepted
                THEN [cache EXCEPT ![w] =
                      [snap EXCEPT !.installEpoch = epoch[w], !.installEviction = eviction]]
                ELSE cache
    /\ newest' = IF accepted /\ snap.started > newest[w]
                 THEN [newest EXCEPT ![w] = snap.started] ELSE newest

Finish(w, succeeded) ==
    /\ open /\ workers[w] # NoValue
    /\ LET picture == workers[w]
           accepted == succeeded /\ CanInstall(w, picture)
       IN
         /\ Install(w, picture, accepted)
         /\ waiting' = [c \in Clients |->
              IF waiting[c] = NoValue THEN NoValue
              ELSE IF waiting[c].worktree = w THEN NoValue ELSE waiting[c]]
         /\ lastReplies' =
              {LET waiter == waiting[c] IN
                 IF accepted /\ waiter.branch = picture.branch /\ now <= waiter.deadline
                 THEN Reply(w, waiter.branch, waiter.deadline, "first", picture)
                 ELSE Reply(w, waiter.branch, waiter.deadline, "branch", NoValue)
               : c \in {a \in Clients : IF waiting[a] = NoValue THEN FALSE
                                       ELSE waiting[a].worktree = w}}
    /\ workers' = [workers EXCEPT ![w] = NoValue]
    /\ UNCHANGED <<now, head, epoch, queue, standalone, open>>

FinishStandalone ==
    /\ open /\ standalone # NoValue
    /\ LET w == standalone.worktree IN Install(w, standalone, CanInstall(w, standalone))
    /\ standalone' = NoValue
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, queue, workers, waiting, open>>

Invalidate(w, branch) ==
    /\ open /\ epoch[w] < EpochLimit
    /\ head' = [head EXCEPT ![w] = branch]
    /\ epoch' = [epoch EXCEPT ![w] = @ + 1]
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, cache, newest, queue, workers, standalone, waiting, open>>

Expire(c) ==
    /\ waiting[c] # NoValue
    /\ LET waiter == waiting[c] IN
        /\ now >= waiter.deadline
        /\ lastReplies' = {Reply(waiter.worktree, waiter.branch, waiter.deadline, "branch", NoValue)}
    /\ waiting' = [waiting EXCEPT ![c] = NoValue]
    /\ UNCHANGED <<now, head, epoch, cache, newest, queue, workers, standalone, open>>

Tick ==
    /\ now < TimeLimit
    /\ now' = now + 1
    /\ lastReplies' = {}
    /\ UNCHANGED <<head, epoch, cache, newest, queue, workers, standalone, waiting, open>>

Shutdown ==
    /\ open /\ open' = FALSE
    /\ queue' = <<>>
    /\ workers' = EmptyMap(Worktrees)
    /\ standalone' = NoValue
    /\ waiting' = EmptyMap(Clients)
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest>>

Action ==
    \/ Tick
    \/ Start
    \/ Shutdown
    \/ FinishStandalone
    \/ \E w \in Worktrees:
           \/ StartStandalone(w)
           \/ \E succeeded \in BOOLEAN: Finish(w, succeeded)
           \/ \E branch \in Heads: Invalidate(w, branch)
    \/ \E c \in Clients:
           \/ Expire(c)
           \/ \E w \in Worktrees: Ask(c, w)

Evict(w) ==
    /\ open /\ eviction < EvictionLimit
    /\ cache[w] # NoValue /\ w \notin Running
    /\ cache' = [cache EXCEPT ![w] = NoValue]
    /\ eviction' = eviction + 1
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, newest, queue, workers, standalone, waiting, open>>

Next ==
    /\ UNCHANGED workerLimit
    /\ \/ Action /\ UNCHANGED eviction
       \/ \E w \in Worktrees: Evict(w)

Spec == Init /\ [][Next]_vars

RefreshBounds ==
    /\ Cardinality(Running) <= workerLimit
    /\ Len(queue) <= QueueLimit
    /\ Len(queue) = Cardinality(Queued)
    /\ Running \cap Queued = {}

NoRegression ==
    \A w \in Worktrees:
        IF cache[w] = NoValue THEN TRUE
        ELSE cache[w].started = newest[w]

NoInvalidatedInstall ==
    \A w \in Worktrees:
        IF cache[w] = NoValue THEN TRUE
        ELSE cache[w].epoch = cache[w].installEpoch

NoObsoleteInstall ==
    \A w \in Worktrees:
        IF cache[w] = NoValue THEN TRUE
        ELSE cache[w].eviction = cache[w].installEviction

ReplySafety ==
    \A reply \in lastReplies:
           IF reply.result = NoValue THEN reply.kind = "branch"
           ELSE
              /\ reply.result.worktree = reply.worktree
              /\ reply.result.branch = reply.branch
              /\ IF reply.kind = "first" THEN
                     reply.sent <= reply.deadline /\ reply.result.epoch = reply.observed
                 ELSE IF reply.kind = "fresh" THEN
                     reply.result.epoch = reply.observed
                     /\ reply.sent - reply.result.started < FreshAge
                 ELSE reply.sent - reply.result.started < StaleAge

WaitersHaveWork ==
    \A c \in Clients:
        IF waiting[c] = NoValue THEN TRUE
        ELSE open /\ waiting[c].worktree \in (Queued \cup Running)
=============================================================================
