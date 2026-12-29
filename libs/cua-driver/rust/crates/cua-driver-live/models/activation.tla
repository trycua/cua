\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE activation ----
\* One persistent exact-window activation after the already-front check
\* missed. One tick is one verification interval (20 ms). Six intervals
\* suffice to include a full stable run (100 ms), a restart and timeout.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES tick, phase, notice, read, since, fast, run, proof
vars == <<tick, phase, notice, read, since, fast, run, proof>>
Limit == 6
Stable == 5
Notices == {"none","cached","pid","other","exact","disturbed"}
Reads == {"miss","torn","exact","strong"}
\* A fresh AX notification never replaces native readback. "strong" adds
\* NSWorkspace, SkyLight and global front order to the exact postcondition.
Init ==
    /\ tick = 0 /\ phase = "Seeking" /\ notice \in {"none","cached"}
    /\ read = "miss" /\ since = 0 /\ fast = FALSE
    /\ run = 0 /\ proof = FALSE

Sample(event, native) ==
    /\ phase \in {"Seeking","Confirming"}
    /\ notice' = IF event = "same" THEN notice ELSE event
    /\ read' = native
    /\ LET changed == event \notin {"same","disturbed"}
           exact == native \in {"exact","strong"}
           fresh == notice' = "exact"
           restart == phase = "Seeking" \/ (changed /\ Mutation # "ignore_bounce")
           ok == exact
           quick == (fresh \/ (Mutation = "trust_pid" /\ notice' = "pid")
                           \/ (Mutation = "trust_cache" /\ notice' = "cached"))
                    /\ (native = "strong" \/ Mutation = "ignore_workspace")
                    /\ Mutation # "full_only"
       IN /\ since' = IF restart \/ ~ok THEN tick ELSE since
          /\ fast' = (ok /\ quick /\ (restart \/ fast))
          /\ phase' = CASE Mutation = "trust_notice" /\ fresh /\ ~exact -> "Confirmed"
                           [] ok /\ (tick >= since' + Stable
                             \/ (fast' /\ (tick > since' \/ Mutation = "one_read")))
                                -> "Confirmed"
                           [] tick = Limit -> IF ok /\ Mutation = "trust_timeout"
                                              THEN "Confirmed" ELSE "Expired"
                           [] ok -> "Confirming"
                           [] OTHER -> "Seeking"
          \* Independent evidence: count successive exact reads in this
          \* focus generation, and whether every one is corroborated.
          /\ run' = IF ~exact THEN 0 ELSE IF changed THEN 1 ELSE run + 1
          /\ proof' = (fresh /\ native = "strong" /\ (run' = 1 \/ proof))
    /\ tick' = tick + 1

Done == phase \in {"Confirmed","Expired"} /\ UNCHANGED vars
Next == Done \/ \E event \in {"same","none","pid","other","exact","disturbed"},
                       native \in Reads : Sample(event, native)
Spec == Init /\ [][Next]_vars

TypeOK == /\ phase \in {"Seeking","Confirming","Confirmed","Expired"}
          /\ tick \in 0..(Limit+1) /\ since \in 0..tick /\ run \in 0..tick
          /\ notice \in Notices /\ read \in Reads /\ {fast, proof} \subseteq BOOLEAN
NativeEvidence == phase = "Confirmed" => read \in {"strong","exact"}
TwoReads == phase = "Confirmed" => run >= 2
Corroborated == phase = "Confirmed" /\ run <= Stable => proof
FastConfirmation == proof /\ run >= 2 => phase = "Confirmed"
StableFallback == run > Stable => phase = "Confirmed"
DeadlineBound == tick > Limit => phase \in {"Confirmed","Expired"}
====
