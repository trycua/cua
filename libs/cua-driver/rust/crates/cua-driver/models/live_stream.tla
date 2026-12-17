\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE live_stream ----
\* One consumed view, up to two outstanding actions, two frame revisions.
\* The live_session model owns identity, pixels and the native dispatch boundary.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES phase, queue, worker, frame, warm, sentAfter, stale
vars == <<phase, queue, worker, frame, warm, sentAfter, stale>>
Init == /\ phase = "open" /\ queue = 0 /\ worker = TRUE
        /\ frame = 1 /\ warm = 0 /\ sentAfter = "" /\ stale = FALSE
Append == /\ phase = "open" /\ queue < 2
          /\ queue' = queue + 1
          /\ UNCHANGED <<phase,worker,frame,warm,sentAfter,stale>>
Finish == /\ phase = "open" /\ phase' = "draining"
          /\ UNCHANGED <<queue,worker,frame,warm,sentAfter,stale>>
Active == phase \in {"open","draining"}
Dispatch == /\ queue > 0 /\ (Active \/ Mutation = phase)
            /\ queue' = queue - 1
            /\ sentAfter' = IF Active THEN "" ELSE phase
            /\ UNCHANGED <<phase,worker,frame,warm,stale>>
Repaint == /\ Active /\ frame = 1 /\ frame' = 2
           /\ UNCHANGED <<phase,queue,worker,warm,sentAfter,stale>>
Prewarm == /\ phase = "draining" /\ queue = 0 /\ warm = 0
           /\ warm' = frame
           /\ UNCHANGED <<phase,queue,worker,frame,sentAfter,stale>>
Resume == /\ Active /\ warm # 0 /\ (warm = frame \/ Mutation = "stale")
          /\ stale' = (warm # frame) /\ warm' = 0
          /\ UNCHANGED <<phase,queue,worker,frame,sentAfter>>
Stop(reason) == /\ Active /\ phase' = reason
                /\ worker' = (Mutation = "leak")
                /\ warm' = 0
                \* Queue bytes can outlive the receiver, but must be inert.
                /\ UNCHANGED <<queue,frame,sentAfter,stale>>
Cancel == Stop("cancel")
Modal == Stop("modal")
EOF == Stop("eof")
Done == /\ ~Active /\ UNCHANGED vars
Next == Append \/ Finish \/ Dispatch \/ Repaint \/ Prewarm \/ Resume \/ Cancel \/ Modal \/ EOF \/ Done
NoLateInput == sentAfter = ""
FreshWarm == ~stale
NoLeak == Active \/ ~worker
====
