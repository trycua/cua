\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE driver_session_policy ----
EXTENDS Naturals
CONSTANT Fault
\* One driver, two sessions, one recycled pid, two generations, one
\* transferable token. A second call may overlap the first during end.
VARIABLES held, phase, busy, cleaned, approved, pid, launched, token, sweep, last
vars == <<held, phase, busy, cleaned, approved, pid, launched, token, sweep, last>>
Buttons == {"left","middle","right"}
Init == /\ held = {}
        /\ phase = "open" /\ busy = 0 /\ cleaned = FALSE
        /\ approved = FALSE /\ pid = 1 /\ launched = 0 /\ token = 0
        /\ last = "none" /\ sweep = "idle"

\* The session would allow "base". The driver disabled "disabled".
Admit == /\ (phase = "open" \/ Fault = "late_admit") /\ busy < 2
         /\ busy' = busy + 1
         /\ last' = IF phase # "open" THEN "late" ELSE last
         /\ sweep' = IF sweep = "picked" THEN "used" ELSE sweep
         /\ UNCHANGED <<held, phase, cleaned, approved, pid, launched, token>>

\* An idle candidate may be used and drain before the sweep gets the lock.
\* Ending for idleness rechecks both in_flight and the refreshed last use.
PickIdle == /\ phase = "open" /\ busy = 0 /\ sweep = "idle"
            /\ sweep' = "picked"
            /\ UNCHANGED <<held, phase, busy, cleaned, approved, pid, launched, token, last>>
Sweep == /\ phase = "open" /\ sweep # "idle" /\ busy = 0
         /\ phase' = IF sweep = "picked" \/ Fault = "stale_sweep" THEN "ending" ELSE phase
         /\ last' = IF phase' = "ending" /\ sweep = "used" THEN "stale" ELSE last
         /\ sweep' = "idle"
         /\ UNCHANGED <<held, busy, cleaned, approved, pid, launched, token>>
Run(op, button) ==
    /\ busy > 0
    /\ CASE op = "down" -> button \notin held
         [] op = "up" -> button \in held
         [] op = "base" -> Fault = "bypass_base"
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
    \* An admitted down can finish after End. Cancellation before the send
    \* leaves the old state intact. After the send there is no yield.
    /\ held' = CASE op = "down" -> held \cup {button}
                 [] op = "up" -> held \ {button}
                 [] OTHER -> held
    /\ UNCHANGED <<phase, cleaned, approved, pid, token, sweep>>
Grant == /\ phase = "open" /\ approved' = TRUE
         /\ UNCHANGED <<held, phase, busy, cleaned, pid, launched, token, sweep, last>>
Recycle == /\ pid = 1 /\ pid' = 2
           /\ UNCHANGED <<held, phase, busy, cleaned, approved, launched, token, sweep, last>>
Publish == /\ phase = "open" /\ token' \in {1,2}
           /\ UNCHANGED <<held, phase, busy, cleaned, approved, pid, launched, sweep, last>>
End == /\ phase = "open" /\ phase' = "ending"
       /\ UNCHANGED <<held, busy, cleaned, approved, pid, launched, token, sweep, last>>
Cleanup == /\ phase = "ending" /\ (busy = 0 \/ Fault = "early_cleanup")
           /\ phase' = "ended" /\ cleaned' = TRUE
           /\ approved' = FALSE /\ launched' = 0 /\ token' = 0
           /\ held' = CASE Fault = "skip_release" -> held
                        [] Fault = "release_one" /\ held # {} ->
                              held \ {CHOOSE b \in held : TRUE}
                        [] OTHER -> {}
           /\ UNCHANGED <<busy, pid, sweep, last>>
Next == PickIdle \/ Sweep \/ Admit \/ Grant \/ Recycle \/ Publish \/ End \/ Cleanup
        \/ (\E b \in Buttons : Run("down", b) \/ Run("up", b))
        \/ (\E op \in {"base","disabled","ask","launch","kill","resolve","cancel"} : Run(op, "none"))
        \/ (phase = "ended" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
CeilingHolds == last # "base"
DisabledNeverRuns == last # "disabled"
ConsentRequired == last # "unapproved"
GrantMatchesProcess == last # "wrongProcess"
NoLateAdmission == last # "late"
IdleRechecked == last # "stale"
CleanupAfterDrain == cleaned => busy = 0
AllButtonsReleased == phase = "ended" => held = {}
SessionTokenIsolation == last # "wrongSession"
====
