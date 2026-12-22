\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_watch ----
\* A transport-independent subscription. The real journal holds 128
\* structural changes. Two slots and three changes force a rollover.
\* Two authorized producers can refer to the same native window id.
EXTENDS Naturals, Sequences
CONSTANT Mutation
VARIABLES coverage, timed, log, ring, a, b, frames, anchor, hint, epoch,
          cursor, seen, phase, notified, delivered, expected
publisher == <<log, ring, a, b, frames, anchor, hint, epoch>>
reader == <<cursor, seen, phase, notified, delivered, expected>>
vars == <<coverage, timed, publisher, reader>>
seq == Len(log) + a + b
AppendBounded(r, e) == Append(IF Len(r) = 2 THEN Tail(r) ELSE r, e)
Init ==
    /\ coverage \in {{"focus"},{"focus","geometry","menu"}}
    /\ timed = FALSE
    /\ hint = 0 /\ log = <<>> /\ ring = <<>> /\ epoch = 0
    /\ a = 0 /\ b = 0 /\ frames = 0 /\ anchor = 0
    /\ cursor = 0 /\ seen = 0 /\ phase = "idle" /\ notified = FALSE
    /\ delivered = <<>> /\ expected = <<>>

\* Publishers never wait for the subscriber. Notify covers both sides
\* of the race between the final cursor check and parking the task.
Notify ==
    /\ notified' = (notified \/ (phase = "checked" /\ Mutation # "late_arm")
                             \/ (phase = "parked" /\ Mutation # "drop_wake"))
    /\ UNCHANGED <<cursor, seen, phase, delivered, expected>>
\* The latest focus or menu hint for one native id. Owners 1 and 2
\* can reuse that id. Destruction can outlive PID lookup (3). The end
\* of an identified owner's menu is 4 or 5. Another id closes at 6.
Owners == 1..2
Destroy == 3
EndOf(owner) == 3 + owner
OtherId == 6
Structure(e) ==
    /\ hint' = IF e \in Owners THEN e
               ELSE IF (e = Destroy /\ Mutation # "need_pid")
                    \/ (e \in {4,5} /\ (e = EndOf(hint) \/ Mutation = "any_end"))
                    \/ (e = OtherId /\ Mutation = "any_close")
               THEN 0 ELSE hint
    /\ Len(log) < 3
    /\ log' = Append(log, e) /\ ring' = AppendBounded(ring, e)
    /\ epoch' = epoch + 1 /\ UNCHANGED <<a,b,frames,anchor>> /\ Notify
Repaint(own) ==
    /\ IF own THEN a = 0 ELSE b = 0
    /\ a' = IF own THEN 1 ELSE a
    /\ b' = IF own THEN b ELSE 1
    /\ frames' = IF own \/ Mutation = "foreign_frame" THEN frames + 1 ELSE frames
    /\ anchor' = IF Mutation = "rebase" THEN seq + 1 ELSE anchor
    /\ epoch' = IF Mutation = "paint_epoch" THEN epoch + 1 ELSE epoch
    /\ UNCHANGED <<log, ring, hint>> /\ Notify

\* Arm before reading under the publisher's lock. If the cursor is
\* current, there is a separate step in which the task can park.
Arm ==
    /\ phase = "idle" /\ phase' = "armed" /\ notified' = FALSE
    /\ UNCHANGED <<publisher, cursor, seen, delivered, expected>>
Check ==
    /\ phase = "armed" /\ cursor = seq /\ phase' = "checked"
    /\ UNCHANGED <<publisher, cursor, seen, delivered, expected, notified>>
Park ==
    /\ phase = "checked" /\ phase' = "parked"
    /\ UNCHANGED <<publisher, cursor, seen, delivered, expected, notified>>
Wake ==
    /\ phase = "parked" /\ notified /\ phase' = "idle"
    /\ UNCHANGED <<publisher, cursor, seen, delivered, expected, notified>>
Read ==
    /\ phase = "armed" /\ cursor # seq
    /\ LET n == Len(log) - seen
           overflow == n > Len(ring)
           changes == IF overflow THEN ring ELSE SubSeq(ring, Len(ring)-n+1, Len(ring))
       IN /\ expected' = IF n > 2 THEN <<0>> ELSE SubSeq(log, seen+1, Len(log))
          /\ delivered' = IF overflow /\ Mutation # "partial" THEN <<0>>
                          ELSE IF Len(changes) = 2 /\ Mutation = "reverse"
                               THEN <<changes[2], changes[1]>> ELSE changes
    /\ cursor' = seq /\ seen' = Len(log) /\ phase' = "idle"
    /\ UNCHANGED <<publisher, notified>>
\* A parked, caught-up subscriber with exhausted producers may idle.
Done == /\ phase = "parked" /\ ~notified /\ seq = 5 /\ UNCHANGED vars
Progress == (\E e \in 1..6: Structure(e)) \/ Repaint(TRUE) \/ Repaint(FALSE)
        \/ Arm \/ Check \/ Park \/ Wake \/ Read \/ Done
Next == /\ UNCHANGED coverage
        /\ Progress
        /\ timed' = IF phase = "checked" /\ phase' = "parked"
                    THEN Mutation # "uncovered" /\ ~({"focus","geometry","menu"} \subseteq coverage)
                    ELSE timed
Spec == Init /\ [][Next]_vars

\* An uncovered geometry or menu change produces no wake. Parking
\* without a timeout is safe only if all requested classes arrive.
CoveredOrTimed == phase = "parked" /\ ~timed => {"focus","geometry","menu"} \subseteq coverage
NoLostWake == phase = "parked" /\ cursor # seq => notified
OrderedOrRefresh == delivered = expected
ScopedFrames == frames = a
StableActorAnchor == anchor = 0
OnlyStructureChangesEpoch == epoch = Len(log)
\* Replay the independent full history. A mark survives exactly when
\* every later event names the other id or the other owner.
CurrentHint ==
    /\ hint \in 0..2
    /\ \A owner \in Owners :
        (hint = owner) <=> \E i \in 1..Len(log) :
            /\ log[i] = owner
            /\ \A j \in (i+1)..Len(log) : log[j] \in {OtherId, EndOf(3-owner)}
====
