\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE live_stream ----
\* One push subscription, one view, a complete two-action pixel plan.
\* live_session owns PID, membership, bounds and the SDK dispatch boundary.
\* Two pixel revisions. Waiting for the exact anchor permits a repaint back
\* to 0 or a refusal, never an input during the wait. The final fresh check
\* and dispatch are atomic here, as in live_session. No timing assumptions.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES phase, pixels, worker, notice, sent
vars == <<phase, pixels, worker, notice, sent>>
Init == /\ phase = "ready" /\ pixels = 0 /\ worker = TRUE
        /\ notice = "" /\ sent = ""
Active == phase \in {"ready","first","second"}
\* Film::push coalesces identical samples. Viewer::notification supplies
\* display-only data. A preview cannot initiate or extend a plan.
Sample(p) == /\ Active /\ pixels' = p
             /\ notice' = IF p = pixels /\ Mutation # "spam" THEN ""
                          ELSE IF Mutation = "interrupt" THEN "interrupt"
                          ELSE IF p = pixels THEN "duplicate" ELSE "frame"
             /\ sent' = IF p # pixels /\ Mutation = "authority" THEN "preview" ELSE ""
             /\ UNCHANGED <<phase,worker>>
Begin == /\ phase = "ready" /\ phase' = "first"
         /\ notice' = "" /\ UNCHANGED <<pixels,worker,sent>>
\* Only the first mutation needs the original anchor. The second may
\* observe the first one's effects. Both still require a safe surface.
Dispatch == /\ phase = "second" \/ (phase = "first" /\ (pixels = 0 \/ Mutation = "stale"))
               \/ (phase \in {"modal","cancel","eof"} /\ Mutation = phase)
            /\ phase' = IF phase = "first" THEN "second" ELSE "done"
            /\ sent' = phase /\ notice' = "" /\ UNCHANGED <<pixels,worker>>
\* A changed window set, moved target or ended stream interrupts a ready
\* view. A modal during execution refuses the suffix without ending the host.
Interrupt == /\ phase = "ready" /\ phase' = "invalid"
             /\ notice' = IF Mutation = "miss" THEN "" ELSE "interrupt"
             /\ UNCHANGED <<pixels,worker,sent>>
Stop(reason) == /\ Active /\ phase' = reason /\ notice' = "" /\ sent' = ""
                /\ worker' = (reason = "modal" \/ Mutation = "leak")
                /\ UNCHANGED pixels
Next == (\E p \in 0..1 : Sample(p)) \/ Begin \/ Dispatch \/ Interrupt
        \/ Stop("modal") \/ Stop("cancel") \/ Stop("eof") \/ (~Active /\ UNCHANGED vars)
NoLateInput == sent \notin {"cancel","eof","modal"}
FreshAnchor == sent = "first" => pixels = 0
NoLeak == phase \in {"cancel","eof"} => ~worker
DisplayOnly == sent # "preview"
ChangedOnly == notice # "duplicate"
StructuralOnly == (notice = "interrupt") <=> (phase = "invalid")
====
