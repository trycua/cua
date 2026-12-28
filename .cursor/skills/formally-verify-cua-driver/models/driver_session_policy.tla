\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE driver_session_policy ----
EXTENDS Naturals
CONSTANT Fault
\* One driver, two sessions, one recycled pid, two generations, one
\* transferable token. A second call may overlap the first during end.
VARIABLES phase, busy, cleaned, approved, pid, launched, token, last
vars == <<phase, busy, cleaned, approved, pid, launched, token, last>>
Init == /\ phase = "open" /\ busy = 0 /\ cleaned = FALSE
        /\ approved = FALSE /\ pid = 1 /\ launched = 0 /\ token = 0
        /\ last = "none"

\* The session would allow "base". The driver disabled "disabled".
Admit == /\ phase = "open" /\ busy < 2 /\ busy' = busy + 1
         /\ UNCHANGED <<phase, cleaned, approved, pid, launched, token, last>>
Run(op) ==
    /\ busy > 0
    /\ CASE op = "base" -> Fault = "bypass_base"
         [] op = "disabled" -> Fault = "run_disabled"
         [] op = "ask" -> approved \/ Fault = "skip_consent"
         [] op = "kill" -> launched = pid \/ (launched # 0 /\ Fault = "pid_reuse")
         [] op = "resolve" -> token = 1 \/ (token = 2 /\ Fault = "cross_session_tok")
         [] OTHER -> TRUE
    /\ last' = CASE op = "ask" /\ ~approved -> "unapproved"
                 [] op = "kill" /\ launched # pid -> "wrongProcess"
                 [] op = "resolve" /\ token # 1 -> "wrongSession"
                 [] OTHER -> op
    /\ launched' = IF op = "launch" THEN pid ELSE launched
    /\ busy' = busy - 1
    /\ UNCHANGED <<phase, cleaned, approved, pid, token>>
Grant == /\ phase = "open" /\ approved' = TRUE
         /\ UNCHANGED <<phase, busy, cleaned, pid, launched, token, last>>
Recycle == /\ pid = 1 /\ pid' = 2
           /\ UNCHANGED <<phase, busy, cleaned, approved, launched, token, last>>
Publish == /\ phase = "open" /\ token' \in {1,2}
           /\ UNCHANGED <<phase, busy, cleaned, approved, pid, launched, last>>
End == /\ phase = "open" /\ phase' = "ending"
       /\ UNCHANGED <<busy, cleaned, approved, pid, launched, token, last>>
Cleanup == /\ phase = "ending" /\ (busy = 0 \/ Fault = "early_cleanup")
           /\ phase' = "ended" /\ cleaned' = TRUE
           /\ approved' = FALSE /\ launched' = 0 /\ token' = 0
           /\ UNCHANGED <<busy, pid, last>>
Next == Admit \/ Grant \/ Recycle \/ Publish \/ End \/ Cleanup
        \/ (\E op \in {"base","disabled","ask","launch","kill","resolve","cancel"} : Run(op))
        \/ (phase = "ended" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
CeilingHolds == last # "base"
DisabledNeverRuns == last # "disabled"
ConsentRequired == last # "unapproved"
GrantMatchesProcess == last # "wrongProcess"
CleanupAfterDrain == cleaned => busy = 0
SessionTokenIsolation == last # "wrongSession"
====
