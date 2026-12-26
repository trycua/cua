\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE observation ----
\* One dispatch through admission of the next input. A synchronous sample
\* can find a window already open without waiting for a future one. Model
\* a background Mac action with a prior app to protect. desktop_state owns
\* cancellation and user intent, desktop_watch the notification journal.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES platform, role, full, timeout, skip, drained,
          phase, watch, report, sample, guard, retry, cursor, event, focus, grabbed,
          checked, confirmed, source, earlier, sent
policy == <<platform, role, full, timeout, skip, drained>>
plan == <<watch, report, sample>>
receipt == <<focus, grabbed, checked, confirmed>>
vars == <<policy, phase, plan, guard, retry, cursor, event, receipt, source, earlier, sent>>
Events == {"quiet", "blink", "open", "modal", "closed", "switch", "popup"}
Structural == {"open", "modal", "closed", "switch"}
Sources == {"none", "reported", "race", "late", "otherCaller", "otherPid", "expired"}
Min(a,b) == IF a < b THEN a ELSE b
Mac == platform = "Mac"
Default == IF Mac THEN 1000 ELSE 800
\* 10001 means unset, outside the clamped host range.
Deadline == IF timeout = 10001 THEN Default ELSE timeout
Short == role \in {"middle", "watched"} /\ ~full
Direct == IF Mac \/ drained THEN 0 ELSE Min(100, Deadline)
Full == IF Mac THEN Min(95, Deadline) ELSE Deadline

Init ==
    /\ platform \in {"X11", "Mac"}
    /\ role \in {"direct", "middle", "final", "watched"}
    /\ full \in BOOLEAN /\ timeout \in {10001, 0, 35, 600}
    /\ skip \in (IF Mac THEN BOOLEAN ELSE {FALSE})
    /\ drained \in (IF Mac THEN {FALSE} ELSE BOOLEAN)
    /\ phase = "Dispatch" /\ watch = 0 /\ report = 0 /\ sample = FALSE
    /\ retry = FALSE /\ cursor = 0
    /\ guard = FALSE /\ event = "quiet" /\ focus = "unknown" /\ grabbed = FALSE
    /\ checked = FALSE /\ confirmed = FALSE /\ source = "none" /\ earlier = FALSE /\ sent = FALSE

