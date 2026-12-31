----------------------------- MODULE GitCache -----------------------------
EXTENDS Naturals, FiniteSets, Sequences, TLC

CONSTANTS Worktrees, Clients, TimeLimit, EpochLimit, Workers,
          FreshAge, StaleAge, WaitAge, NoValue, EvictionLimit, RecheckFallback
Heads == {"main", "topic"}

VARIABLES now, head, epoch, cache, newest, queue, workers, standalone,
          waiting, lastReplies, open, workerLimit, eviction

vars == <<now, head, epoch, cache, newest, queue, workers, standalone,
          waiting, lastReplies, open, workerLimit, eviction>>

WorktreeSymmetry == Permutations(Worktrees)
Symmetry == Permutations(Worktrees) \cup Permutations(Clients)

Queued == {queue[i] : i \in 1..Len(queue)}
Running == {w \in Worktrees : workers[w] # NoValue}
Snapshot(w, cutoff) == [worktree |-> w, branch |-> head[w], epoch |-> epoch[w],
               started |-> now, installEpoch |-> NoValue,
               eviction |-> cutoff, installEviction |-> NoValue]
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

\* A waiting prompt remembers when it asked and the snapshot, if any, that it
\* may show if no scan begun after the request finishes by its deadline.
AtRequest(r, b, fallback) ==
    [worktree |-> r, branch |-> b, deadline |-> now + WaitAge,
     requested |-> now, requestEpoch |-> epoch[r], fallback |-> fallback]
Reply(waiter, kind, result) ==
    [worktree |-> waiter.worktree, branch |-> waiter.branch, sent |-> now,
     deadline |-> waiter.deadline, requested |-> waiter.requested,
     requestEpoch |-> waiter.requestEpoch, observed |-> epoch[waiter.worktree],
     kind |-> kind, result |-> result]
Fallback(waiter) ==
    IF waiter.fallback = NoValue
       \/ (RecheckFallback /\ epoch[waiter.worktree] # waiter.requestEpoch)
    THEN Reply(waiter, "branch", NoValue)
    ELSE Reply(waiter, "cached", waiter.fallback)

\* An invalidated snapshot is known to be outdated and is never shown.
Usable(w) ==
    IF cache[w] = NoValue THEN FALSE
    ELSE /\ cache[w].branch = head[w] /\ cache[w].epoch = epoch[w]
         /\ now - cache[w].started < StaleAge

Fresh(w) == Usable(w) /\ now - cache[w].started < FreshAge

Ask(c, w) ==
    /\ open
    /\ waiting[c] = NoValue
    \* A worktree whose scans fit the wait makes an aged snapshot wait for a
    \* new scan. A slower one answers with the snapshot at once.
    /\ \E fastScan \in BOOLEAN:
       LET request == AtRequest(w, head[w], IF Usable(w) THEN cache[w] ELSE NoValue)
           waits == ~Fresh(w) /\ (fastScan \/ ~Usable(w))
       IN
         /\ queue' = IF ~Fresh(w) /\ w \notin (Queued \cup Running)
                     THEN Append(queue, w) ELSE queue
         /\ waiting' = [waiting EXCEPT ![c] = IF waits THEN request ELSE NoValue]
         /\ lastReplies' =
                IF Fresh(w) THEN {Reply(request, "fresh", cache[w])}
                ELSE IF waits THEN {}
                ELSE {Reply(request, "cached", cache[w])}
    /\ UNCHANGED <<now, head, epoch, cache, newest, workers, standalone, open>>

Start ==
    /\ open
    /\ Len(queue) > 0 /\ Cardinality(Running) < workerLimit
    /\ LET w == Head(queue)
       IN workers' = [workers EXCEPT ![w] = Snapshot(w, NoValue)]
    /\ queue' = Tail(queue)
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, standalone, waiting, open>>

\* Startup may discover a previously unseen repository. Model a superset
\* of the finite ranked list. Dispatch only into an idle pool, never ahead
\* of a queued prompt. Completion uses the same invalidation checks.
Prewarm(w) ==
    /\ open /\ queue = <<>> /\ Running = {}
    /\ cache[w] = NoValue
    /\ workers' = [workers EXCEPT ![w] = Snapshot(w, NoValue)]
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, queue, standalone, waiting, open>>

\* An idle edit can start a scan without a prompt. Abstract away the
\* debounce and cooldown to allow all possible early dispatches.
Background(w) ==
    /\ open /\ queue = <<>> /\ w \notin Running
    /\ Cardinality(Running) + 1 < workerLimit
    /\ cache[w] # NoValue /\ cache[w].epoch # epoch[w]
    /\ workers' = [workers EXCEPT ![w] = Snapshot(w, NoValue)]
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, queue, standalone, waiting, open>>

StartStandalone(w) ==
    /\ open /\ standalone = NoValue
    /\ standalone' = Snapshot(w, eviction)
    /\ lastReplies' = {}
    /\ UNCHANGED <<now, head, epoch, cache, newest, queue, workers, waiting, open>>

CanInstall(w, snap) ==
    /\ snap.epoch = epoch[w]
    /\ snap.eviction \in {NoValue, eviction}
    /\ IF cache[w] = NoValue THEN TRUE ELSE snap.started >= cache[w].started

Install(w, snap, accepted) ==
    /\ cache' = IF accepted
                THEN [cache EXCEPT ![w] =
                      [snap EXCEPT !.installEpoch = epoch[w], !.installEviction = eviction]]
                ELSE cache
    /\ newest' = IF accepted /\ snap.started > newest[w]
                 THEN [newest EXCEPT ![w] = snap.started] ELSE newest

\* A completion answers each prompt with the current snapshot if that snapshot
\* began after the prompt's request. A prompt it cannot answer waits for a
\* rescan until its deadline, unless the scan failed.
Finish(w, succeeded) ==
    /\ open /\ workers[w] # NoValue
    /\ LET picture == workers[w]
           accepted == succeeded /\ CanInstall(w, picture)
           current == IF accepted THEN picture ELSE cache[w]
           Waiters == {c \in Clients : IF waiting[c] = NoValue THEN FALSE
                                       ELSE waiting[c].worktree = w}
           Answers(c) == /\ current # NoValue /\ current.epoch = epoch[w]
                         /\ current.started >= waiting[c].requested
           Retries(c) == ~Answers(c) /\ succeeded /\ now < waiting[c].deadline
           Retrying == {c \in Waiters : Retries(c)}
       IN
         /\ Install(w, picture, accepted)
         /\ waiting' = [c \in Clients |->
              IF c \in Waiters /\ c \notin Retrying THEN NoValue ELSE waiting[c]]
         /\ queue' = IF Retrying # {} THEN Append(queue, w) ELSE queue
         /\ lastReplies' =
              {LET waiter == waiting[c] IN
                 IF Answers(c) /\ waiter.branch = current.branch /\ now <= waiter.deadline
                 THEN Reply(waiter, "first", current)
                 ELSE Fallback(waiter)
               : c \in Waiters \ Retrying}
    /\ workers' = [workers EXCEPT ![w] = NoValue]
    /\ UNCHANGED <<now, head, epoch, standalone, open>>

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
        /\ lastReplies' = {Fallback(waiter)}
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
           \/ Prewarm(w)
           \/ Background(w)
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
        ELSE cache[w].eviction \in {NoValue, cache[w].installEviction}

ReplySafety ==
    \A reply \in lastReplies:
           IF reply.result = NoValue THEN reply.kind = "branch"
           ELSE
              /\ reply.result.worktree = reply.worktree
              /\ reply.result.branch = reply.branch
              /\ IF reply.kind = "first" THEN
                     /\ reply.sent <= reply.deadline
                     /\ reply.result.epoch = reply.observed
                     /\ reply.result.started >= reply.requested
                 ELSE IF reply.kind = "fresh" THEN
                     reply.result.epoch = reply.observed
                     /\ reply.sent - reply.result.started < FreshAge
                 ELSE
                     /\ reply.result.epoch = reply.observed
                     /\ reply.requested - reply.result.started < StaleAge

WaitersHaveWork ==
    \A c \in Clients:
        IF waiting[c] = NoValue THEN TRUE
        ELSE open /\ waiting[c].worktree \in (Queued \cup Running)
=============================================================================
