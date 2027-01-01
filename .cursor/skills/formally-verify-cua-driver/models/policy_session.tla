\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE policy_session ----
EXTENDS Naturals
CONSTANT Fault
\* Two clients, one exact operation (including target and delivery), one
\* outstanding prompt. Each document reduces to its first matching rule.
\* The admin file and launch manifest are fixed for the runtime's lifetime.
\* Fault "launch" drops just the approved manifest from admission.
\* 0 Allow, 1 Ask, 2 Deny, 3 no match. Revisions need only equality with
\* the pending request, even across repeated writes of the same policy.
Clients == {1,2}
Resolve(r) == IF r # 3 THEN r ELSE IF Fault = "fallthrough" THEN 0 ELSE 2
Max(a,b) == IF a > b THEN a ELSE b
VARIABLES managed, floor, policy, open, grants, ask, stale, bad
vars == <<managed, floor, policy, open, grants, ask, stale, bad>>
Init == /\ managed \in [admin: 0..3, launch: 0..3] /\ floor \in 0..3
        /\ policy = [c \in Clients |-> 1] /\ open = Clients
        /\ grants = {} /\ ask = 0 /\ stale = FALSE /\ bad = "none"

Request(c) ==
    LET rule == Resolve(policy[c])
        admin == Resolve(managed.admin)
        launch == Resolve(managed.launch)
        fixed == IF Fault = "launch" THEN admin ELSE Max(admin, launch)
        decision == IF Fault = "override" THEN rule ELSE Max(fixed, Max(Resolve(floor),rule))
        cached == c \in grants \/ (Fault = "shared" /\ grants # {})
    IN /\ c \in open /\ ask = 0
       /\ ask' = IF decision = 1 /\ ~cached THEN c ELSE 0
       /\ bad' = CASE 3 \in {managed.admin,managed.launch,floor,policy[c]} /\ decision # 2 -> "miss"
                   [] decision < admin \/ decision < launch
                      \/ decision < Resolve(floor) \/ decision < rule -> "override"
                   [] decision = 1 /\ cached /\ c \notin grants -> "shared"
                   [] OTHER -> "none"
       /\ UNCHANGED <<managed, floor, policy, open, grants, stale>>

\* Validate the revision, execute and (for a timed reply) remember it as
\* one admission. A late reply must neither execute nor create a grant.
Reply(cache) ==
    LET admit == ~stale \/ Fault = "late"
    IN /\ ask # 0 /\ ask' = 0 /\ stale' = FALSE
       /\ grants' = IF admit /\ cache THEN grants \cup {ask} ELSE grants
       /\ bad' = IF admit /\ stale THEN "late" ELSE "none"
       /\ UNCHANGED <<managed, floor, policy, open>>

\* EOF, expiry and explicit end share the terminal transition.
Change(c,ending) ==
    /\ c \in open
    /\ \E next \in 0..3 : policy' = [policy EXCEPT ![c] = next]
    /\ open' = IF ending THEN open \ {c} ELSE open
    /\ grants' = IF Fault = (IF ending THEN "eof" ELSE "replace")
                 THEN grants ELSE grants \ {c}
    /\ stale' = (stale \/ ask = c)
    /\ bad' = IF c \in grants' THEN (IF ending THEN "eof" ELSE "replace") ELSE "none"
    /\ UNCHANGED <<managed, floor, ask>>

Reload == /\ floor' \in 0..3 /\ grants' = {} /\ stale' = (stale \/ ask # 0)
          /\ UNCHANGED <<managed, policy, open, ask, bad>>
Next == Reload \/ Reply(TRUE) \/ Reply(FALSE)
        \/ (\E c \in Clients : Request(c) \/ Change(c,FALSE) \/ Change(c,TRUE))
Spec == Init /\ [][Next]_vars
Monotone == bad # "override"
FailClosed == bad # "miss"
CurrentAsk == bad # "late"
ReplaceClears == bad # "replace"
EndClears == bad # "eof" /\ grants \subseteq open
Isolated == bad # "shared"
====
