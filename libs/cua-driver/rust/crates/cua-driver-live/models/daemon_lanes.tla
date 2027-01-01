\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE daemon_lanes ----
\* One local connection. A long action (1) and a probe (2) can overlap.
\* Receipt order is emission order, not a wait for earlier commands.
\* Two slots, three frames (one wrap), two atomic words per frame.
EXTENDS Naturals, FiniteSets
CONSTANT Mutation
VARIABLES phase, peer, handles, pending, finished, stopped, events, serial,
          seq, writing, generation, left, right, reading, want, a, b, torn
life == <<phase,peer,handles>>
control == <<pending,finished,stopped,events,serial>>
producer == <<seq,writing,generation,left,right>>
consumer == <<reading,want,a,b,torn>>
vars == <<life,control,producer,consumer>>
Open == phase = "open"
Slot(n) == ((n - 1) % 2) + 1
Empty == [s \in 1..2 |-> 0]
Init == /\ phase = "hello" /\ peer \in BOOLEAN /\ handles = {}
        /\ pending = {} /\ finished = {} /\ stopped = FALSE
        /\ events = 0 /\ serial = 0
        /\ seq = 0 /\ writing = 0
        /\ generation = Empty /\ left = Empty /\ right = Empty
        /\ reading = 0 /\ want = 0 /\ a = 0 /\ b = 0 /\ torn = FALSE

Hello == /\ phase = "hello"
         /\ phase' = IF peer \/ Mutation = "skip_auth" THEN "open" ELSE "closed"
         /\ handles' = IF phase' = "open" THEN {"writer","reader"} ELSE {}
         /\ UNCHANGED <<peer,control,producer,consumer>>

\* Disconnect, client death or daemon death closes that endpoint's handles.
\* The survivor observes EOF / a failed write and reaps the whole session.
Lose(who) == /\ Open /\ phase' = "lost"
             /\ handles' = handles \ {who}
             /\ UNCHANGED <<peer,control,producer,consumer>>
Reap == /\ phase = "lost"
        /\ Mutation # "stuck" \/ pending = {}
        /\ phase' = "closed"
        /\ handles' = IF Mutation = "leak" THEN handles ELSE {}
        /\ pending' = IF Mutation = "keep_call" THEN pending \ {2} ELSE {}
        /\ writing' = 0 /\ reading' = 0
        /\ UNCHANGED <<peer,finished,stopped,events,serial,seq,generation,
                       left,right,want,a,b,torn>>

\* Only a terminal receipt retires an id. One writer numbers all output,
\* including a focus or popup notification interleaved with a reply.
Admit(i) == /\ Open /\ i \notin pending \cup finished /\ ~(i = 1 /\ stopped)
            /\ pending' = pending \cup {i}
            /\ UNCHANGED <<life,finished,stopped,events,serial,producer,consumer>>
Reply(i) == /\ Open /\ i \in pending
            /\ i # 2 \/ Mutation # "fifo" \/ 1 \notin pending
            /\ pending' = pending \ {i} /\ finished' = finished \cup {i}
            /\ serial' = serial + 1
            /\ UNCHANGED <<life,stopped,events,producer,consumer>>
Push == /\ Open /\ events < 2 /\ events' = events + 1
        /\ serial' = IF Mutation = "reorder" THEN serial ELSE serial + 1
        /\ UNCHANGED <<life,pending,finished,stopped,producer,consumer>>
\* Linearization point is receipt of a decoded Stop or matching cancel.
\* No output IO, frame codec, slow action or reader lease on this path.
Interrupt == /\ Open /\ 1 \in pending /\ ~stopped
             /\ Mutation # "queue_stop" \/ (writing = 0 /\ reading = 0)
             /\ stopped' = TRUE /\ serial' = serial + 1
             /\ pending' = IF Mutation = "late" THEN pending ELSE pending \ {1}
             /\ UNCHANGED <<life,finished,events,producer,consumer>>

