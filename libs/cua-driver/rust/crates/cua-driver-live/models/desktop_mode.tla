\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_mode ----
\* Two actions on one target. The desktop_state, desktop_handback and
\* desktop_watch models refine the protected interval and its release.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES host, optIn, delivery, phase, count, background, cursor, stopped
vars == <<host, optIn, delivery, phase, count, background, cursor, stopped>>
policy == <<host, optIn>>
Idle == [loan |-> "free", watch |-> "off"]
Isolated(route) == [loan |-> route, watch |-> "armed"]
direct == IF Mutation = "escalate" /\ delivery = "foreground" THEN TRUE
          ELSE host = "Foreground" /\ delivery # "background"
route == IF delivery = "foreground" THEN "borrowed" ELSE "isolated"
drain == background.loan # "free" /\ (direct \/ background.loan # route)

Init ==
    /\ host \in {"Foreground", "Background"} /\ optIn \in BOOLEAN
    /\ phase = "Choose" /\ delivery = "default" /\ count = 0
    /\ background = Idle /\ cursor = FALSE /\ stopped = FALSE
Choose ==
    /\ phase = "Choose" /\ delivery' \in {"default", "foreground", "background"}
    /\ phase' = "Prepare"
    /\ UNCHANGED <<policy, count, background, cursor, stopped>>

\* The lane stays pinned through restoration. A handoff consumes all
\* passive authority as well. Direct actions leave Idle unchanged.
Drain ==
    /\ phase = "Prepare" /\ drain
    /\ background' = IF Mutation = "keep_undo" /\ direct
                     THEN [background EXCEPT !.loan = "free"] ELSE Idle
    /\ UNCHANGED <<policy, delivery, phase, count, cursor, stopped>>
Start ==
    /\ phase = "Prepare" /\ (~drain \/ Mutation = "skip_drain")
    /\ phase' = "Ready"
    /\ background' = IF direct /\ Mutation # "guard_direct" THEN background ELSE Isolated(route)
    /\ cursor' = (~direct \/ optIn \/ Mutation = "always_draw")
    /\ UNCHANGED <<policy, delivery, count, stopped>>

\* A user switch retires an isolated action's authority permanently.
UserSwitch ==
    /\ background.watch = "armed"
    /\ background' = [background EXCEPT !.watch = "left"]
    /\ UNCHANGED <<policy, delivery, phase, count, cursor, stopped>>
Compensate ==
    /\ background.watch = "armed" \/ (background.watch = "left" /\ Mutation = "ignore_user")
    /\ background' = IF background.watch = "left"
                     THEN [background EXCEPT !.watch = "overridden"] ELSE background
    /\ UNCHANGED <<policy, delivery, phase, count, cursor, stopped>>
Send ==
    /\ phase = "Ready" /\ (~stopped \/ Mutation = "ignore_stop")
    /\ phase' = "Sent" /\ count' = count + 1
    /\ UNCHANGED <<policy, delivery, background, cursor, stopped>>
Cancel ==
    /\ phase = "Ready" /\ ~stopped /\ stopped' = TRUE
    /\ UNCHANGED <<policy, delivery, phase, count, background, cursor>>
NextTool ==
    /\ phase = "Sent" /\ count < 2 /\ phase' = "Choose"
    /\ UNCHANGED <<policy, delivery, count, background, cursor, stopped>>
Done == (stopped \/ (phase = "Sent" /\ count = 2)) /\ UNCHANGED vars
Next == Choose \/ Drain \/ Start \/ Send \/ NextTool \/ Cancel \/ Done \/ UserSwitch \/ Compensate
Spec == Init /\ [][Next]_vars

IsolatedByHost == direct => (host = "Foreground" /\ delivery # "background")
Ready == phase \in {"Ready", "Sent"}
NoLoan == Ready /\ direct => background.loan = "free"
Protected == Ready /\ ~direct => background.loan = route
OptInOnly == Ready /\ direct /\ cursor => optIn
UserWins == background.watch # "overridden"
NoLateUndo == Ready /\ direct => background.watch = "off"
StopWins == phase = "Sent" => ~stopped
====
