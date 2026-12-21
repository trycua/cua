\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE live_select ----
\* Which process `computer` acts on. `cua-driver mcp --pid` binds it at
\* startup. On the desktop surface `apps({"select":PID})` binds it
\* (Live::bind in src/live/mod.rs, apps.rs). Target in src/live/target.rs
\* pins the process identity, and the in-flight Stop and cancellation are in
\* src/live/transport.rs.
\*
\* live_session owns the checks inside a plan on one process: structure,
\* anchor, surface and single use. live_stream owns the push stream. Here a
\* PID's holder can exit and be replaced, a view belongs to the process that
\* was selected when it was minted, and the client may send a plan composed
\* on any view it has seen. A check and the input after it are atomic, as in
\* live_session.
\*
\* Check with EveryState or TLC (deadlock checking stays on):
\*   everystate -config live_select.cfg live_select.tla
\*   everystate -config live_select_scoped.cfg live_select.tla
\*     the rules in src/live: every invariant holds
\*   everystate -config live_select_<control>.cfg live_select.tla
\*     each control drops one rule, and the invariant it keeps fails
EXTENDS Naturals
CONSTANTS Pids,     \* PIDs with visible windows
          K,        \* inputs in one plan
          Views,    \* views the client observes
          Reuses,   \* times the desktop gives an exited process's PID to another
          Scoped,   \* cua-driver mcp --pid
          Bound,    \* the --pid process
          Mutation  \* "none", or the one rule of the code that is dropped
ASSUME Bound \in Pids /\ K \in 1..3 /\ Views \in 1..4
ASSUME Mutation \in {"none", "keep_view", "reset_ids", "keep_preview",
                     "no_recheck", "scoped_select", "cancel_continues"}

None == [pid |-> 0, gen |-> 0]
NoView == [id |-> 0, proc |-> None]

VARIABLES holder,    \* holder[p]: generation of the process now holding PID p
          target,    \* the selected process [pid, gen], or None
          phase,     \* "Stopped" (nothing usable), "Idle", "Ready", "Executing" or "Ended"
          view,      \* [id, proc] of the current view, or NoView
          next,      \* the next view id
          seen,      \* <<id, process>> of every view the client has seen
          plan,      \* the <<id, process>> the running plan was composed on
          preview,   \* the process of the published preview frame, or None
          sent,      \* inputs the running plan dispatched
          cancelled, \* the running plan's call was stopped or cancelled
          reuses,
          bad        \* rules a dispatched input broke
vars == <<holder, target, phase, view, next, seen, plan, preview, sent, cancelled, reuses, bad>>

Proc(p) == [pid |-> p, gen |-> holder[p]]
\* Target::verify: the selected process still holds its PID.
Usable == target # None /\ holder[target.pid] = target.gen

Init == /\ holder = [p \in Pids |-> 1]
        /\ target = IF Scoped THEN [pid |-> Bound, gen |-> 1] ELSE None
        \* A desktop session starts with nothing selected.
        /\ phase = IF Scoped THEN "Idle" ELSE "Stopped"
        /\ view = NoView /\ next = 1 /\ seen = {} /\ plan = <<0, None>>
        /\ preview = None /\ sent = 0 /\ cancelled = FALSE /\ reuses = 0 /\ bad = {}

\* ---- the desktop ----
\* The process holding PID p exits and an unrelated one receives the PID.
Reuse(p) == /\ reuses < Reuses /\ reuses' = reuses + 1
            /\ holder' = [holder EXCEPT ![p] = @ + 1]
            /\ UNCHANGED <<target, phase, view, next, seen, plan, preview, sent, cancelled, bad>>

\* ---- the layer ----
\* Live::stop: no view, no watch, no preview.
Stop(to) == /\ phase' = to /\ view' = NoView /\ preview' = None /\ sent' = 0

\* apps({"select":p}): only between calls (a running call answers busy), and
\* never with --pid. Target::select pins the PID's current holder, and
\* Live::bind stops the old app's view, watch and preview.
Select(p) ==
    /\ ~Scoped \/ Mutation = "scoped_select"
    /\ phase \notin {"Executing", "Ended"}
    /\ target' = Proc(p)
    /\ IF Mutation = "keep_view"
       THEN /\ phase' = IF phase = "Stopped" THEN "Idle" ELSE phase
            /\ UNCHANGED <<view, preview, sent>>
       ELSE /\ phase' = "Idle" /\ view' = NoView /\ sent' = 0
            /\ preview' = IF Mutation = "keep_preview" THEN preview ELSE None
    \* View ids never restart, so no earlier plan names a later view.
    /\ next' = IF Mutation = "reset_ids" THEN 1 ELSE next
    /\ UNCHANGED <<holder, seen, plan, cancelled, reuses, bad>>

