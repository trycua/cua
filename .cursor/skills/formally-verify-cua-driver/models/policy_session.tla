\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE policy_session ----
EXTENDS Naturals
CONSTANT Fault
\* One operation and target, two independent socket owners. Each can have a
\* prompt and a dispatched call in flight concurrently. Generations are
\* abstracted to equality with the pending prompt's two snapshots. Once
\* invalidated they never compare equal again, even after an A-B-A change.
Clients == {1, 2}
Allow == 0
Ask == 1
Deny == 2
Decisions == Allow..Deny
Missing == 3
Malformed == 4
Empty == 5
Invalid == {Missing, Malformed, Empty}
Decode(x) == IF x \in Decisions THEN x ELSE IF Fault = "default" THEN Allow ELSE Deny
Max(a,b) == IF a > b THEN a ELSE b

VARIABLES managed, user, client, phase, pending, busy, grants, error
vars == <<managed, user, client, phase, pending, busy, grants, error>>
Verdict(i) == Max(IF Fault = "managed" THEN Allow ELSE managed,
                  Max(IF Fault = "user" THEN Allow ELSE user,
                      IF Fault = "client" THEN Allow ELSE client[i]))
Open(i) == phase[i] = "open"
Init == /\ managed \in Decisions /\ user = Allow
        /\ client = [i \in Clients |-> Deny]
        /\ phase = [i \in Clients |-> "open"]
        /\ pending = [i \in Clients |-> "none"]
        /\ busy = {} /\ grants = {} /\ error = "none"

\* A change, including replacement with identical rules, revokes old consent.
Stale(p, cause) == IF p = "current" THEN cause ELSE p
SetPolicy(i, x) ==
    /\ Open(i)
    /\ client' = [client EXCEPT ![i] = Decode(x)]
    /\ pending' = [pending EXCEPT ![i] = Stale(@, "policy")]
    /\ grants' = IF Fault = "keep_policy" THEN grants ELSE grants \ {i}
    /\ error' = IF x \in Invalid /\ client'[i] # Deny THEN "default"
                ELSE IF i \in grants' THEN "wipe" ELSE error
    /\ UNCHANGED <<managed, user, phase, busy>>
Disk(x) ==
    /\ user' = Decode(x)
    /\ pending' = [i \in Clients |-> Stale(pending[i], "disk")]
    /\ grants' = IF Fault = "keep_floor" THEN grants ELSE {}
    /\ error' = IF x \in Invalid /\ user' # Deny THEN "default"
                ELSE IF grants' # {} THEN "wipe" ELSE error
    /\ UNCHANGED <<managed, client, phase, busy>>

Evaluate(i) ==
    /\ Open(i)
    /\ error' = IF Verdict(i) # Max(managed, Max(user, client[i])) THEN "ceiling" ELSE error
    /\ UNCHANGED <<managed, user, client, phase, pending, busy, grants>>
Prompt(i) ==
    /\ Open(i) /\ Verdict(i) = Ask /\ i \notin grants /\ pending[i] = "none"
    /\ pending' = [pending EXCEPT ![i] = "current"]
    /\ UNCHANGED <<managed, user, client, phase, busy, grants, error>>
\* Consume a one-shot reply on this very call. A reusable grant can be
\* published only at the same admission point. No lock spans the UI wait.
Reply(i, answer) ==
    LET ok == (Open(i) \/ Fault = "closed")
              /\ (pending[i] = "current" \/ pending[i] = Fault)
              /\ Verdict(i) # Deny
        send == answer # "deny" /\ ok
        cache == answer = "for" /\ (ok \/ Fault = "early_cache")
    IN /\ pending[i] # "none" /\ i \notin busy
       /\ pending' = [pending EXCEPT ![i] = "none"]
       /\ busy' = IF send THEN busy \cup {i} ELSE busy
       /\ grants' = IF cache THEN grants \cup {i} ELSE grants
       /\ error' = IF (send \/ cache) /\ (~Open(i) \/ pending[i] # "current" \/ Verdict(i) = Deny)
                   THEN "stale" ELSE error
       /\ UNCHANGED <<managed, user, client, phase>>
Call(i) ==
    /\ Open(i) /\ i \notin busy
    /\ Verdict(i) = Allow \/ (Verdict(i) = Ask /\
          (i \in grants \/ (Fault = "shared" /\ grants # {})))
    /\ busy' = busy \cup {i}
    /\ error' = IF Verdict(i) = Ask /\ i \notin grants THEN "other" ELSE error
    /\ UNCHANGED <<managed, user, client, phase, pending, grants>>
Finish(i) ==
    /\ i \in busy /\ busy' = busy \ {i}
    /\ UNCHANGED <<managed, user, client, phase, pending, grants, error>>
ExpireGrant(i) ==
    /\ i \in grants /\ grants' = IF Fault = "grant_ttl" THEN grants ELSE grants \ {i}
    /\ error' = IF i \in grants' THEN "wipe" ELSE error
    /\ UNCHANGED <<managed, user, client, phase, pending, busy>>
Close(i, why) ==
    /\ Open(i) /\ phase' = [phase EXCEPT ![i] = "ending"]
    /\ grants' = IF Fault = why THEN grants ELSE grants \ {i}
    /\ UNCHANGED <<managed, user, client, pending, busy, error>>
Drain(i) ==
    /\ phase[i] = "ending" /\ (Fault = "drain" \/ (i \notin busy /\ pending[i] = "none"))
    /\ phase' = [phase EXCEPT ![i] = "ended"]
    /\ UNCHANGED <<managed, user, client, pending, busy, grants, error>>

Next == (\E x \in Decisions \cup Invalid : Disk(x))
        \/ (\E i \in Clients :
             (\E x \in Decisions \cup Invalid : SetPolicy(i, x))
             \/ Evaluate(i) \/ Prompt(i) \/ (\E a \in {"once","for","deny"} : Reply(i, a))
             \/ Call(i) \/ Finish(i) \/ ExpireGrant(i) \/ Drain(i)
             \/ (\E why \in {"stop","eof","ttl"} : Close(i, why)))
Spec == Init /\ [][Next]_vars
Monotone == error # "ceiling"
FailClosed == error # "default"
Fresh == error # "stale"
Wiped == error # "wipe" /\ (\A i \in grants : Open(i))
Isolated == error # "other"
Drained == \A i \in Clients : phase[i] = "ended" => (i \notin busy /\ pending[i] = "none")
====
