\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE live_session ----
\* The `cua-driver mcp` live layer for one authorized process: State,
\* Live::run_turn and Live::run_plan in src/lib.rs, and the window
\* watch and on-demand capture in src/camera.rs. live_capture checks
\* request freshness and coalescing inside the capture step.
\*
\* The SDK below this layer owns OS permissions, input delivery and its own
\* target checks. This model covers only what the live layer decides: when a
\* view exists, which window its watch follows, and which checks must pass
\* before each input of a plan.
\*
\* Assumptions:
\*   a check and the input after it are atomic with respect to the app (the
\*   SDK's own window checks cover the gap);
\*   a fresh capture sees the target's current pixels, a modal over it, or a
\*   transient failure; window titles are presentation only.
\*
\* Not modelled: accessibility rows (the SDK binds them to the view's
\* snapshot), waits after a plan, previews of another window, and the
\* five-minute watch lease (it expires only an idle view).
\*
\* Check with EveryState (deadlock checking stays on):
\*   everystate -config live_session.cfg live_session.tla
\*     the rules in src/live: every invariant holds
\*   everystate -config live_session_<control>.cfg live_session.tla
\*     each control drops one rule, and the invariant it keeps fails
EXTENDS Naturals, FiniteSets
CONSTANTS W,              \* window ids of the authorized app
          K,              \* inputs in one plan
          Turns,          \* observations the client makes
          Changes,        \* changes the app and desktop make
          Guards,         \* the checks the layer applies (see Checks below)
          TitleGuard,     \* a title change invalidates the view (before a210711)
          AnchorEvery,    \* every input compares pixels with the view (before a210711)
          FaultEndsWatch  \* a failed preview capture ends the watch (before this change)
Checks == {"pid", "members", "bounds", "anchor", "surface", "consume", "teardown"}
ASSUME Guards \subseteq Checks /\ K \in 1..3 /\ W # {}

VARIABLES alive,    \* the authorized process is the one bound at startup
          open,     \* visible app window ids, excluding proven auxiliary surfaces
          bounds,   \* geometry version of each window
          title,    \* title version of each window
          pixels,   \* version of image dimensions and all guarded pixels (0..2)
          modal,    \* another process's modal dialog covers the app
          fault,    \* the next capture fails without a frame
          viewer,   \* an MCP client subscribed to cua://live/preview
          phase,    \* "Idle", "Ready", "Executing" or "Stopped"
          view,     \* the current view, or NoView
          used,     \* the current view already started a plan
          watch,    \* the window the event watch follows, or 0
          shown,    \* the window of the published preview frame, or 0
          sent,     \* inputs this plan dispatched
          drift,    \* guarded pixels changed after the view and before the first input
          turns, changes,
          bad,      \* rules a dispatched input broke
          wrong     \* reasons a plan or view was refused without cause
vars == <<alive, open, bounds, title, pixels, modal, fault, viewer, phase, view, used,
          watch, shown, sent, drift, turns, changes, bad, wrong>>
app == <<alive, open, bounds, title, pixels, modal, fault>>
NoView == [win |-> 0, members |-> {}, bounds |-> 0, title |-> 0, anchor |-> 0]
Flip(f, w) == [f EXCEPT ![w] = 1 - @]

Init == /\ alive = TRUE /\ open \in (SUBSET W) \ {{}}
        /\ bounds = [w \in W |-> 0] /\ title = [w \in W |-> 0] /\ pixels = 0
        /\ modal = FALSE /\ fault = FALSE /\ viewer = FALSE
        /\ phase = "Idle" /\ view = NoView /\ used = FALSE /\ watch = 0 /\ shown = 0
        /\ sent = 0 /\ drift = FALSE /\ turns = 0 /\ changes = 0 /\ bad = {} /\ wrong = {}

\* ---- the app and the desktop ----
Change(a) == /\ changes < Changes /\ changes' = changes + 1 /\ a
             /\ UNCHANGED <<viewer, phase, view, used, watch, shown, sent, turns, bad, wrong>>
Die       == Change(alive /\ alive' = FALSE /\ UNCHANGED <<open, bounds, title, pixels, modal, fault, drift>>)
Opens(w)  == Change(w \notin open /\ open' = open \cup {w}
                    /\ UNCHANGED <<alive, bounds, title, pixels, modal, fault, drift>>)
Closes(w) == Change(w \in open /\ open' = open \ {w}
                    /\ UNCHANGED <<alive, bounds, title, pixels, modal, fault, drift>>)
Moves(w)  == Change(bounds' = Flip(bounds, w) /\ UNCHANGED <<alive, open, title, pixels, modal, fault, drift>>)
Retitles(w) == Change(title' = Flip(title, w) /\ UNCHANGED <<alive, open, bounds, pixels, modal, fault, drift>>)
\* A change to image dimensions or guarded pixels (each static point's crop,
\* both ends of a drag, no pixels for scrolls or non-pixel actions; push
\* clients still check the whole frame except for scroll-only plans).
\* An unrelated repaint stutters. After the first input a repaint is a response.
Repaints  == Change(/\ pixels' = (pixels + 1) % 3
                    /\ drift' = (drift \/ (phase \in {"Ready", "Executing"} /\ sent = 0))
                    /\ UNCHANGED <<alive, open, bounds, title, modal, fault>>)
Modal     == Change(modal' = ~modal /\ UNCHANGED <<alive, open, bounds, title, pixels, fault, drift>>)
Fault     == Change(fault' = ~fault /\ UNCHANGED <<alive, open, bounds, title, pixels, modal, drift>>)

\* ---- the layer ----
Teardown == IF "teardown" \in Guards THEN watch' = 0 /\ shown' = 0 ELSE UNCHANGED <<watch, shown>>
\* A refused plan keeps the watch: the same turn observes again.
Abort(reason, valid) == /\ phase' = "Idle" /\ view' = NoView /\ sent' = 0 /\ UNCHANGED <<watch, shown>>
                        /\ wrong' = IF valid THEN wrong ELSE wrong \cup {reason}
\* A failed observation ends the turn and its watch.
Refuse == /\ phase' = "Idle" /\ view' = NoView /\ sent' = 0 /\ Teardown /\ UNCHANGED wrong
Stopped == /\ phase' = "Stopped" /\ view' = NoView /\ sent' = 0 /\ Teardown

\* computer({"window":w}) or computer({}): every turn consumes the old view.
\* Process identity and window discovery fail closed and end the session.
Observe(w) ==
    /\ phase \in {"Idle", "Ready"} /\ turns < Turns /\ turns' = turns + 1
    /\ IF (~alive /\ "pid" \in Guards) \/ open = {} THEN Stopped /\ UNCHANGED <<used, drift, wrong>>
       ELSE IF w \notin open \/ modal \/ fault THEN Refuse /\ UNCHANGED <<used, drift>>
       ELSE /\ phase' = "Ready" /\ used' = FALSE /\ drift' = FALSE /\ sent' = 0
            /\ view' = [win |-> w, members |-> open, bounds |-> bounds[w],
                        title |-> title[w], anchor |-> pixels]
            \* A new window tears down the old watch and its preview.
            \* Wire format and quality do not affect the raw pixel watch.
            /\ watch' = w
            /\ shown' = IF (watch = w) \/ ("teardown" \notin Guards) THEN shown ELSE 0
            /\ UNCHANGED wrong
    /\ UNCHANGED <<app, viewer, changes, bad>>

\* computer({"view":id,"actions":[...]}): a view starts one plan.
Submit ==
    /\ phase = "Ready"
    /\ IF watch # view.win
       THEN Abort("expired", TRUE) /\ UNCHANGED <<used, bad>>
       ELSE /\ phase' = "Executing" /\ used' = TRUE /\ sent' = 0
            /\ bad' = IF used THEN bad \cup {"reuse"} ELSE bad
            /\ UNCHANGED <<view, watch, shown, wrong>>
    /\ UNCHANGED <<app, viewer, drift, turns, changes>>

\* The checks before input sent + 1. Anchor before the first input compares
\* the fresh frame with the view; Surface on later inputs only needs a fresh
\* frame without a modal. Structure and target geometry are checked every time.
Anchor == sent = 0 \/ AnchorEvery
FrameRefusal ==
    IF /\ \/ "anchor" \in Guards /\ sent = 0
          \/ "surface" \in Guards /\ sent > 0
       /\ modal \/ fault
    THEN "frame"
    ELSE IF "anchor" \in Guards /\ Anchor /\ pixels # view.anchor THEN "pixels"
    ELSE "none"
Refusal ==
    IF "members" \in Guards /\ open # view.members THEN "members"
    ELSE IF "bounds" \in Guards /\ (view.win \notin open \/ bounds[view.win] # view.bounds) THEN "bounds"
    ELSE IF TitleGuard /\ title[view.win] # view.title THEN "title"
    ELSE FrameRefusal
\* A refusal is justified unless only a title or this plan's own input changed.
Justified(r) == CASE r = "title"  -> FALSE
                  [] r = "pixels" -> drift
                  [] OTHER        -> TRUE

Step ==
    /\ phase = "Executing" /\ sent < K
    /\ IF ~alive /\ "pid" \in Guards THEN Stopped /\ UNCHANGED <<pixels, bad, wrong>>
       ELSE IF Refusal # "none" THEN Abort(Refusal, Justified(Refusal)) /\ UNCHANGED <<pixels, bad>>
       ELSE /\ sent' = sent + 1
            /\ pixels' \in {pixels, (pixels + 1) % 3}   \* the app may repaint in response
            /\ bad' = bad \cup
                 {r \in {"dead", "members", "bounds", "modal", "drift"} :
                    \/ r = "dead"    /\ ~alive
                    \/ r = "members" /\ open # view.members
                    \/ r = "bounds"  /\ (view.win \notin open \/ bounds[view.win] # view.bounds)
                    \/ r = "modal"   /\ modal
                    \/ r = "drift"   /\ sent = 0 /\ pixels # view.anchor}
            /\ UNCHANGED <<phase, view, watch, shown, wrong>>
    /\ UNCHANGED <<alive, open, bounds, title, modal, fault, viewer, used, drift, turns, changes>>

\* After the last input the turn observes again. Without single use, the
\* consumed view would stay current.
PlanEnds ==
    /\ phase = "Executing" /\ sent = K
    /\ IF "consume" \in Guards THEN phase' = "Idle" /\ view' = NoView ELSE phase' = "Ready" /\ UNCHANGED view
    /\ sent' = 0
    /\ UNCHANGED <<app, viewer, used, watch, shown, drift, turns, changes, bad, wrong>>

\* computer({"stop":true}), a cancellation or EOF, including mid-plan.
Stop == /\ phase # "Stopped" /\ Stopped
        /\ UNCHANGED <<app, viewer, used, drift, turns, changes, bad, wrong>>

\* The watch captures only on demand: an actor check or a preview client.
\* A failed capture clears the published preview and leaves the view intact.
Capture ==
    /\ watch # 0 /\ (viewer \/ phase = "Executing")
    /\ IF (modal \/ fault) /\ FaultEndsWatch
       THEN /\ watch' = 0 /\ shown' = 0
            \* Only a modal justifies losing the view.
            /\ wrong' = IF phase = "Ready" /\ ~modal THEN wrong \cup {"expired"} ELSE wrong
       ELSE /\ shown' = IF modal \/ fault THEN 0 ELSE watch
            /\ UNCHANGED <<watch, wrong>>
    /\ UNCHANGED <<app, viewer, phase, view, used, sent, drift, turns, changes, bad>>
\* resources/subscribe never touches the actor.
Subscribe == /\ ~viewer /\ viewer' = TRUE
             /\ UNCHANGED <<app, phase, view, used, watch, shown, sent, drift, turns, changes, bad, wrong>>

Done == phase = "Stopped" /\ UNCHANGED vars

Next == \/ Die \/ Repaints \/ Modal \/ Fault
        \/ \E w \in W : Opens(w) \/ Closes(w) \/ Moves(w) \/ Retitles(w) \/ Observe(w)
        \/ Submit \/ Step \/ PlanEnds \/ Stop \/ Capture \/ Subscribe \/ Done
Spec == Init /\ [][Next]_vars

TypeOK == /\ alive \in BOOLEAN /\ open \subseteq W
          /\ bounds \in [W -> 0..1] /\ title \in [W -> 0..1] /\ pixels \in 0..2
          /\ {modal, fault, viewer, used, drift} \subseteq BOOLEAN
          /\ phase \in {"Idle", "Ready", "Executing", "Stopped"}
          /\ watch \in W \cup {0} /\ shown \in W \cup {0} /\ sent \in 0..K
\* One explicit state: a view exists exactly while Ready or Executing, and its
\* watch follows its window. Executing has dispatched at most K inputs.
ViewMatchesPhase == (phase \in {"Ready", "Executing"}) = (view # NoView)
ReadyIsWatched   == phase = "Ready" /\ ~FaultEndsWatch => watch = view.win
StoppedIsClean   == phase = "Stopped" => view = NoView /\ watch = 0 /\ shown = 0
\* A published preview always belongs to the watched window.
PreviewFollowsWatch == shown \in {0, watch}
\* Every input went to the bound process, in an unchanged set of windows and
\* target geometry, without a modal, and the first one onto the view's pixels.
IdentityBound    == "dead" \notin bad
StructureGuarded == {"members", "bounds"} \cap bad = {}
SurfaceGuarded   == "modal" \notin bad
AnchorGuarded    == "drift" \notin bad
SingleUse        == "reuse" \notin bad
\* No title change, own input or transient capture failure refuses a valid plan.
NoFalseRefusal   == wrong = {}
====
