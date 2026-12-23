\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE observation ----
\* One input and the handoff to the next. live_session owns freshness,
\* identity and camera lifetime. Here the observer is active at dispatch.
\* The SDK may move work to its executor and X11 to a blocking worker.
\* The report budget is a cap, not a minimum. A native check can finish
\* early. A late event is one sampled before the watch is superseded.
\* Model the window-change channel only, not AX or text readback.
\*
\* everystate -config observation.cfg observation.tla
\* everystate -config observation_<control>.cfg observation.tla
EXTENDS Naturals
CONSTANT Mutation
VARIABLES platform, role, full, timeout, skip, phase, watch, report,
          event, focus, grabbed, checked, confirmed, late, earlier, sent
policy == <<platform, role, full, timeout, skip>>
receipt == <<focus, grabbed, checked, confirmed>>
vars == <<policy, phase, watch, report, event, receipt, late, earlier, sent>>
Events == {"quiet", "blink", "modal", "closed", "switch", "popup"}
Structural == {"modal", "closed", "switch"}
Min(a,b) == IF a < b THEN a ELSE b
Default == IF platform = "X11" THEN 800 ELSE 1000
\* 10001 denotes an unset host value, outside the clamped range.
Deadline == IF timeout = 10001 THEN Default ELSE timeout
Direct == IF platform = "X11" THEN Deadline ELSE Min(300, Deadline)
Short == role \in {"middle", "watched"} /\ ~full

Init ==
    /\ platform \in {"X11", "Mac"}
    /\ role \in {"direct", "middle", "final", "watched"}
    /\ full \in BOOLEAN /\ timeout \in {10001, 0, 35, 600}
    /\ skip \in (IF platform = "Mac" /\ role # "watched" THEN BOOLEAN ELSE {FALSE})
    /\ phase = "Dispatch" /\ watch = 0 /\ report = 0
    /\ event = "quiet" /\ focus = "unknown" /\ grabbed = FALSE
    /\ checked = FALSE /\ confirmed = FALSE /\ late = FALSE /\ earlier = FALSE /\ sent = FALSE

\* A watched call can be the only (hence final) step of run_steps.
Dispatch ==
    /\ phase = "Dispatch" /\ phase' = "Checking"
    /\ watch' = IF Mutation = "ignore_timeout" THEN Default ELSE Deadline
    /\ LET fast == (role = "middle" \/ (role = "watched" /\ Mutation # "lose_scope")
                    \/ Mutation = "always_batch") /\ (~full \/ Mutation = "ignore_full")
           budget == IF platform = "Mac" THEN 300 ELSE watch'
       IN report' = IF skip \/ (platform = "Mac" /\ role = "watched" /\ fast)
                    THEN 0 ELSE Min(watch', IF fast THEN Min(budget,100) ELSE budget)
    /\ UNCHANGED <<policy, event, receipt, late, earlier, sent>>

\* Only a positively attributed window change can confirm after focus
\* leaves. An unattributed popup needs retained focus. A grab vetoes both.
Evidence(e,f,g) == ~g /\ (e \in Structural \/ (e = "popup" /\ f = "kept"))
Check ==
    /\ phase = "Checking"
    /\ event' \in (IF report = 0 THEN {"quiet"} ELSE Events)
    /\ focus' \in {"kept","lost","unknown"} /\ grabbed' \in BOOLEAN
    /\ checked' = ~(Mutation = "skip_focus" /\ Short)
    /\ confirmed' = (platform = "X11" /\
         (Evidence(event',focus',grabbed' /\ Mutation # "ignore_grab")
          \/ (Mutation = "trust_damage" /\ event' = "blink")))
    /\ phase' = IF report < watch /\ event' \in {"quiet","blink"}
                THEN "Detached" ELSE "Returned"
    /\ UNCHANGED <<policy, watch, report, late, earlier, sent>>

\* Damage may wake a read. It cannot end the window watch or upgrade
\* the receipt. A late change is a separate note, never delivery evidence.
Tail ==
    /\ phase = "Detached" /\ phase' = "Returned"
    /\ event' \in Events
    /\ late' = (event' \in Structural \cup {"popup"})
    /\ earlier' = (late' /\ Mutation # "lose_late")
    /\ confirmed' = (confirmed \/ (earlier' /\ Mutation = "credit_late"))
    /\ UNCHANGED <<policy, watch, report, focus, grabbed, checked, sent>>

\* The independent preflight can encounter a new blocker even when
\* observation was disabled. Structural changes stale a live plan.
NextInput ==
    /\ phase = "Returned" /\ phase' = "Done"
    /\ event' \in {event,"modal","closed","switch"}
    /\ sent' = (~(event' \in {"modal","closed"} \/ (role = "watched" /\ event' = "switch"))
                \/ Mutation = "no_guard")
    /\ UNCHANGED <<policy, watch, report, receipt, late, earlier>>
Done == phase = "Done" /\ UNCHANGED vars
Next == Dispatch \/ Check \/ Tail \/ NextInput \/ Done
Spec == Init /\ [][Next]_vars

TypeOK == /\ phase \in {"Dispatch","Checking","Detached","Returned","Done"}
          /\ report \in 0..watch /\ watch \in 0..1000 /\ event \in Events
          /\ focus \in {"kept","lost","unknown"}
          /\ {grabbed,checked,confirmed,earlier,sent} \subseteq BOOLEAN
HostDeadline == phase # "Dispatch" => watch = Deadline
DirectPreserved == phase # "Dispatch" /\ role \in {"direct","final"} /\ ~skip => report = Direct
FullPreserved == phase # "Dispatch" /\ full /\ ~skip => report = Direct
FastBound == phase # "Dispatch" /\ Short =>
    report = IF skip \/ (platform = "Mac" /\ role = "watched") THEN 0 ELSE Min(100,Direct)
FocusChecked == phase \in {"Detached","Returned","Done"} /\ platform = "X11" => checked
DeliveryBound == phase = "Returned" /\ ~earlier /\ platform = "X11" /\ event # "blink" =>
                 confirmed = Evidence(event,focus,grabbed)
DamageIsNotEvidence == event = "blink" => ~confirmed
LateReported == late => earlier
NoLateCredit == earlier => ~confirmed
TargetGuarded == sent => event \notin {"modal","closed"} /\ (role # "watched" \/ event # "switch")
====
