\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE launch_hints ----
\* One temporary BELOW request in input/focus_guard/events/startup.rs.
\* Each XID is independent. A launch can end before the feeder finishes
\* its ownership read, between a toolkit clear and its notification, or
\* before the WM publishes the client. Model the decision to send a hint
\* or withdraw it, not X11 delivery, scheduling or WM compliance.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES eligible, live, phase, pending, below, writes, sampledClear
vars == <<eligible, live, phase, pending, below, writes, sampledClear>>

Init == /\ eligible \in BOOLEAN /\ live = TRUE /\ phase = "new"
        /\ pending = FALSE /\ below = FALSE /\ writes = 0 /\ sampledClear = FALSE

\* eligible combines XRes ownership, unmapped, unset properties and WM
\* support. Check that the PID is still registered after the X reads.
Created ==
    /\ phase = "new" /\ phase' = "created"
    /\ pending' = (eligible /\ (live \/ Mutation = "stale"))
    /\ below' = pending' /\ writes' = IF pending' THEN 1 ELSE 0
    /\ UNCHANGED <<eligible, live, sampledClear>>

ToolkitClears ==
    /\ below /\ below' = FALSE
    /\ UNCHANGED <<eligible, live, phase, pending, writes, sampledClear>>

\* The WM may read the property before the feeder sees the clear.
Sample ==
    /\ pending /\ ~below /\ ~sampledClear /\ sampledClear' = TRUE
    /\ UNCHANGED <<eligible, live, phase, pending, below, writes>>

Notify ==
    /\ pending /\ ~below /\ (writes = 1 \/ Mutation = "repeat")
    /\ below' = TRUE /\ writes' = writes + 1
    /\ UNCHANGED <<eligible, live, phase, pending, sampledClear>>

\* A reparent or client list addition consumes the entry. If the WM
\* sampled the clear, REMOVE without the matching ADD can be a no-op.
Managed ==
    /\ phase = "created" /\ phase' = "done"
    /\ pending' = FALSE /\ below' = (below /\ sampledClear /\ Mutation = "unpaired")
    /\ UNCHANGED <<eligible, live, writes, sampledClear>>

Drop ==
    /\ live /\ live' = FALSE /\ pending' = FALSE
    /\ below' = (below /\ Mutation = "leak")
    /\ UNCHANGED <<eligible, phase, writes, sampledClear>>

Next == Created \/ ToolkitClears \/ Sample \/ Notify \/ Managed \/ Drop
        \/ (~live /\ phase = "done" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
Scoped == pending => (live /\ eligible /\ phase = "created")
Withdrawn == below => pending
OneRetry == writes <= 2
====
