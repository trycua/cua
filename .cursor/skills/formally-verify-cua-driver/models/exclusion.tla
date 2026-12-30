\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE exclusion ----
\* One session, two surfaces, one pending operation. The user can narrow
\* the session filter. A policy file can be damaged, a lock can engage,
\* geometry can change, and an input target can be replaced while queued.
EXTENDS Naturals
CONSTANT Fault
Allowed == 1
Sensitive == 2
Windows == {Allowed, Sensitive}
Kinds == {"capture", "input", "context"}
VARIABLES phase, kind, target, requested, intact, locked, stable,
          pixels, sent, private, delivered, replayed
vars == <<phase, kind, target, requested, intact, locked, stable,
          pixels, sent, private, delivered, replayed>>

Init ==
    /\ phase = "ready" /\ kind \in Kinds /\ target \in Windows
    /\ requested \in {{Allowed}, {Sensitive}, Windows}
    /\ intact \in BOOLEAN /\ locked \in BOOLEAN /\ stable = TRUE
    /\ pixels = {} /\ sent = FALSE /\ private = FALSE /\ delivered = FALSE /\ replayed = FALSE

Admit ==
    /\ phase = "ready"
    /\ phase' = IF intact /\ ~locked /\ (kind # "input" \/ target = Allowed)
                THEN "pending" ELSE "done"
    /\ UNCHANGED <<kind, target, requested, intact, locked, stable, pixels, sent, private, delivered, replayed>>

\* A live reader may retain a permitted window frame after its original
\* checks. Nothing is delivered to a later subscriber until Replay.
Save ==
    /\ phase = "pending" /\ kind = "capture"
    /\ intact /\ ~locked /\ stable /\ target = Allowed /\ Allowed \in requested
    /\ phase' = "retained"
    /\ UNCHANGED <<kind, target, requested, intact, locked, stable,
                    pixels, sent, private, delivered, replayed>>

Change ==
    /\ phase \in {"pending", "retained"}
    /\ intact' \in BOOLEAN /\ locked' \in BOOLEAN
    /\ stable' \in BOOLEAN /\ target' \in Windows
    /\ UNCHANGED <<phase, kind, requested, pixels, sent, private, delivered, replayed>>

\* The two surfaces can overlap. An excluded surface wins even if it was
\* requested explicitly. Both native and masked frames have this projection.
Commit ==
    /\ phase = "pending" /\ phase' = "done"
    /\ LET usable == (intact \/ Fault = "policy") /\ (~locked \/ Fault = "lock")
           checked == kind # "capture" \/ stable \/ Fault = "geometry"
           accepted == usable /\ checked
           scope == IF Fault = "scope" THEN Windows ELSE requested
           excluded == IF Fault = "filter" THEN {} ELSE {Sensitive}
       IN /\ pixels' = IF accepted /\ kind = "capture" THEN scope \ excluded ELSE {}
          /\ sent' = (accepted /\ kind = "input" /\ (target = Allowed \/ Fault = "target"))
          /\ private' = (accepted /\ kind = "context" /\ (target = Allowed \/ Fault = "redact"))
          /\ delivered' = (accepted /\ kind = "capture")
    /\ UNCHANGED <<kind, target, requested, intact, locked, stable, replayed>>

Replay ==
    /\ phase = "retained" /\ phase' = "done"
    /\ replayed' = (intact /\ ~locked /\ (target = Allowed \/ Fault = "replay"))
    /\ delivered' = replayed'
    /\ pixels' = IF replayed' THEN {Allowed} ELSE {}
    /\ UNCHANGED <<kind, target, requested, intact, locked, stable, sent, private>>

Next == Admit \/ Change \/ Commit \/ Save \/ Replay \/ (phase = "done" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
PolicyIntact == (delivered \/ sent \/ private) => intact
Unlocked == (delivered \/ sent \/ private) => ~locked
GeometryBound == delivered /\ ~replayed => stable
SafeReplay == replayed => intact /\ ~locked /\ target = Allowed
ExcludedPixelsAbsent == Sensitive \notin pixels
IncludedOnly == pixels \subseteq requested
AllowedRecipient == sent => target = Allowed
PrivateContext == private => target = Allowed
====
