\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_capture ----
\* coordinate_space::Frames and capture_registry::CaptureRegistry
\* Two sessions, a default desktop and one named monitor. A numbered frame
\* represents its origin and native extent. Zero represents disconnection.
\* Check bounded histories of reads and unbounded interleavings of actions.
EXTENDS Naturals, Sequences
CONSTANTS MaxReads, PerDisplay, CheckTarget, CheckFrame, OneUse
Sessions == 1..2
Displays == 1..2
VARIABLES captures, latest, secondary, spent, wrongTarget, stale, duplicate
vars == <<captures, latest, secondary, spent, wrongTarget, stale, duplicate>>
Frame(d) == IF d = 1 THEN 1 ELSE secondary
Ids == 1..Len(captures)
Init ==
    /\ captures = <<>> /\ latest = [s \in Sessions |-> [d \in Displays |-> 0]]
    /\ secondary = 1 /\ spent = {}
    /\ wrongTarget = FALSE /\ stale = FALSE /\ duplicate = FALSE

\* A successful actionable read publishes one frame. Metadata and previews
\* leave both stores unchanged. An older capture id remains independently usable.
Read(s,d) ==
    /\ Len(captures) < MaxReads /\ Frame(d) # 0
    /\ captures' = Append(captures, [session |-> s, display |-> d, frame |-> Frame(d)])
    /\ latest' = [latest EXCEPT ![s] =
            IF PerDisplay THEN [@ EXCEPT ![d] = Len(captures) + 1]
            ELSE [other \in Displays |-> Len(captures) + 1]]
    /\ UNCHANGED <<secondary, spent, wrongTarget, stale, duplicate>>

\* Reconfigure or disconnect the named monitor while either session holds ids.
Change ==
    /\ secondary' \in 0..2
    /\ UNCHANGED <<captures, latest, spent, wrongTarget, stale, duplicate>>

\* A rejected id is not consumed. An implicit action uses the latest frame
\* regardless of whether the associated one-shot id has already been spent.
Act(s,d,id,explicit) ==
    /\ id \in Ids
    /\ LET c == captures[id]
           target == c.session = s /\ c.display = d
           current == c.frame = Frame(d)
           admitted == c.session = s /\ (~CheckTarget \/ c.display = d)
                       /\ (~CheckFrame \/ current) /\ (~explicit \/ ~OneUse \/ id \notin spent)
       IN /\ spent' = IF explicit /\ admitted THEN spent \cup {id} ELSE spent
          /\ wrongTarget' = (admitted /\ ~target)
          /\ stale' = (admitted /\ ~current)
          /\ duplicate' = (explicit /\ admitted /\ id \in spent)
    /\ UNCHANGED <<captures, latest, secondary>>

Next == \/ Change
        \/ \E s \in Sessions, d \in Displays :
           \/ Read(s,d)
           \/ Act(s,d,latest[s][d],FALSE)
           \/ \E id \in Ids : Act(s,d,id,TRUE)
Spec == Init /\ [][Next]_vars

\* Check the frame map against the authoritative, ordered read history.
Isolated == \A s \in Sessions, d \in Displays :
    LET reads == {i \in Ids : captures[i].session = s /\ captures[i].display = d}
        id == latest[s][d]
    IN IF reads = {} THEN id = 0 ELSE id \in reads /\ \A i \in reads : i <= id
BoundTarget == ~wrongTarget
LiveFrame == ~stale
OneShot == ~duplicate
====
