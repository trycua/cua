\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE live_capture ----
\* Refines the fresh capture in live_session. One publisher, one actor
\* and an independent viewer. Two actor requests can straddle an in-flight
\* read, and two compositor notifications can race it. A timeout is another
\* opportunity to sample, never evidence. Native pixels, permission checks
\* and input are covered by live_stream and live_session.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES request, actor, viewer, busy, issued, sample, frame, proof,
          paint, seen, pending, extra, closed
vars == <<request, actor, viewer, busy, issued, sample, frame, proof,
          paint, seen, pending, extra, closed>>
worker == <<busy, issued, sample, frame, proof, extra>>
repaints == <<paint, seen, pending>>
Init == /\ request = 0 /\ actor = "idle" /\ viewer = FALSE
        /\ busy = FALSE /\ issued = 0 /\ sample = 0 /\ frame = FALSE
        /\ proof = <<0,0>> /\ paint = 0 /\ seen = 0 /\ pending = FALSE
        /\ extra = FALSE /\ closed = FALSE
Ask == /\ actor = "idle" /\ request < 2 /\ request' = request + 1
       /\ actor' \in {"once","follow"} /\ UNCHANGED <<viewer,worker,repaints>>
Cancel == /\ actor # "idle" /\ actor' = "idle"
          /\ UNCHANGED <<request,viewer,worker,repaints>>
View == /\ viewer' = ~viewer /\ UNCHANGED <<request,actor,worker,repaints>>
Pulse == /\ paint < 2 /\ paint' = paint + 1 /\ pending' = TRUE
         /\ UNCHANGED <<request,actor,viewer,worker,seen>>
\* next_read consumes all signals known before issuing the single SDK read.
\* A new request always qualifies, including at the same clock tick.
Demand == viewer \/ actor = "follow" \/ (actor = "once" /\ issued # request)
Start == /\ ~busy /\ (Demand \/ (actor = "once" /\ Mutation = "chase"))
         /\ busy' = TRUE /\ issued' = request /\ extra' = ~Demand
         /\ seen' = paint /\ pending' = FALSE
         /\ UNCHANGED <<request,actor,viewer,sample,frame,proof,paint>>
\* The read can fail. A notification during the read remains pending.
Finish == /\ busy /\ busy' = FALSE /\ sample' = issued /\ frame' \in BOOLEAN
          /\ pending' = (pending /\ Mutation # "lose")
          /\ UNCHANGED <<request,actor,viewer,issued,proof,paint,seen,extra>>
\* Only the caller may extend demand for a caret or exact-anchor wait.
Check == /\ actor = "once" /\ frame /\ (sample = request \/ Mutation = "cache")
         /\ proof' = <<request,sample>> /\ actor' \in {"idle","follow"}
         /\ UNCHANGED <<request,viewer,busy,issued,sample,frame,repaints,extra>>
Expire == /\ ~closed /\ closed' = TRUE /\ busy' = FALSE /\ frame' = FALSE
          /\ actor' = "idle" /\ UNCHANGED <<request,viewer,issued,sample,proof,repaints,extra>>
Next == \/ ~closed /\ UNCHANGED closed
                   /\ (Ask \/ Cancel \/ View \/ Pulse \/ Start \/ Finish \/ Check)
        \/ Expire \/ (closed /\ UNCHANGED vars)
FreshCheck == proof[1] = proof[2]
PaintPending == pending = (paint > seen)
DemandOnly == ~extra
Expired == closed => ~busy /\ ~frame
====
