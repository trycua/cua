\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE native_press ----
\* One press or key post and one retained control (or native display).
\* Two distinct semantic values stand for a label, selection or AXValue.
\* A page may move independently. A PID-scoped notification may be for
\* another element or never arrive. A notice racing a read is modeled
\* by Notify just after Read, since the waiter samples before reading.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES phase, before, value, scope, notice, page, confirmed
vars == <<phase, before, value, scope, notice, page, confirmed>>
Init == /\ phase = "armed" /\ before \in 0..1 /\ value = before
        /\ scope = "target" /\ notice = FALSE /\ page = FALSE /\ confirmed = FALSE
Press == /\ phase = "armed" /\ phase' \in {"sent","failed"}
         /\ UNCHANGED <<before,value,scope,notice,page,confirmed>>
Active == phase \in {"sent","waiting","woken","final"}
Notify == /\ (phase = "armed" \/ Active) /\ notice' = TRUE
          /\ UNCHANGED <<phase,before,value,scope,page,confirmed>>
Update == /\ Active /\ value' \in 0..1 /\ page' \in BOOLEAN
          /\ scope' \in {"target","otherWindow","otherRole","unreadable","empty","passive","late"}
          /\ UNCHANGED <<phase,before,notice,confirmed>>
\* One immediate read, then notifications or a single final deadline read.
Wake == /\ phase = "waiting" /\ phase' \in {"woken","final"}
        /\ (phase' = "final" \/ notice \/ Mutation = "poll")
        /\ UNCHANGED <<before,value,scope,notice,page,confirmed>>
Read == /\ phase \in {"sent","woken","final"}
        /\ confirmed' = ((notice /\ Mutation = "notice") \/
                         (page /\ Mutation = "page") \/
                         (before # value /\ ~(page /\ Mutation = "mask") /\
                          (scope = "target" \/
                          (scope = "passive" /\ Mutation = "passive") \/
                          (scope = "otherWindow" /\ Mutation = "pid"))))
        /\ phase' = IF confirmed' \/ phase = "final" THEN "done" ELSE "waiting"
        /\ notice' = FALSE
        /\ UNCHANGED <<before,value,scope,page>>
Next == Press \/ Notify \/ Update \/ Wake \/ Read \/ (phase \in {"done","failed"} /\ UNCHANGED vars)
Observed == confirmed => phase = "done" /\ value # before /\ scope = "target"
TargetWins == (phase = "done" /\ scope = "target" /\ value # before) => confirmed
SentOnly == phase = "failed" => ~confirmed
OnNotice == phase = "woken" => notice
====
