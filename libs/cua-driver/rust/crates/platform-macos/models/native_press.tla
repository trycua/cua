\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE native_press ----
\* One advertised native press and one retained display or toggle. The
\* observer is PID-scoped, so a notification may refer to another window,
\* arrive late, or never arrive. A changed readback must be from the
\* original control in the addressed window, within the read budget.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES phase, before, value, scope, notice, confirmed
vars == <<phase, before, value, scope, notice, confirmed>>
Init == /\ phase = "armed" /\ before \in 0..1 /\ value = before
        /\ scope = "target" /\ notice = FALSE /\ confirmed = FALSE
Press == /\ phase = "armed" /\ phase' \in {"sent","failed"}
         /\ UNCHANGED <<before,value,scope,notice,confirmed>>
Notify == /\ phase \in {"armed","sent"} /\ notice' = TRUE
          /\ UNCHANGED <<phase,before,value,scope,confirmed>>
Update == /\ phase = "sent" /\ value' \in 0..1
          /\ scope' \in {"target","otherWindow","otherRole","unreadable","late"}
          /\ UNCHANGED <<phase,before,notice,confirmed>>
Read == /\ phase = "sent" /\ phase' = "done"
        /\ confirmed' = ((notice /\ Mutation = "notice") \/
                         (before # value /\ (scope = "target" \/
                          (scope = "otherWindow" /\ Mutation = "pid"))))
        /\ UNCHANGED <<before,value,scope,notice>>
Next == Press \/ Notify \/ Update \/ Read \/ (phase \in {"done","failed"} /\ UNCHANGED vars)
Observed == confirmed => phase = "done" /\ value # before /\ scope = "target"
SentOnly == phase = "failed" => ~confirmed
====
