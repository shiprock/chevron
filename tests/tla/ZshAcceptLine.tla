---- MODULE ZshAcceptLine ----
EXTENDS Naturals

CONSTANT BreakWrapperCycle
VARIABLES widget, original, pluginTarget, setups, pc, entered, collapses, accepts
vars == <<widget, original, pluginTarget, setups, pc, entered, collapses, accepts>>

Init ==
    /\ widget = "builtin" /\ original = "builtin" /\ pluginTarget = "builtin"
    /\ setups = 0 /\ pc = "setup" /\ entered = FALSE
    /\ collapses = 0 /\ accepts = 0

SourceChevron ==
    /\ pc = "setup" /\ setups < 4
    /\ widget' = "chevron"
    /\ original' = IF widget = "chevron" THEN original ELSE widget
    /\ setups' = setups + 1
    /\ UNCHANGED <<pluginTarget, pc, entered, collapses, accepts>>

\* One plugin wraps the current widget. A fresh wrapper around Chevron
\* has the same call target as its earlier incarnation.
SourcePlugin ==
    /\ pc = "setup" /\ setups < 4 /\ widget # "plugin"
    /\ pluginTarget' = widget /\ widget' = "plugin"
    /\ setups' = setups + 1
    /\ UNCHANGED <<original, pc, entered, collapses, accepts>>

PressEnter ==
    /\ pc = "setup" /\ setups > 0
    /\ pc' = widget
    /\ UNCHANGED <<widget, original, pluginTarget, setups, entered, collapses, accepts>>

CallPlugin ==
    /\ pc = "plugin"
    /\ pc' = pluginTarget
    /\ UNCHANGED <<widget, original, pluginTarget, setups, entered, collapses, accepts>>

CallChevron ==
    /\ pc = "chevron"
    /\ pc' = IF entered /\ BreakWrapperCycle THEN "builtin" ELSE original
    /\ collapses' = IF entered /\ BreakWrapperCycle THEN collapses
                     ELSE IF collapses = 0 THEN 1 ELSE 2
    /\ entered' = TRUE
    /\ UNCHANGED <<widget, original, pluginTarget, setups, accepts>>

CallBuiltin ==
    /\ pc = "builtin"
    /\ pc' = "done" /\ accepts' = accepts + 1
    /\ UNCHANGED <<widget, original, pluginTarget, setups, entered, collapses>>

Next == SourceChevron \/ SourcePlugin \/ PressEnter \/ CallPlugin \/ CallChevron \/ CallBuiltin
Spec == Init /\ [][Next]_vars /\ WF_vars(CallPlugin \/ CallChevron \/ CallBuiltin)

CollapseOnce == collapses <= 1
AcceptedOnce == pc = "done" => accepts = 1
EnterFinishes == (pc \in {"plugin", "chevron", "builtin"}) ~> (pc = "done")
====