\* Generation 0 means unpublished / being overwritten. The producer
\* never reuses a published (nonzero) generation.
NextSlot == IF Mutation = "wrong_slot" /\ seq = 2 THEN 2 ELSE Slot(seq + 1)
Begin == /\ Open /\ seq < 3 /\ writing = 0
         /\ Mutation # "wait_reader" \/ reading = 0 \/ Slot(want) # NextSlot
         /\ generation' = [generation EXCEPT ![NextSlot] = 0]
         /\ writing' = 1
         /\ UNCHANGED <<life,control,seq,left,right,consumer>>
First == /\ Open /\ writing = 1 /\ writing' = 2
         /\ left' = [left EXCEPT ![NextSlot] = seq + 1]
         /\ UNCHANGED <<life,control,seq,generation,right,consumer>>
Second == /\ Open /\ writing = 2 /\ writing' = 3
          /\ right' = [right EXCEPT ![NextSlot] = seq + 1]
          /\ UNCHANGED <<life,control,seq,generation,left,consumer>>
Publish == /\ Open /\ writing = 3 /\ writing' = 0 /\ seq' = seq + 1
           /\ generation' = [generation EXCEPT ![NextSlot] = seq + 1]
           /\ UNCHANGED <<life,control,left,right,consumer>>
Produce == Begin \/ First \/ Second \/ Publish

\* A queued descriptor can outlive its slot. Copy privately, never expose
\* a slice into the ring. Only the final generation check commits the copy.
Pick(n) == /\ Open /\ reading = 0 /\ generation[Slot(n)] = n
           /\ reading' = 1 /\ want' = n
           /\ UNCHANGED <<life,control,producer,a,b,torn>>
ReadFirst == /\ Open /\ reading = 1 /\ reading' = 2
             /\ a' = left[Slot(want)]
             /\ UNCHANGED <<life,control,producer,want,b,torn>>
ReadSecond == /\ Open /\ reading = 2 /\ reading' = 3
              /\ b' = right[Slot(want)]
              /\ UNCHANGED <<life,control,producer,want,a,torn>>
Validate == /\ Open /\ reading = 3 /\ reading' = 0
            /\ torn' = (generation[Slot(want)] = want \/ Mutation = "no_recheck")
                      /\ (a # want \/ b # want)
            /\ want' = 0 /\ a' = 0 /\ b' = 0
            /\ UNCHANGED <<life,control,producer>>
Consume == (\E n \in 1..seq : Pick(n)) \/ ReadFirst \/ ReadSecond \/ Validate

Done == phase = "closed" /\ UNCHANGED vars
Stall == Mutation = "stuck" /\ phase = "lost" /\ UNCHANGED vars
Next == Hello \/ Lose("reader") \/ Lose("writer") \/ Reap \/ Done \/ Stall
        \/ (\E i \in 1..2 : Admit(i) \/ Reply(i)) \/ Interrupt \/ Push
        \/ Produce \/ Consume
Spec == Init /\ [][Next]_vars /\ WF_vars(Reap) /\ WF_vars(Produce)
        /\ WF_vars(Reply(1)) /\ WF_vars(Reply(2))
Authenticated == ~peer => ~Open /\ handles = {}
Clean == phase = "closed" => handles = {} /\ pending = {} /\ writing = 0 /\ reading = 0
Ordered == serial = Cardinality(finished) + events + (IF stopped THEN 1 ELSE 0)
StopReady == Open /\ 1 \in pending /\ ~stopped => ENABLED Interrupt
Independent == Open /\ 2 \in pending => ENABLED Reply(2)
NoLateReceipt == stopped => 1 \notin pending \cup finished
WriterReady == Open /\ seq < 3 => ENABLED Produce
DropOldest == Open => \A n \in 1..seq :
    (n + 2 > seq /\ ~(writing # 0 /\ Slot(n) = Slot(seq + 1))) =>
    generation[Slot(n)] = n
Coherent == ~torn
\* Allow arbitrary finite delays. Liveness assumes the surviving task
\* runs and a dispatched operation eventually returns or is cancelled.
Progress == /\ (phase = "lost" ~> phase = "closed")
            /\ ((Open /\ seq < 3) ~> (~Open \/ seq = 3))
            /\ (\A i \in 1..2 : (i \in pending ~> i \notin pending))
====
