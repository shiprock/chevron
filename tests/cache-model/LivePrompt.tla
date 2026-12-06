---------------------------- MODULE LivePrompt -----------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS MaxCycle, MaxConnection, MaxRender, GuardRender
Directories == {"first", "second"}
Ticket(dir, cycle, connection, serial) ==
    [dir |-> dir, cycle |-> cycle, connection |-> connection, serial |-> serial]

VARIABLES dir, cycle, connection, serial, mailbox, timer, inFlight, stalePaint
vars == <<dir, cycle, connection, serial, mailbox, timer, inFlight, stalePaint>>

Init ==
    /\ dir = "first"
    /\ cycle = 0
    /\ connection = 0
    /\ serial = 0
    /\ mailbox = {}
    /\ timer = FALSE
    /\ inFlight = {}
    /\ stalePaint = FALSE

\* Mail is an invalidation hint. It never contains rendered prompt text.
Publish(eventDir) ==
    /\ Cardinality(mailbox) < 1
    /\ mailbox' = mailbox \cup {eventDir}
    /\ UNCHANGED <<dir, cycle, connection, serial, timer, inFlight, stalePaint>>

ReadEvent(eventDir) ==
    /\ eventDir \in mailbox
    /\ mailbox' = mailbox \ {eventDir}
    /\ timer' = (timer \/ eventDir = dir)
    /\ UNCHANGED <<dir, cycle, connection, serial, inFlight, stalePaint>>

StartRender ==
    /\ timer
    /\ serial < MaxRender
    /\ timer' = FALSE
    /\ serial' = serial + 1
    /\ inFlight' = inFlight \cup {Ticket(dir, cycle, connection, serial')}
    /\ UNCHANGED <<dir, cycle, connection, mailbox, stalePaint>>

Complete(ticket) ==
    /\ ticket \in inFlight
    /\ LET current == ticket = Ticket(dir, cycle, connection, serial)
           paint == ~GuardRender \/ current
       IN stalePaint' = (stalePaint \/ (paint /\ ~current))
    /\ inFlight' = inFlight \ {ticket}
    /\ UNCHANGED <<dir, cycle, connection, serial, mailbox, timer>>

ChangeDirectory(newDir) ==
    /\ newDir # dir
    /\ cycle < MaxCycle
    /\ cycle' = cycle + 1
    /\ dir' = newDir
    /\ mailbox' = {}
    /\ timer' = FALSE
    /\ UNCHANGED <<connection, serial, inFlight, stalePaint>>

Reconnect ==
    /\ connection < MaxConnection
    /\ serial < MaxRender
    /\ connection' = connection + 1
    /\ serial' = serial + 1
    /\ inFlight' = inFlight \cup {Ticket(dir, cycle, connection', serial')}
    /\ mailbox' = {}
    /\ UNCHANGED <<dir, cycle, timer, stalePaint>>

Next ==
    \/ \E d \in Directories : Publish(d) \/ ReadEvent(d) \/ ChangeDirectory(d)
    \/ \E ticket \in inFlight : Complete(ticket)
    \/ StartRender \/ Reconnect

Spec == Init /\ [][Next]_vars

NoStalePaint == ~stalePaint
=============================================================================
