\* SPDX-License-Identifier: MIT
\* Copyright (c) 2026 Cua AI, Inc.
---- MODULE desktop_state ----
\* One desktop lane, one admitted target, at most two native sends. Start
\* with the native activation proof (or an armed background guard). A second
\* send can be a new SDK operation, a loop iteration or a caught-error retry.
\* Workers may outlive their caller. Time advances even while native code
\* runs. Expiry revokes permission immediately. Physical cleanup must drain.
EXTENDS Naturals
CONSTANT Mutation
VARIABLES coverage, read, mode, phase, worker, sends, age, idle, reaction, cause,
          published, epoch, ticket, valid, focus, menu, priorSafe, painted,
          used, delivered, request, result
clock == <<age, idle, reaction>>
lane == <<mode, phase, worker, sends, clock, cause>>
desktop == <<published, epoch, focus, menu, priorSafe, painted>>
audit == <<used, delivered, request, result>>
proof == <<ticket, valid>>
vars == <<coverage, read, lane, desktop, proof, audit>>
Busy == worker # "none"
Open == phase \in {"Ready", "Checked", "Sent"}
Prior == IF mode = "active" THEN "target" ELSE "prior"
BackgroundOwner == focus \in {"target","dialog"}
                   \/ (focus = "redirect" /\ cause # "end")
Owes == focus # Prior /\ priorSafe /\ ~menu /\ focus # "user"
        /\ (mode # "background" \/ BackgroundOwner)
Wall == 3
Gap == 2
\* Ordered cut points on a separate clock starting at quiet background
\* completion. The activation request can still be in the window manager's
\* queue when the app's reaction interval ends. No input lane is held.
Quiet == 2
Transit == 3
Mapping == 4
GuardEnd == IF reaction = "mapping" THEN Mapping ELSE Transit
Init ==
    /\ coverage \in {{"focus"},{"focus","geometry","menu"}}
    /\ read = FALSE
    /\ mode \in {"active", "borrowed", "background"}
    /\ phase = "Ready" /\ worker = "none" /\ sends = 0
    /\ age = 0 /\ idle = 0 /\ reaction = "none" /\ cause = ""
    /\ published = 0 /\ epoch = 0 /\ ticket = 0 /\ valid = TRUE
    /\ focus = IF mode = "background" THEN "prior" ELSE "target"
    /\ menu = FALSE /\ priorSafe = TRUE /\ painted = FALSE
    /\ used = "none" /\ delivered = "none" /\ request = 0 /\ result = ""

\* A delivered feeder event, including a transient theft followed by a
\* return. A modal over the *prior* blocks a restore to that prior. A switch
\* to a third app retires the passive guard. During an in-flight request a
\* confirmed programmatic redirect with no intervening user activity can
\* require compensation. "user" is a current selection with evidence of
\* intervening user input, including choosing the guarded target itself.
\* "clear" removes the foreground selection without identifying a
\* successor. It invalidates the last read. An id-only menu or modal
\* explicitly names the guarded window even if PID lookup failed.
Publish(e, idOnly) ==
    /\ phase \in {"Ready","Checked","Sent","Yield","Watching"} /\ published < 2
    /\ e # "redirect" \/ mode = "background"
    /\ published' = published + 1
    /\ epoch' = IF Mutation = "skip_event" THEN epoch ELSE epoch + 1
    \* Only an already current proof may follow an unrelated notification.
    \* valid is an independent witness of a structural change since Check.
    /\ valid' = (valid /\ e \notin {"structure","clear"})
    /\ ticket' = IF (ticket = epoch \/ Mutation = "launder")
                    /\ (e = "unrelated" \/ (e = "structure" /\ Mutation = "reticket")
                        \/ (e = "clear" /\ Mutation = "clear"))
                 THEN epoch + 1 ELSE ticket
    /\ focus' = CASE e = "steal" -> "other"
                  [] e = "user" -> "user"
                  [] e = "redirect" -> "redirect"
                  [] e = "modal" -> "dialog"
                  [] e = "target" -> "target"
                  [] OTHER -> focus
    /\ menu' = (e = "menu" \/ (menu /\ e # "dismiss"))
    /\ priorSafe' = (priorSafe /\ e # "closed" /\ ~(e = "modal" /\ mode = "active"))
    /\ LET loss == e \in {"steal","user","redirect","modal","disconnect","menu"}
                   \/ (e = "target" /\ mode = "background")
           missed == idOnly /\ ((e = "menu" /\ Mutation = "menu_pid")
                            \/ (e = "modal" /\ Mutation = "modal_pid"))
       IN /\ cause' = IF cause = "" /\ loss THEN e ELSE cause
          /\ phase' = IF loss /\ ~missed /\ ((e = "menu") \/ Mutation # e) THEN "Yield"
                      ELSE IF e = "target" /\ cause # "" /\ Mutation = "retry"
                      THEN "Ready" ELSE phase
    /\ delivered' = IF phase = "Sent" /\ e = "modal" THEN "owned" ELSE delivered
    /\ UNCHANGED <<mode, worker, sends, clock, painted, used, request, result>>
Damage ==
    /\ Open /\ ~painted /\ painted' = TRUE
    /\ delivered' = IF Mutation = "damage_receipt" THEN "paint" ELSE delivered
    /\ UNCHANGED <<lane, published, epoch, focus, menu, priorSafe, proof, used, request, result>>

\* Check is a fresh native read. Queuing is deliberately separate from
\* sending. Only a native send resets idle. Neither checks nor paints do.
Check ==
    /\ phase = "Ready" /\ phase' = "Checked" /\ worker' = "busy"
    /\ ticket' = epoch /\ valid' = TRUE
    /\ UNCHANGED <<mode, sends, clock, cause, desktop, audit>>
Send ==
    /\ phase = "Checked" \/ (phase = "Yield" /\ Busy /\ Mutation = "send_after_drop")
    /\ ticket = epoch \/ Mutation = "skip_recheck"
    /\ phase' = (IF phase = "Yield" THEN "Yield" ELSE "Sent") /\ sends' = sends + 1 /\ idle' = 0
    /\ used' = IF phase = "Yield" THEN "revoked" ELSE IF ~valid \/ ticket # published THEN "stale" ELSE "fresh"
    /\ UNCHANGED <<mode, worker, age, reaction, cause, desktop, proof, delivered, request, result>>
Refuse ==
    /\ phase = "Checked" /\ ticket # epoch
    /\ phase' = "Yield" /\ cause' = "stale"
    /\ UNCHANGED <<mode, worker, sends, clock, desktop, proof, audit>>
\* A failed key or button release can outlive its original worker. The
\* recovery worker inherits the same drain obligation until it sends up.
Handoff ==
    /\ worker = "busy" /\ phase \in {"Sent","Yield"} /\ worker' = "up"
    /\ UNCHANGED <<mode, phase, sends, clock, cause, desktop, proof, audit>>
Drain ==
    /\ Busy /\ phase \in {"Sent","Yield"} /\ worker' = "none"
    /\ phase' = IF phase = "Yield" \/ sends = 2 THEN "Yield" ELSE "Ready"
    /\ UNCHANGED <<mode, sends, clock, cause, desktop, proof, audit>>
Stop(reason) ==
    /\ Open /\ cause = "" /\ cause' = reason
    /\ phase' = IF Mutation = reason THEN phase
                ELSE IF mode = "background" /\ reason = "end" /\ ~Busy /\ sends > 0
                     THEN "Watching" ELSE "Yield"
    /\ UNCHANGED <<mode, worker, sends, clock, desktop, proof, audit>>
\* A quiet background action can return without occupying the input lane.
\* Queueing activation is private to the app and supplies no focus proof.
\* A witnessed window creation can extend the interval exactly once. It
\* stays anchored to completion, even if the callback is itself delayed.
React(kind) ==
    /\ phase = "Watching"
    /\ IF kind = "queued" THEN reaction = "none" /\ age < Quiet
                           ELSE reaction # "mapping"
    /\ reaction' = kind
    /\ UNCHANGED <<mode, phase, worker, sends, age, idle, cause, desktop, proof, audit>>
WatchTick ==
    /\ phase = "Watching" /\ age' = age + 1
    /\ LET deadline == CASE Mutation = "no_transit" /\ reaction = "queued" -> Quiet
                         [] Mutation = "no_mapping" -> Transit
                         [] Mutation = "renew_watch" -> GuardEnd + 1
                         [] OTHER -> GuardEnd
       IN /\ phase' = IF age' >= deadline THEN "Done" ELSE phase
          /\ result' = IF phase' = "Done" THEN "expired" ELSE result
    /\ UNCHANGED <<mode, worker, sends, idle, reaction, cause, desktop, proof,
                   used, delivered, request>>
\* Supersession by a new action cancels any unspent time.
Retire ==
    /\ phase = "Watching" /\ result' = "retired"
    /\ phase' = IF Mutation = "reuse_guard" THEN "Yield" ELSE "Done"
    /\ UNCHANGED <<mode, worker, sends, clock, cause, desktop, proof,
                   used, delivered, request>>
Tick ==
    /\ Open /\ mode = "borrowed" /\ age < Wall
    /\ age' = age + 1 /\ idle' = idle + 1
    /\ phase' = IF (age' >= Wall /\ Mutation # "reset_clock")
                   \/ (idle' >= Gap /\ Mutation # "heartbeat")
                THEN "Yield" ELSE phase
    /\ UNCHANGED <<mode, worker, sends, reaction, cause, desktop, proof, audit>>

\* The last worker (including key-up / button-up) hands off to cleanup.
\* In the menu case the application owns focus and the loan ends here.
Cleanup ==
    /\ phase = "Yield" /\ (~Busy \/ Mutation = "early_cleanup"
                            \/ (worker = "up" /\ Mutation = "forget_up"))
    /\ LET restore == (Owes /\ Mutation # "forget_prior")
                      \/ (menu /\ Mutation = "menu")
                      \/ (~priorSafe /\ Mutation = "unsafe_prior")
                      \/ (mode = "borrowed" /\ focus = "user" /\ Mutation = "overrule_user")
                      \/ (mode = "background" /\ focus = "other" /\ Mutation = "foreign")
                      \/ (focus = "redirect" /\ cause = "end" /\ Mutation = "passive_redirect")
       IN /\ phase' = IF restore THEN "Restoring" ELSE "Done"
          /\ request' = epoch
          /\ result' = IF restore THEN "" ELSE "yielded"
    /\ UNCHANGED <<mode, worker, sends, clock, cause, desktop, proof, used, delivered>>
\* A positive readback or matching focus notification after the request.
\* An unrelated event may precede confirmation. Timeout is never success.
Reply(f) ==
    /\ phase = "Restoring" /\ published < request + 2
    /\ focus' = f /\ published' = published + 1 /\ epoch' = epoch + 1
    /\ phase' = IF f = Prior \/ Mutation = "wrong_event" THEN "Done" ELSE phase
    /\ result' = IF phase' = "Done" THEN "confirmed" ELSE ""
    /\ UNCHANGED <<mode, worker, sends, clock, cause, menu, priorSafe, painted,
                   proof, used, delivered, request>>
Timeout ==
    /\ phase = "Restoring" /\ phase' = "Done"
    /\ result' = IF Mutation \in {"timeout_success","stale_ack"} THEN "confirmed" ELSE "timeout"
    /\ focus' = IF Mutation = "stale_ack" THEN Prior ELSE focus
    /\ UNCHANGED <<mode, worker, sends, clock, cause, published, epoch, menu, priorSafe,
                   painted, proof, used, delivered, request>>
\* Only a joined cancellation can give an affirmative stop receipt. The
\* outer transport can disconnect without a receipt. A timeout is unknown.
Acknowledge ==
    /\ cause = "cancel" /\ result # "stopped"
    /\ (phase = "Done" /\ result # "timeout")
       \/ (Mutation = "ack_busy" /\ Busy)
    /\ result' = "stopped"
    /\ UNCHANGED <<lane, desktop, proof, used, delivered, request>>
Done == phase = "Done" /\ UNCHANGED vars
Progress == Check \/ React("queued") \/ React("mapping") \/ WatchTick \/ Retire \/ Send \/ Refuse \/ Handoff \/ Drain \/ Damage \/ Tick
        \/ Stop("cancel") \/ Stop("error") \/ Stop("end")
        \/ (\E e \in {"steal","user","redirect","target","modal","menu","dismiss","closed","structure","clear","unrelated","disconnect"} : Publish(e, FALSE))
        \/ Publish("modal", TRUE) \/ Publish("menu", TRUE)
        \/ Cleanup \/ Reply(Prior) \/ Reply("other") \/ Timeout \/ Acknowledge \/ Done
Next == /\ UNCHANGED coverage
        /\ Progress
        /\ read' = IF phase = "Ready" /\ phase' = "Checked"
                   THEN ~(Mutation = "partial_read" /\ coverage = {"focus"})
                   ELSE IF phase' = "Ready" THEN FALSE ELSE read
Spec == Init /\ [][Next]_vars

\* A source covering focus alone cannot certify that geometry or a
\* menu stayed put. Every new worker needs a fresh native observation.
PartialNeedsRead == phase = "Sent" /\ "geometry" \notin coverage => read
MonotoneEpoch == epoch = published
FreshAtSend == used # "stale"
DamageIsNotDelivery == delivered # "paint"
WallBound == Open /\ mode = "borrowed" => age < Wall
IdleBound == Open /\ mode = "borrowed" => idle < Gap
InterruptionLatched == cause # "" => ~Open
NoLateInput == used # "revoked"
DrainBeforeCleanup == phase \in {"Watching","Restoring","Done"} => ~Busy
RestoreOwed == result = "yielded" => ~Owes
ProtectMenu == phase = "Restoring" => ~menu
RespectUser == phase = "Restoring" /\ request = epoch => focus # "user"
ProtectPrior == phase = "Restoring" => priorSafe
MatchingConfirmation == result = "confirmed" => focus = Prior /\ epoch > request
BackgroundGuard == phase = "Restoring" /\ request = epoch /\ mode = "background" => BackgroundOwner
RetiredGuardIsInert == result \in {"retired","expired"} => phase = "Done"
InFlightActivation == result = "expired" /\ reaction = "queued" => age >= Transit
MappingWindow == result = "expired" /\ reaction = "mapping" => age >= Mapping
PassiveBound == phase = "Watching" => age < GuardEnd
CancellationDrained == result = "stopped" => phase = "Done" /\ ~Busy
====
