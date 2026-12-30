\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE native_settle ----
\* One typing, pixel focus, or pointer cleanup wait. The first probe runs
\* immediately. A timer or any number of coalesced notices can schedule a
\* second probe. The cap never moves. Readiness only ends the wait and is
\* independent of the final input guard and of native_press.Observed.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES kind, phase, budget, notice, facts
vars == <<kind, phase, budget, notice, facts>>
\* A typing probe observes a responder twice. The first fact represents
\* a valid focused field in the target window, the second a matching read.
\* A release needs the new up event, the raised button and an app reply.
Ready == CASE kind = "typing" -> facts[1] /\ facts[2]
           [] kind = "pixel" -> facts[1]
           [] kind = "release" -> facts[1] /\ facts[2] /\ facts[3]
Sample == [1..3 -> BOOLEAN]
Init == /\ kind \in {"typing","pixel","release"}
        /\ phase = "checking" /\ budget = 2
        /\ notice \in BOOLEAN /\ facts \in Sample
Check == /\ phase = "checking"
         /\ LET early == (Mutation = "notice" /\ notice) \/
                         (Mutation = "single" /\ kind = "typing" /\ facts[1]) \/
                         (Mutation = "down" /\ kind = "release" /\ facts[1] /\ facts[3])
                floor == Mutation = "floor" /\ ~notice
            IN phase' = IF early \/ (Ready /\ ~floor) THEN "ready"
                        ELSE IF budget = 1 /\ Mutation # "extend" THEN "timeout"
                        ELSE "waiting"
         /\ budget' = budget - 1 /\ UNCHANGED <<kind,notice,facts>>
Wake == /\ phase = "waiting" /\ budget > 0 /\ phase' = "checking"
        /\ notice' \in BOOLEAN /\ facts' \in Sample /\ UNCHANGED <<kind,budget>>
Next == Check \/ Wake \/ (phase \in {"timeout","ready"} /\ UNCHANGED vars)
Readback == phase = "ready" => Ready
NoFloor == phase = "waiting" => ~Ready
Bounded == phase = "waiting" => budget > 0
====
