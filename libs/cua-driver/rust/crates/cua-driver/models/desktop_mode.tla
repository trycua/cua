\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_mode ----
\* Two tools in one request, on the same target. The host decides whether
\* focus can be left with the target. A delivery choice can request more
\* isolation, never less. The native loan is detailed in desktop_state.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES host, optIn, delivery, phase, count, direct, loan, cursor, stopped,
          epoch, armed, user, undo
vars == <<host, optIn, delivery, phase, count, direct, loan, cursor, stopped,
          epoch, armed, user, undo>>
policy == <<host, optIn>>
watch == <<epoch, armed, user, undo>>
choices == {"default", "foreground", "background"}
Init ==
    /\ host \in {"Foreground", "Background"} /\ optIn \in BOOLEAN
    /\ phase = "Choose" /\ delivery = "default" /\ count = 0
    /\ direct = FALSE /\ loan = "free" /\ cursor = FALSE /\ stopped = FALSE
    /\ epoch = 1 /\ armed = 0 /\ user = FALSE /\ undo = "none"

Choose ==
    /\ phase = "Choose" /\ delivery' \in choices
    /\ direct' = IF Mutation = "escalate" /\ delivery' = "foreground"
                 THEN TRUE ELSE host = "Foreground" /\ delivery' # "background"
    /\ phase' = "Prepare"
    /\ UNCHANGED <<policy, count, loan, cursor, stopped, watch>>

\* Dispatch::prepare can reuse the same isolated route, including a
\* borrowed foreground. A direct successor MUST drain even that loan.
route == IF delivery = "foreground" THEN "borrowed" ELSE "isolated"
drain == loan # "free" /\ (direct \/ loan # route)
Drain ==
    /\ phase = "Prepare" /\ drain /\ loan' = "free"
    /\ UNCHANGED <<policy, delivery, phase, count, direct, cursor, stopped, watch>>
Start ==
    /\ phase = "Prepare" /\ (~drain \/ Mutation = "skip_drain")
    /\ phase' = "Ready"
    /\ loan' = IF direct /\ Mutation # "guard_direct" THEN loan ELSE route
    /\ cursor' = (~direct \/ optIn \/ Mutation = "always_draw")
    /\ epoch' = IF direct /\ Mutation # "keep_undo" THEN epoch + 1 ELSE epoch
    /\ armed' = IF direct THEN armed ELSE epoch
    /\ user' = (direct /\ user)
    /\ UNCHANGED <<policy, delivery, count, direct, stopped, undo>>

\* A matching late notification can arrive after the protected worker
\* returned. The epoch and a latched user decision veto its compensation.
UserSwitch ==
    /\ armed # 0 /\ ~user /\ user' = TRUE
    /\ UNCHANGED <<policy, delivery, phase, count, direct, loan, cursor, stopped,
                   epoch, armed, undo>>
Compensate ==
    /\ armed = epoch /\ (~user \/ Mutation = "ignore_user")
    /\ undo' = CASE user -> "after user"
                    [] direct /\ phase \in {"Ready", "Sent"} -> "after handoff"
                    [] OTHER -> "allowed"
    /\ UNCHANGED <<policy, delivery, phase, count, direct, loan, cursor, stopped,
                   epoch, armed, user>>
Send ==
    /\ phase = "Ready" /\ (~stopped \/ Mutation = "ignore_stop")
    /\ phase' = "Sent" /\ count' = count + 1
    /\ UNCHANGED <<policy, delivery, direct, loan, cursor, stopped, watch>>
Cancel ==
    /\ phase = "Ready" /\ ~stopped /\ stopped' = TRUE
    /\ UNCHANGED <<policy, delivery, phase, count, direct, loan, cursor, watch>>
NextTool ==
    /\ phase = "Sent" /\ count < 2 /\ phase' = "Choose"
    /\ UNCHANGED <<policy, delivery, count, direct, loan, cursor, stopped, watch>>
Done == (stopped \/ (phase = "Sent" /\ count = 2)) /\ UNCHANGED vars
Next == Choose \/ Drain \/ Start \/ Send \/ NextTool \/ Cancel \/ Done \/ UserSwitch \/ Compensate
Spec == Init /\ [][Next]_vars

IsolatedByHost == direct => (host = "Foreground" /\ delivery # "background")
Ready == phase \in {"Ready", "Sent"}
NoLoan == Ready /\ direct => loan = "free"
Protected == Ready /\ ~direct => loan = route
OptInOnly == Ready /\ direct /\ cursor => optIn
UserWins == undo # "after user"
NoLateUndo == undo # "after handoff"
StopWins == phase = "Sent" => ~stopped
====
