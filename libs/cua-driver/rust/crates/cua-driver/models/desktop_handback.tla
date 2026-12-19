\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_handback ----
\* A borrowed target can map a transient just AFTER a verified handback.
\* No authority to send input survives the handback. A single correction
\* is possible only while the original prior is still safe. Start at the
\* native readback. A feeder can race the return of the cleanup callback.
EXTENDS Naturals, Sequences
CONSTANT Mutation
VARIABLES phase, confirmed, history, age, held, current, user, safe, attempts, fault
vars == <<phase, confirmed, history, age, held, current, user, safe, attempts, fault>>
Observe == phase \in {"Returning","Watching"}
Init ==
    /\ phase = "Returning" /\ confirmed \in BOOLEAN /\ age = 0
    /\ history = <<>> /\ held = TRUE /\ current = "prior"
    /\ user = FALSE /\ safe = TRUE /\ attempts = 0 /\ fault = ""
Focus == {"dialog","sibling","target","other","successor","gap"}
\* Only the first selection after the prior matters. A foreground notice
\* naming a sibling can request a read, never supply proof of a modal.
Disposition(h) ==
    IF Len(h) = 0 THEN "Watching"
    ELSE IF h[1] \in {"dialog","sibling"} THEN "Claimed"
    ELSE IF Mutation = "follow" THEN "Watching" ELSE "Done"
Arm ==
    /\ phase = "Returning"
    /\ LET p == CASE ~confirmed /\ Mutation # "unconfirmed" -> "Done"
                  [] age = 1 -> "Done"
                  [] Mutation = "miss_race" -> "Watching"
                  [] OTHER -> Disposition(history)
       IN /\ phase' = p
          /\ held' = (p = "Claimed" \/ (p = "Watching" /\ Mutation = "pin"))
    /\ UNCHANGED <<confirmed, history, age, current, user, safe, attempts, fault>>
Feed(f) ==
    /\ Observe /\ Len(history) < 2
    /\ history' = Append(history,f) /\ current' = f
    /\ phase' = IF phase = "Returning" THEN phase ELSE Disposition(<<f>>)
    /\ held' = (phase' \in {"Returning","Claimed"})
    /\ UNCHANGED <<confirmed, age, user, safe, attempts, fault>>
Expire ==
    /\ Observe /\ age = 0 /\ age' = 1
    /\ phase' = IF phase = "Returning" \/ Mutation = "extend" THEN phase ELSE "Done"
    /\ held' = (phase = "Returning")
    /\ UNCHANGED <<confirmed, history, current, user, safe, attempts, fault>>
\* User activity, a blocked prior, a menu or a change of the selected
\* window can race the callback after it claims the lane.
Recheck(f) ==
    /\ phase = "Claimed"
    /\ user' = (user \/ f = "user")
    /\ safe' = (safe /\ f # "unsafe")
    /\ current' = IF f = "switch" THEN "other" ELSE current
    /\ UNCHANGED <<phase, confirmed, history, age, held, attempts, fault>>
Correct ==
    /\ phase = "Claimed"
    /\ LET modal == current = "dialog" /\ history[1] = "dialog"
           ok == (modal \/ Mutation = "any_sibling")
                 /\ (~user \/ Mutation = "override")
                 /\ (safe \/ Mutation = "unsafe")
       IN /\ attempts' = IF ok /\ Mutation # "miss_modal" THEN attempts + 1 ELSE attempts
          /\ fault' = IF ~ok THEN fault ELSE
                       CASE ~modal -> "identity"
                         [] user -> "user"
                         [] ~safe -> "unsafe"
                         [] OTHER -> fault
          /\ phase' = IF Mutation = "repeat" /\ ok /\ attempts = 0 THEN "Claimed" ELSE "Done"
          /\ held' = (phase' = "Claimed")
    /\ UNCHANGED <<confirmed, history, age, current, user, safe>>
Done == phase = "Done" /\ UNCHANGED vars
Next == Arm \/ Expire \/ (\E f \in Focus: Feed(f))
        \/ (\E f \in {"user","unsafe","switch"}: Recheck(f)) \/ Correct \/ Done
Spec == Init /\ [][Next]_vars
ConfirmedFirst == phase \in {"Watching","Claimed"} => confirmed
ReplayedOrRetired == phase = "Watching" => Len(history) = 0
PassiveDoesNotHold == phase = "Watching" => ~held
AbsoluteExpiry == phase = "Watching" => age = 0
OnlyOwnedModal == fault # "identity"
NeverOverrideUser == fault # "user"
PriorSafe == fault # "unsafe"
AtMostOnce == attempts <= 1
PromptModal == (phase = "Done" /\ confirmed /\ age = 0 /\ Len(history) > 0
               /\ history[1] = "dialog" /\ current = "dialog" /\ ~user /\ safe)
               => attempts > 0
====