\* Zero timeout disables the report. An explicit skip wins over full
\* pacing. An X11 acknowledgement removes waiting, never the focus check.
Dispatch ==
    /\ phase = "Dispatch" /\ phase' = "Checking"
    /\ watch' = IF Mutation = "ignore_timeout" THEN Default ELSE Deadline
    /\ LET watched == role = "watched" /\ Mutation # "lose_scope"
           fast == role = "middle" \/ watched \/ Mutation = "always_batch"
           sync == full /\ Mutation # "ignore_full"
       IN /\ sample' = (watch' > 0 /\ ~skip /\
                (~Mac \/ sync \/ (~watched /\ Mutation # "skip_sample")))
          /\ report' = CASE ~sample' -> 0
                          [] Mac -> IF sync \/ Mutation = "wait_quiet" THEN Min(95,watch') ELSE 0
                          [] sync -> watch'
                          [] drained -> 0
                          [] OTHER -> Min(watch', IF fast THEN 65 ELSE 100)
    /\ guard' = Mac
    /\ UNCHANGED <<policy, retry, cursor, event, receipt, source, earlier, sent>>

Evidence(e,f,g) == ~g /\ (e \in Structural \/ (e = "popup" /\ f = "kept"))
Check ==
    /\ phase = "Checking"
    /\ event' \in (IF sample THEN Events ELSE {"quiet"})
    /\ focus' \in (IF Mac THEN {"unknown"} ELSE {"kept","lost","unknown"})
    /\ grabbed' \in (IF Mac THEN {FALSE} ELSE BOOLEAN)
    /\ checked' = ~(Mutation = "skip_focus" /\ Short)
    /\ confirmed' = (~Mac /\
         (Evidence(event',focus',grabbed' /\ Mutation # "ignore_grab")
          \/ (Mutation = "trust_damage" /\ event' = "blink")))
    \* A missed AX hit can fall back once to the routed pointer. The
    \* second baseline includes the previous attempt's opens. A cursor at
    \* epoch 1 (first read) or 2 (retry) excludes those already reported.
    /\ LET quiet == event' \in {"quiet","blink"}
           next == IF report < watch /\ quiet THEN "Detached" ELSE "Returned"
       IN /\ phase' \in IF Mac /\ sample /\ ~retry THEN {next,"Checking"} ELSE {next}
          /\ retry' = (retry \/ phase' = "Checking")
          /\ cursor' = CASE retry /\ Mutation = "first_read" -> cursor
                            [] Mutation = "seal_late" -> 3
                            [] retry -> 2
                            [] OTHER -> 1
    /\ guard' = (Mac /\ (phase' = "Checking" \/
                  (phase' = "Detached" /\ Mutation # "drop_guard")))
    /\ UNCHANGED <<policy, plan, source, earlier, sent>>

\* The cursor consumes a structural notice only if newer than the final
\* comparison. Epoch 2 was seen by the retry, 3 races a quiet read, 4
\* arrives after handoff. A switch alone does not carry a window receipt.
Tail ==
    /\ phase = "Detached" /\ phase' = "Returned"
    /\ event' \in Events \ {"switch"} /\ guard' = FALSE
    /\ source' \in (IF event' \in {"quiet","blink"} THEN {"none"}
                    ELSE IF retry THEN Sources \ {"none"}
                    ELSE IF Mac /\ sample THEN Sources \ {"none","reported"}
                    ELSE Sources \ {"none","reported","race"})
    /\ LET at == CASE source' = "reported" -> 2 [] source' = "race" -> 3 [] OTHER -> 4
           same == source' \notin {"otherCaller","otherPid"} \/ Mutation = "leak_scope"
           ontime == source' # "expired" \/ Mutation = "renew_deadline"
       IN earlier' = (source' # "none" /\ at > cursor /\ same /\ ontime
                       /\ Mutation # "lose_late")
    /\ confirmed' = (confirmed \/ (earlier' /\ Mutation = "credit_late"))
    /\ UNCHANGED <<policy, plan, retry, cursor, focus, grabbed, checked, sent>>

\* A fresh preflight can encounter a blocker even if the report was
\* disabled or skipped. The camera also guards against a window switch.
NextInput ==
    /\ phase = "Returned" /\ phase' = "Done"
    /\ event' \in {event,"modal","closed","switch"}
    /\ sent' = (~(event' \in {"modal","closed"} \/ (role = "watched" /\ event' = "switch"))
                \/ Mutation = "no_guard")
    /\ UNCHANGED <<policy, plan, guard, retry, cursor, receipt, source, earlier>>
Done == phase = "Done" /\ UNCHANGED vars
Next == Dispatch \/ Check \/ Tail \/ NextInput \/ Done
Spec == Init /\ [][Next]_vars

TypeOK == /\ phase \in {"Dispatch","Checking","Detached","Returned","Done"}
          /\ report \in 0..watch /\ watch \in 0..1000 /\ event \in Events /\ source \in Sources
          /\ focus \in {"kept","lost","unknown"}
          /\ cursor \in 0..3
          /\ {sample,guard,retry,grabbed,checked,confirmed,earlier,sent} \subseteq BOOLEAN
HostDeadline == phase # "Dispatch" => watch = Deadline
DirectPreserved == phase # "Dispatch" /\ ~Mac /\ ~full /\ role \in {"direct","final"} => report = Direct
FullPreserved == phase # "Dispatch" /\ full /\ ~skip => report = Full
FastBound == phase # "Dispatch" /\ Short =>
    IF Mac THEN (role = "watched" => ~sample) ELSE report = Min(65,Direct)
QuietReturns == phase # "Dispatch" /\ Mac /\ (~full \/ skip) => report = 0
CurrentSample == phase # "Dispatch" /\ Mac /\ (role # "watched" \/ full) =>
                 sample = (~skip /\ watch > 0)
GuardHeld == guard = (Mac /\ phase \in {"Checking","Detached"})
FocusChecked == phase \in {"Detached","Returned","Done"} /\ ~Mac => checked
DeliveryBound == phase = "Returned" /\ source = "none" /\ ~Mac /\ event # "blink" =>
                 confirmed = Evidence(event,focus,grabbed)
DamageIsNotEvidence == event = "blink" => ~confirmed
LateReported == source \in {"race","late"} => earlier
ScopedReport == earlier => source \in {"race","late"}
NoLateCredit == earlier => ~confirmed
TargetGuarded == sent => event \notin {"modal","closed"} /\ (role # "watched" \/ event # "switch")
====
