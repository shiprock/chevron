---------------------------- MODULE LivePrompt -----------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS MaxCycle, MaxConnection, MaxRender, GuardRender, GuardCollapse, GuardContinuation
Directories == {"first", "second"}
Ticket(dir, cycle, connection, serial) ==
    [dir |-> dir, cycle |-> cycle, connection |-> connection, serial |-> serial]

VARIABLES dir, cycle, connection, serial, mailbox, timer, inFlight, stalePaint,
          editor, overwrittenCollapse, resetDuringContinuation
editorVars == <<editor, overwrittenCollapse, resetDuringContinuation>>
vars == <<dir, cycle, connection, serial, mailbox, timer, inFlight, stalePaint, editorVars>>

Init ==
    /\ dir = "first"
    /\ cycle = 0
    /\ connection = 0
    /\ serial = 0
    /\ mailbox = {}
    /\ timer = FALSE
    /\ inFlight = {}
    /\ stalePaint = FALSE
    /\ editor = "primary"
    /\ overwrittenCollapse = FALSE
    /\ resetDuringContinuation = FALSE

\* Mail is an invalidation hint. It never contains rendered prompt text.
Publish(eventDir) ==
    /\ Cardinality(mailbox) < 1
    /\ mailbox' = mailbox \cup {eventDir}
    /\ UNCHANGED <<dir, cycle, connection, serial, timer, inFlight, stalePaint>>
    /\ UNCHANGED editorVars

ReadEvent(eventDir) ==
    /\ eventDir \in mailbox
    /\ mailbox' = mailbox \ {eventDir}
    /\ timer' = (timer \/ eventDir = dir)
    /\ UNCHANGED <<dir, cycle, connection, serial, inFlight, stalePaint>>
    /\ UNCHANGED editorVars

StartRender ==
    /\ timer
    /\ serial < MaxRender
    /\ timer' = FALSE
    /\ serial' = serial + 1
    /\ inFlight' = inFlight \cup {Ticket(dir, cycle, connection, serial')}
    /\ UNCHANGED <<dir, cycle, connection, mailbox, stalePaint>>
    /\ UNCHANGED editorVars

Complete(ticket) ==
    /\ ticket \in inFlight
    /\ LET current == ticket = Ticket(dir, cycle, connection, serial)
           apply == (~GuardRender \/ current) /\ (~GuardCollapse \/ editor # "collapsed")
           reset == apply /\ (~GuardContinuation \/ editor # "continuation")
       IN /\ stalePaint' = (stalePaint \/ (apply /\ ~current))
          /\ overwrittenCollapse' = (overwrittenCollapse \/ (apply /\ editor = "collapsed"))
          /\ resetDuringContinuation' = (resetDuringContinuation \/
                                            (reset /\ editor = "continuation"))
    /\ inFlight' = inFlight \ {ticket}
    /\ UNCHANGED <<dir, cycle, connection, serial, mailbox, timer, editor>>

EnterContinuation ==
    /\ editor = "primary"
    /\ editor' = "continuation"
    /\ UNCHANGED <<dir, cycle, connection, serial, mailbox, timer, inFlight,
                   stalePaint, overwrittenCollapse, resetDuringContinuation>>

Collapse ==
    /\ editor = "primary"
    /\ editor' = "collapsed"
    /\ UNCHANGED <<dir, cycle, connection, serial, mailbox, timer, inFlight,
                   stalePaint, overwrittenCollapse, resetDuringContinuation>>

Precmd(newDir) ==
    /\ cycle < MaxCycle
    /\ cycle' = cycle + 1
    /\ dir' = newDir
    /\ editor' = "primary"
    /\ mailbox' = IF newDir = dir THEN mailbox ELSE {}
    /\ timer' = IF newDir = dir THEN timer ELSE FALSE
    /\ UNCHANGED <<connection, serial, inFlight, stalePaint,
                   overwrittenCollapse, resetDuringContinuation>>

Reconnect ==
    /\ connection < MaxConnection
    /\ serial < MaxRender
    /\ connection' = connection + 1
    /\ serial' = serial + 1
    /\ inFlight' = inFlight \cup {Ticket(dir, cycle, connection', serial')}
    /\ mailbox' = {}
    /\ UNCHANGED <<dir, cycle, timer, stalePaint>>
    /\ UNCHANGED editorVars

Next ==
    \/ \E d \in Directories : Publish(d) \/ ReadEvent(d) \/ Precmd(d)
    \/ \E ticket \in inFlight : Complete(ticket)
    \/ StartRender \/ Reconnect \/ EnterContinuation \/ Collapse

Spec == Init /\ [][Next]_vars

NoStalePaint == ~stalePaint
CollapseSurvivesCompletion == ~overwrittenCollapse
NoResetDuringContinuation == ~resetDuringContinuation
=============================================================================