\* computer({}): verify the target, then mint a view of its window. A lost
\* target stops the session's use of it (with --pid for good).
Observe ==
    /\ phase \in {"Idle", "Ready"} /\ next <= Views
    /\ IF ~Usable
       THEN Stop("Stopped") /\ UNCHANGED <<next, seen>>
       ELSE /\ phase' = "Ready" /\ sent' = 0
            /\ view' = [id |-> next, proc |-> Proc(target.pid)]
            /\ seen' = seen \cup {<<next, Proc(target.pid)>>}
            /\ next' = next + 1
            /\ UNCHANGED preview
    /\ UNCHANGED <<holder, target, plan, cancelled, reuses, bad>>

\* The watch publishes a frame of its window while that window's process lives.
Publish ==
    /\ phase \in {"Ready", "Executing"} /\ holder[view.proc.pid] = view.proc.gen
    /\ preview' = view.proc
    /\ UNCHANGED <<holder, target, phase, view, next, seen, plan, sent, cancelled, reuses, bad>>

\* computer({"view":id,"actions":[...]}) with a plan composed on a seen view.
Submit(d) ==
    /\ phase = "Ready" /\ d[1] = view.id
    /\ phase' = "Executing" /\ plan' = d /\ sent' = 0 /\ cancelled' = FALSE
    /\ UNCHANGED <<holder, target, view, next, seen, preview, reuses, bad>>

\* Live::call verifies the target before every SDK call. The input reaches
\* whichever process now holds the view's PID.
Step ==
    /\ phase = "Executing" /\ sent < K
    /\ IF ~Usable /\ Mutation # "no_recheck"
       THEN Stop("Stopped") /\ UNCHANGED bad
       ELSE /\ sent' = sent + 1
            /\ bad' = bad \cup
                 {r \in {"cross", "unselected", "late"} :
                    \/ r = "cross"      /\ plan[2] # view.proc
                    \/ r = "unselected" /\ Proc(view.proc.pid) # target
                    \/ r = "late"       /\ cancelled}
            /\ UNCHANGED <<phase, view, preview>>
    /\ UNCHANGED <<holder, target, next, seen, plan, cancelled, reuses>>

\* A plan consumes its view.
PlanEnds ==
    /\ phase = "Executing" /\ sent = K
    /\ phase' = "Idle" /\ view' = NoView /\ sent' = 0
    /\ UNCHANGED <<holder, target, next, seen, plan, preview, cancelled, reuses, bad>>

\* computer({"stop":true}) or a cancellation while the plan runs. The
\* transport drops the running call, then stops. --pid ends the session; the
\* desktop session continues with nothing selected.
Interrupt ==
    /\ phase = "Executing"
    /\ IF Mutation = "cancel_continues" /\ ~Scoped
       THEN cancelled' = TRUE /\ UNCHANGED <<phase, view, preview, sent>>
       ELSE Stop(IF Scoped THEN "Ended" ELSE "Stopped") /\ UNCHANGED cancelled
    /\ UNCHANGED <<holder, target, next, seen, plan, reuses, bad>>

\* computer({"stop":true}) between plans.
Halt ==
    /\ phase \in {"Idle", "Ready"} \/ (phase = "Stopped" /\ ~Scoped)
    /\ Stop("Stopped")
    /\ UNCHANGED <<holder, target, next, seen, plan, cancelled, reuses, bad>>

\* End of input: the session ends, a running plan with it.
Eof == /\ phase # "Ended" /\ Stop("Ended")
       /\ UNCHANGED <<holder, target, next, seen, plan, cancelled, reuses, bad>>

Done == phase = "Ended" /\ UNCHANGED vars

Next == \/ \E p \in Pids : Reuse(p) \/ Select(p)
        \/ Observe \/ Publish \/ (\E d \in seen : Submit(d))
        \/ Step \/ PlanEnds \/ Interrupt \/ Halt \/ Eof \/ Done
Spec == Init /\ [][Next]_vars

TypeOK == /\ phase \in {"Stopped", "Idle", "Ready", "Executing", "Ended"}
          /\ next \in 1..Views + 1 /\ sent \in 0..K /\ cancelled \in BOOLEAN
ViewMatchesPhase == (phase \in {"Ready", "Executing"}) = (view # NoView)
StoppedIsClean   == phase \in {"Stopped", "Ended"} => view = NoView /\ preview = None
\* A view always belongs to the selected process.
ViewOfTarget     == view # NoView => view.proc = target
\* The published preview never shows a process other than the selected one.
NoFrameLeak      == preview \in {None, target}
\* Every input carries out a plan the client composed on that view's process.
NoCrossApp       == "cross" \notin bad
\* Every input reaches the selected process, not a later holder of its PID.
IdentityBound    == "unselected" \notin bad
\* No input after a Stop or cancellation of its call.
NoLateInput      == "late" \notin bad
\* --pid never changes the process.
ScopeLocked      == Scoped => target = [pid |-> Bound, gen |-> 1]
====
