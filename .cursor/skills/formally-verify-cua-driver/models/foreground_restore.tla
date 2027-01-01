\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE foreground_restore ----
\* One contiguous run of 1..3 foreground actions on an exact macOS window T.
\* The prior is a user app U or a floating HUD. O is another app. A target or
\* delivery change ends the run, just like completion. Dropping the request
\* also ends any detached suppression. Native validation, bounded drain and
\* the input deadlines are separate in desktop_state.tla. Read/set is atomic
\* here, so this does not prove the absence of a switch between native calls.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES front, pc, saved, userMoved, undidUser, sent, total, watch, cancelled
vars == <<front, pc, saved, userMoved, undidUser, sent, total, watch, cancelled>>

Init == /\ front \in {"U", "HUD"} /\ pc = "idle" /\ saved = "none"
        /\ userMoved = FALSE /\ undidUser = FALSE /\ sent = 0 /\ total \in 1..3
        /\ watch = FALSE /\ cancelled = FALSE

Save == /\ pc = "idle" /\ pc' = "saved" /\ saved' = front
        /\ UNCHANGED <<front, userMoved, undidUser, sent, total, watch, cancelled>>
Front == /\ pc = "saved" /\ pc' = "fronted" /\ front' = "T"
         /\ UNCHANGED <<saved, userMoved, undidUser, sent, total, watch, cancelled>>
Step == /\ pc = "fronted" /\ front = "T" /\ sent < total
        /\ sent' = sent + 1 /\ watch' = TRUE
        /\ IF Mutation = "per_step" /\ sent' < total
           THEN /\ front' = saved /\ pc' = "saved"
           ELSE UNCHANGED <<front, pc>>
        /\ UNCHANGED <<saved, userMoved, undidUser, total, cancelled>>

\* A switch before activation is outside the handback check. The user does
\* not switch back to T in this model.
UserSwitches == /\ pc \in {"saved", "fronted"} /\ \E a \in {"U", "O"} : a # front /\ front' = a
                /\ userMoved' = (userMoved \/ pc = "fronted")
                /\ UNCHANGED <<pc, saved, undidUser, sent, total, watch, cancelled>>
OtherActivates == /\ pc = "fronted" /\ front # "O" /\ front' = "O"
                  /\ UNCHANGED <<pc, saved, userMoved, undidUser, sent, total, watch, cancelled>>

Restore(drop) ==
  /\ pc = "fronted" /\ (drop \/ sent = total \/ front # "T")
  /\ pc' = "restored" /\ cancelled' = drop
  /\ watch' = (watch /\ (~drop \/ Mutation = "keep_watch"))
  /\ IF (front # "T" /\ Mutation # "override")
         \/ (saved = "HUD" /\ Mutation # "hud")
         \/ (drop /\ Mutation = "leak")
     THEN UNCHANGED <<front, undidUser>>
     ELSE /\ front' = saved
          /\ undidUser' = (undidUser \/ (userMoved /\ front # saved))
  /\ UNCHANGED <<saved, userMoved, sent, total>>
Done == pc = "restored" /\ UNCHANGED vars

Next == Save \/ Front \/ Step \/ UserSwitches \/ OtherActivates
        \/ Restore(FALSE) \/ Restore(TRUE) \/ Done
Spec == Init /\ [][Next]_vars

FR1 == ~undidUser
FR2 == (pc = "restored" /\ ~userMoved /\ saved = "U" /\ front # "O") => front = "U"
OneTurn == pc = "saved" => sent = 0
SafePrior == pc = "restored" => front # "HUD"
NoLateWatch == cancelled => ~watch
====
